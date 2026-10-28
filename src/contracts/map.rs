//! Contract mapping for a whole invocation (ARCHITECTURE
//! Section 8.2; IDEA Section 5.3).
//!
//! Every discovered target is mapped before any test runs, and every
//! target that cannot be mapped is reported. The mapper does not stop
//! at the first refusal: a developer who has just changed five
//! functions should learn about all five missing contracts in one
//! pass rather than one per re-run.
//!
//! Structured owners project to explicit `::`-separated test modules.
//! When two identities still project to one prefix, the collision is
//! proven from discovery before inventory and refuses rather than
//! allowing one function's evidence to verify another.

#![expect(
    clippy::implicit_return,
    reason = "the mapper uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible rendering is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 8 names the contract map; the mapper keeps the documented spelling"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the mapping pipeline from targets to report"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each mapping step is one named single-call helper so the report rules stay reviewable"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::contracts::inventory::TestInventory;
use crate::contracts::private::map_private;
use crate::contracts::public::map_entrypoint;
use crate::contracts::public::{Contracts, map_public, prefix_of};
use crate::failure::FailureClass;
use crate::model::contract::{ContractPrefix, Unit};
use crate::model::function::{ExplicitInputs, FunctionKey, TargetFunction, Visibility};
use core::error;
use core::fmt;
use std::collections::BTreeMap;

/// The corrective action shared by static projection refusals.
const PROJECTION_REMEDY: &str =
    "change the public API or contract grammar so every contract namespace is unique and disjoint";

/// One target that could not be mapped, with the corrective action it
/// needs (IDEA Section 5.8).
#[expect(
    clippy::exhaustive_structs,
    reason = "a report entry is exactly its target, detail, and remedy: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Unmapped {
    /// The target's owner-qualified rendering.
    pub qualified: String,
    /// What was checked and what was found.
    pub detail: String,
    /// The next useful corrective action.
    pub remedy: &'static str,
}

impl fmt::Display for Unmapped {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            qualified,
            detail,
            remedy,
        } = self;
        write!(f, "{qualified}: {detail} ({remedy})")
    }
}

/// One failure while mapping an invocation's contracts.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the mapping refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// At least one target could not be mapped; every one is reported.
    Unmapped {
        /// Every unmapped target, in canonical identity order.
        targets: Vec<Unmapped>,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        FailureClass::Contract
    }

    /// Every unmapped target, in canonical identity order.
    #[inline]
    #[must_use]
    pub fn targets(&self) -> &[Unmapped] {
        match self {
            Self::Unmapped { targets } => targets,
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unmapped { targets } => {
                write!(f, "{} target(s) have no usable contract:", targets.len())?;
                for target in targets {
                    write!(f, "\n  {target}")?;
                }
                Ok(())
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// Every target's contracts, keyed by canonical identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractMap(BTreeMap<FunctionKey, Contracts>);

impl ContractMap {
    /// Builds an exact map for tests that exercise downstream trust
    /// boundaries independently of the mapper.
    #[cfg(test)]
    pub(crate) fn fixture(entries: Vec<(FunctionKey, Contracts)>) -> Self {
        Self(entries.into_iter().collect())
    }

    /// The contracts of one target.
    #[inline]
    #[must_use]
    pub fn get(&self, key: &FunctionKey) -> Option<&Contracts> {
        self.0.get(key)
    }

    /// Every mapped target in canonical identity order.
    #[inline]
    pub fn entries(&self) -> impl Iterator<Item = (&FunctionKey, &Contracts)> {
        self.0.iter()
    }

    /// The number of mapped targets.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether no target is mapped.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Maps every target's contracts, reporting every target that has
/// none.
///
/// `module` lists every function each target's module declares, with
/// its visibility; a private target's scope is drawn from it, and a
/// prefix collision is detected against it.
///
/// # Errors
///
/// Returns [`Error::Unmapped`] naming every target whose contracts are
/// missing, ignored, colliding, or otherwise unusable.
#[inline]
pub fn map_all(
    targets: &[TargetFunction],
    module: &[(FunctionKey, Visibility, ExplicitInputs)],
    inventory: &TestInventory,
) -> Result<ContractMap, Error> {
    preflight(targets, module)?;
    let mut mapped: BTreeMap<FunctionKey, Contracts> = BTreeMap::new();
    let mut unmapped: Vec<Unmapped> = Vec::new();
    for target in targets {
        match mapped_pair(target, module, inventory) {
            Ok(pair) => {
                mapped.insert(target.key().clone(), pair);
            }
            Err(failure) => unmapped.push(failure),
        }
    }
    if unmapped.is_empty() {
        return Ok(ContractMap(mapped));
    }
    unmapped.sort();
    Err(Error::Unmapped { targets: unmapped })
}

/// The contracts of one target, or the report entry it earns.
fn mapped_pair(
    target: &TargetFunction,
    module: &[(FunctionKey, Visibility, ExplicitInputs)],
    inventory: &TestInventory,
) -> Result<Contracts, Unmapped> {
    let key = target.key();
    let mapped = match target.visibility() {
        Visibility::BinaryEntrypoint => map_entrypoint(target, inventory),
        Visibility::PublicContract => map_public(target, inventory),
        Visibility::PrivateImplementation => map_private(target, module, inventory),
    };
    mapped.map_err(|failure| Unmapped {
        qualified: key.qualified(),
        detail: failure.to_string(),
        remedy: failure.remedy(),
    })
}

/// Refuses every selected target whose relevant public-contract scope
/// cannot project to unique namespaces.
///
/// This check reads discovery only, so callers can and must run it
/// before acquiring runner inventory.
///
/// # Errors
///
/// Returns [`Error::Unmapped`] when a namespace cannot be projected or
/// distinct structured identities project to the same prefix.
#[inline]
pub fn preflight(
    targets: &[TargetFunction],
    module: &[(FunctionKey, Visibility, ExplicitInputs)],
) -> Result<(), Error> {
    let mut unmapped = targets
        .iter()
        .filter_map(|target| projection_refusal(target, module))
        .collect::<Vec<_>>();
    if unmapped.is_empty() {
        return Ok(());
    }
    unmapped.sort();
    Err(Error::Unmapped { targets: unmapped })
}

/// One selected target's static namespace refusal, when present.
fn projection_refusal(
    target: &TargetFunction,
    module: &[(FunctionKey, Visibility, ExplicitInputs)],
) -> Option<Unmapped> {
    let key = target.key();
    let mut groups: BTreeMap<ContractPrefix<Unit>, Vec<&FunctionKey>> = BTreeMap::new();
    for (candidate, visibility, _inputs) in module {
        if *visibility == Visibility::BinaryEntrypoint
            && candidate.target == key.target
            && candidate.module_path == key.module_path
            && !candidate.has_entrypoint_shape()
        {
            return Some(Unmapped {
                qualified: candidate.qualified(),
                detail: "binary entrypoint category has an invalid structural identity".to_owned(),
                remedy: PROJECTION_REMEDY,
            });
        }
        if !matches!(
            *visibility,
            Visibility::PublicContract | Visibility::BinaryEntrypoint
        ) || candidate.target != key.target
            || candidate.module_path != key.module_path
        {
            continue;
        }
        let prefix = match prefix_of::<Unit>(candidate) {
            Ok(prefix) => prefix,
            Err(source) => {
                return Some(Unmapped {
                    qualified: key.qualified(),
                    detail: format!(
                        "public contract {} cannot project to a test namespace: {source}",
                        candidate.qualified()
                    ),
                    remedy: PROJECTION_REMEDY,
                });
            }
        };
        groups.entry(prefix).or_default().push(candidate);
    }
    for candidates in groups.values_mut() {
        candidates.sort();
    }
    let mut collisions = groups
        .iter()
        .filter(|(_prefix, candidates)| {
            candidates.len() > 1
                && (target.visibility() == Visibility::PrivateImplementation
                    || candidates.contains(&key))
        })
        .map(|(prefix, candidates)| {
            let qualified = candidates
                .iter()
                .map(|candidate| candidate.qualified())
                .collect::<Vec<_>>()
                .join(", ");
            format!("contract prefix {prefix} is projected by {qualified}")
        })
        .collect::<Vec<_>>();
    let prefixes = groups.iter().collect::<Vec<_>>();
    for (index, (left_prefix, left_candidates)) in prefixes.iter().enumerate() {
        for (right_prefix, right_candidates) in prefixes.iter().skip(index.wrapping_add(1)) {
            if !left_prefix.is_prefix_of(right_prefix) {
                continue;
            }
            if target.visibility() == Visibility::PublicContract
                && !left_candidates.contains(&key)
                && !right_candidates.contains(&key)
            {
                continue;
            }
            let mut candidates = left_candidates
                .iter()
                .chain(right_candidates.iter())
                .copied()
                .collect::<Vec<_>>();
            candidates.sort();
            let qualified = candidates
                .into_iter()
                .map(FunctionKey::qualified)
                .collect::<Vec<_>>()
                .join(", ");
            collisions.push(format!(
                "contract prefixes {left_prefix} and {right_prefix} overlap and are projected by \
                 {qualified}"
            ));
        }
    }
    if collisions.is_empty() {
        return None;
    }
    Some(Unmapped {
        qualified: key.qualified(),
        detail: collisions.join("; "),
        remedy: PROJECTION_REMEDY,
    })
}

#[cfg(test)]
/// Report tests: complete unmapped reports and structured namespace
/// projection, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use core::fmt::{self, Write};

    /// A formatter sink that refuses after a fixed number of writes.
    struct RefusingWriter {
        /// The writes still accepted.
        accepted: usize,
    }

    #[expect(
        clippy::missing_trait_methods,
        reason = "the default formatting methods correctly delegate to the refusing write_str seam"
    )]
    impl Write for RefusingWriter {
        fn write_str(&mut self, _text: &str) -> fmt::Result {
            let Some(remaining) = self.accepted.checked_sub(1) else {
                return Err(fmt::Error);
            };
            self.accepted = remaining;
            Ok(())
        }
    }

    mod display {
        use super::RefusingWriter;
        use crate::contracts::map::{Error, Unmapped};
        use core::fmt::{self, Write as _};

        fn error() -> Error {
            Error::Unmapped {
                targets: vec![Unmapped {
                    qualified: "model::run".to_owned(),
                    detail: "missing".to_owned(),
                    remedy: "add a test",
                }],
            }
        }

        #[test]
        fn refuses_to_render_past_the_report_head() {
            let mut sink = RefusingWriter { accepted: 0 };
            assert_eq!(write!(sink, "{}", error()), Err(fmt::Error));
        }

        #[test]
        fn refuses_to_render_past_a_report_entry() {
            let mut observed_failure = false;
            for accepted in 1..8 {
                let mut sink = RefusingWriter { accepted };
                observed_failure |= write!(sink, "{}", error()).is_err();
            }
            assert!(observed_failure);
        }
    }

    mod preflight {
        use super::map_all::{key_with, private, public};
        use crate::contracts::map::preflight;
        use crate::model::function::{
            ExplicitInputs, ModulePath, Owner, PackageName, TraitPath, TypePath, Visibility,
        };

        #[test]
        fn accepts_empty_unique_and_irrelevant_scopes() {
            let url = key_with(
                "beta",
                "parse",
                Owner::Inherent {
                    type_path: TypePath::parse("Url").expect("the type path must parse"),
                },
            );
            let mut other_package = url.clone();
            other_package.target.package =
                PackageName::parse("other").expect("the package must parse");
            let mut other_module = url.clone();
            other_module.module_path = ModulePath::parse("other").expect("the module must parse");
            let module = vec![
                (
                    url.clone(),
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
                (
                    other_package,
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
                (
                    other_module,
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
                (
                    key_with("beta", "private", Owner::Free),
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ];

            let empty = preflight(&[], &[]);
            let unique = preflight(&[public(url)], &module);

            empty.expect("an empty selection has no collisions");
            unique.expect("a unique owner projection passes preflight");
        }

        #[test]
        fn refuses_structurally_equal_functions_from_distinct_source_items() {
            let function = key_with(
                "beta",
                "parse",
                Owner::Inherent {
                    type_path: TypePath::parse("Url").expect("the type path must parse"),
                },
            );
            let module = [
                (
                    function.clone(),
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
                (
                    function.clone(),
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
            ];

            let error = preflight(&[public(function)], &module)
                .expect_err("equal structured identities must still collide");
            let rendering = error.to_string();

            assert!(
                rendering.contains(
                    "contract prefix tests::url::parse is projected by \
                     Url::parse, Url::parse"
                ),
                "unexpected collision: {rendering}"
            );
        }

        #[test]
        fn names_every_identity_in_a_normalized_owner_collision() {
            let url = key_with(
                "beta",
                "parse",
                Owner::Inherent {
                    type_path: TypePath::parse("Url").expect("the type path must parse"),
                },
            );
            let acronym = key_with(
                "beta",
                "parse",
                Owner::Inherent {
                    type_path: TypePath::parse("URL").expect("the type path must parse"),
                },
            );
            let module = [url.clone(), acronym]
                .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present));

            let error = preflight(&[public(url)], &module)
                .expect_err("the normalized collision must refuse");
            let private_error =
                preflight(&[private(key_with("beta", "helper", Owner::Free))], &module)
                    .expect_err("a private target must refuse every collision in its public scope");
            let rendering = error.to_string();

            assert!(
                rendering.contains("tests::url::parse")
                    && rendering.contains("Url::parse")
                    && rendering.contains("URL::parse"),
                "unexpected collision: {rendering}"
            );
            let private_rendering = private_error.to_string();
            assert!(
                private_rendering.contains("helper")
                    && private_rendering.contains("tests::url::parse")
                    && private_rendering.contains("Url::parse")
                    && private_rendering.contains("URL::parse"),
                "unexpected private collision: {private_rendering}"
            );
        }

        #[test]
        fn refuses_distinct_generic_trait_structures_that_flatten_to_one_prefix() {
            let nested_argument = key_with(
                "beta",
                "from",
                Owner::Trait {
                    trait_path: TraitPath::parse("Convert<a::b>")
                        .expect("the nested argument must parse"),
                    type_path: TypePath::parse("Error").expect("the type path must parse"),
                },
            );
            let separate_arguments = key_with(
                "beta",
                "from",
                Owner::Trait {
                    trait_path: TraitPath::parse("Convert<a,b>")
                        .expect("the separate arguments must parse"),
                    type_path: TypePath::parse("Error").expect("the type path must parse"),
                },
            );
            let module = [nested_argument.clone(), separate_arguments]
                .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present));

            let error = preflight(&[public(nested_argument)], &module)
                .expect_err("a flattened generic-trait collision must refuse before execution");
            let rendering = error.to_string();

            assert!(
                rendering.contains("tests::error::convert::from::a::b")
                    && rendering.contains("<Convert<a::b> for Error>::from")
                    && rendering.contains("<Convert<a,b> for Error>::from"),
                "unexpected collision: {rendering}"
            );
        }

        #[test]
        fn refuses_distinct_recursive_trait_structures_that_flatten_to_one_prefix() {
            let nested_arguments = key_with(
                "beta",
                "from",
                Owner::Trait {
                    trait_path: TraitPath::parse("Convert<Outer<Inner>>")
                        .expect("the nested arguments must parse"),
                    type_path: TypePath::parse("Error").expect("the type path must parse"),
                },
            );
            let sibling_arguments = key_with(
                "beta",
                "from",
                Owner::Trait {
                    trait_path: TraitPath::parse("Convert<Outer,Inner>")
                        .expect("the sibling arguments must parse"),
                    type_path: TypePath::parse("Error").expect("the type path must parse"),
                },
            );
            let module = [nested_arguments.clone(), sibling_arguments]
                .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present));

            let error = preflight(&[public(nested_arguments)], &module)
                .expect_err("a recursively flattened collision must refuse before execution");
            let rendering = error.to_string();

            assert!(
                rendering.contains("tests::error::convert::from::outer")
                    && rendering.contains("<Convert<Outer<Inner>> for Error>::from")
                    && rendering.contains("<Convert<Outer,Inner> for Error>::from"),
                "unexpected collision: {rendering}"
            );
        }

        #[test]
        fn refuses_reference_projections_that_erase_distinct_owner_structure() {
            for (first, second) in [
                ("TryFrom<&Input>", "TryFrom<shared_ref::Input>"),
                ("TryFrom<&mut Input>", "TryFrom<mut_ref::Input>"),
                ("TryFrom<&'a Input>", "TryFrom<&'static Input>"),
                ("TryFrom<Wrapper<&Input>>", "TryFrom<Wrapper<&mut Input>>"),
                ("TryFrom<'a>", "TryFrom<'static>"),
                ("TryFrom<&Input>", "TryFrom<&Input::Child>"),
            ] {
                let owner = |text| {
                    key_with(
                        "beta",
                        "try_from",
                        Owner::Trait {
                            trait_path: TraitPath::parse(text).expect("the trait path must parse"),
                            type_path: TypePath::parse("RoutingInput")
                                .expect("the type must parse"),
                        },
                    )
                };
                let first_key = owner(first);
                let module = [first_key.clone(), owner(second)]
                    .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present));

                let error = preflight(&[public(first_key)], &module)
                    .expect_err("erased reference owner distinctions must refuse");

                let detail = error.to_string();
                assert!(detail.contains(first), "{detail}");
                assert!(detail.contains(second), "{detail}");
            }
        }

        #[test]
        fn permits_owned_shared_and_mutable_conversion_contracts_together() {
            let keys = ["TryFrom<Input>", "TryFrom<&Input>", "TryFrom<&mut Input>"].map(|text| {
                key_with(
                    "beta",
                    "try_from",
                    Owner::Trait {
                        trait_path: TraitPath::parse(text).expect("the trait must parse"),
                        type_path: TypePath::parse("RoutingInput").expect("the type must parse"),
                    },
                )
            });
            let module = keys
                .clone()
                .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present));
            let targets = keys.map(public);

            preflight(&targets, &module)
                .expect("owned and reference prefixes must remain distinct");
        }

        #[test]
        fn names_both_identities_in_an_ancestor_namespace_collision() {
            let free = key_with("beta", "url", Owner::Free);
            let method = key_with(
                "beta",
                "parse",
                Owner::Inherent {
                    type_path: TypePath::parse("Url").expect("the type path must parse"),
                },
            );
            let module = [free.clone(), method.clone()]
                .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present));

            let free_error =
                preflight(&[public(free)], &module).expect_err("the ancestor prefix must refuse");
            let method_error = preflight(&[public(method)], &module)
                .expect_err("the descendant prefix must refuse");
            let private_error =
                preflight(&[private(key_with("beta", "helper", Owner::Free))], &module)
                    .expect_err("a private target must refuse the ancestor collision");

            for error in [free_error, method_error, private_error] {
                let rendering = error.to_string();
                assert!(
                    rendering.contains("tests::url")
                        && rendering.contains("tests::url::parse")
                        && rendering.contains("projected by url, Url::parse"),
                    "unexpected collision: {rendering}"
                );
            }

            let unrelated = key_with("beta", "other", Owner::Free);
            let mut extended = module.to_vec();
            extended.push((
                unrelated.clone(),
                Visibility::PublicContract,
                ExplicitInputs::Present,
            ));
            preflight(&[public(unrelated)], &extended)
                .expect("an unrelated public target does not own the collision");
        }

        #[test]
        fn refuses_an_owner_that_cannot_project_to_a_bounded_identifier() {
            let owner = format!("{}a", "aA".repeat(127));
            let key = key_with(
                "beta",
                "parse",
                Owner::Inherent {
                    type_path: TypePath::parse(&owner).expect("the source path must parse"),
                },
            );
            let module = vec![(
                key.clone(),
                Visibility::PublicContract,
                ExplicitInputs::Present,
            )];

            let error = preflight(&[public(key)], &module)
                .expect_err("the unprojectable owner must refuse");

            assert!(error.to_string().contains("cannot project"));
        }
    }

    mod map_all {
        use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
        use crate::contracts::map::map_all;
        use crate::discover::current::test_binary_entrypoint;
        use crate::failure::FailureClass;
        use crate::model::function::{
            CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
            ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName,
            TypePath, Visibility,
        };
        use crate::model::repository::{RepositoryPath, Version};

        /// The checked-in unfiltered inventory of the fixture workspace.
        const LIST_ALL: &str = include_str!("../../fixture-harness/fixtures/nextest/list-all.json");

        /// Contracts for two same-named methods on distinct owners.
        const OWNER_QUALIFIED: &str = r#"{"test-count":4,"rust-suites":{"beta":{
            "package-name":"beta","binary-id":"beta","binary-name":"beta","kind":"lib",
            "status":"listed","testcases":{
            "tests::alpha::name::names_alpha":{"ignored":false,
              "filter-match":{"status":"matches"}},
            "proptests::alpha::name::is_stable":{"ignored":false,
              "filter-match":{"status":"matches"}},
            "tests::beta::name::names_beta":{"ignored":false,
              "filter-match":{"status":"matches"}},
            "proptests::beta::name::is_stable":{"ignored":false,
              "filter-match":{"status":"matches"}}}}}}"#;

        /// Contracts whose function and test leaves differ only by case.
        const CASE_DISTINCT: &str = r#"{"test-count":4,"rust-suites":{"beta":{
            "package-name":"beta","binary-id":"beta","binary-name":"beta","kind":"lib",
            "status":"listed","testcases":{
            "tests::render::Case":{"ignored":false,
              "filter-match":{"status":"matches"}},
            "proptests::render::Case":{"ignored":false,
              "filter-match":{"status":"matches"}},
            "tests::Render::case":{"ignored":false,
              "filter-match":{"status":"matches"}},
            "proptests::Render::case":{"ignored":false,
              "filter-match":{"status":"matches"}}}}}}"#;

        /// The parsed fixture inventory.
        fn inventory() -> TestInventory {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            parse(LIST_ALL, &runner).expect("the document must parse")
        }

        /// A root-module key in the named package with the given owner.
        pub(super) fn key_with(package: &str, name: &str, owner: Owner) -> FunctionKey {
            FunctionKey {
                target: CargoTarget {
                    package: PackageName::parse(package).expect("the package must parse"),
                    name: TargetName::parse(package).expect("the target must parse"),
                    kind: TargetKind::Library,
                },
                module_path: ModulePath::default(),
                owner,
                name: Identifier::parse(name).expect("the name must parse"),
            }
        }

        /// A free-function key in the named package.
        fn key(package: &str, name: &str) -> FunctionKey {
            key_with(package, name, Owner::Free)
        }

        /// A public target carrying the given key.
        pub(super) fn public(key: FunctionKey) -> TargetFunction {
            target(key, Visibility::PublicContract)
        }

        /// A private target carrying the given key.
        pub(super) fn private(key: FunctionKey) -> TargetFunction {
            target(key, Visibility::PrivateImplementation)
        }

        /// A target carrying the given visibility and key.
        fn target(key: FunctionKey, visibility: Visibility) -> TargetFunction {
            if visibility == Visibility::BinaryEntrypoint {
                let parsed =
                    test_binary_entrypoint(key.target.package.text(), key.target.name.text());
                assert_eq!(parsed.key(), &key);
                return parsed;
            }
            TargetFunction::new(
                FunctionId {
                    key,
                    file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                    span: SourceRange::new(0, 32).expect("the span must build"),
                },
                visibility,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("an active function must become a target")
        }

        #[test]
        fn maps_every_target_that_has_contracts() {
            let inventory = inventory();
            let targets = vec![public(key("beta", "describe"))];
            let module = vec![(
                key("beta", "describe"),
                Visibility::PublicContract,
                ExplicitInputs::Present,
            )];

            let mapped = map_all(&targets, &module, &inventory).expect("the target must map");

            assert_eq!(mapped.len(), 1);
            assert!(mapped.get(&key("beta", "describe")).is_some());
        }

        #[test]
        fn refuses_a_malformed_entrypoint_in_the_selected_scope() {
            let selected = public(key("beta", "describe"));
            let module = [(
                key("beta", "helper"),
                Visibility::BinaryEntrypoint,
                ExplicitInputs::None,
            )];
            let error = map_all(&[selected], &module, &inventory())
                .expect_err("a malformed process identity must refuse");
            assert_eq!(error.targets().len(), 1);
            assert_eq!(
                error
                    .targets()
                    .first()
                    .expect("one refusal must exist")
                    .detail,
                "binary entrypoint category has an invalid structural identity"
            );
        }

        #[test]
        fn unrelated_malformed_entrypoints_do_not_poison_selection() {
            use core::slice::from_ref;
            let selected = public(key("beta", "describe"));
            let mut foreign_module = key("beta", "helper");
            foreign_module.module_path =
                ModulePath::parse("nested").expect("the module must parse");
            let mut foreign_target = key("beta", "helper");
            foreign_target.target.kind = TargetKind::Binary;
            for unrelated in [key("alpha", "helper"), foreign_module, foreign_target] {
                let module = [(
                    unrelated,
                    Visibility::BinaryEntrypoint,
                    ExplicitInputs::None,
                )];
                let mapped = map_all(from_ref(&selected), &module, &inventory())
                    .expect("unrelated identities must not affect the selected contract");
                assert_eq!(mapped.len(), 1);
                assert!(mapped.get(selected.key()).is_some());
            }
        }

        #[test]
        fn dispatches_binary_entrypoints_to_process_contracts() {
            let mut function = key("beta", "main");
            function.target.kind = TargetKind::Binary;
            let selected = target(function.clone(), Visibility::BinaryEntrypoint);
            let document = OWNER_QUALIFIED
                .replace(
                    "\"rust-suites\":{\"beta\"",
                    "\"rust-suites\":{\"beta::beta\"",
                )
                .replace("\"kind\":\"lib\"", "\"kind\":\"test\"")
                .replace("\"binary-id\":\"beta\"", "\"binary-id\":\"beta::beta\"")
                .replace("alpha::name", "main")
                .replace("beta::name::names_beta", "main::names_beta")
                .replace("beta::name::is_stable", "main::other_stable");
            let inventory = parse(
                &document,
                &Version::parse(SUPPORTED_RUNNER).expect("the pin must parse"),
            )
            .expect("the integration inventory must parse");
            let mapped = map_all(
                &[selected],
                &[(
                    function.clone(),
                    Visibility::BinaryEntrypoint,
                    ExplicitInputs::None,
                )],
                &inventory,
            )
            .expect("both process contracts must map");
            assert_eq!(mapped.len(), 1);
            assert!(mapped.get(&function).is_some());
        }

        #[test]
        fn maps_an_empty_target_set_to_an_empty_contract_map() {
            let mapped = map_all(&[], &[], &inventory()).expect("nothing must map to nothing");

            assert!(mapped.is_empty());
            assert_eq!(mapped.get(&key("beta", "describe")), None);
        }

        #[test]
        fn reports_the_exact_empty_private_scope_refusal() {
            use crate::contracts::map::Unmapped;

            let inventory = inventory();
            let root = key("beta", "private_helper");
            let nested = FunctionKey {
                module_path: ModulePath::parse("inner").expect("the nested module path must parse"),
                ..root.clone()
            };
            let targets = [private(root.clone()), private(nested.clone())];
            let module = [
                (
                    root,
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
                (
                    nested,
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ];

            let error = map_all(&targets, &module, &inventory)
                .expect_err("private targets without eligible providers must refuse");

            assert_eq!(
                error.targets(),
                &[
                    Unmapped {
                        qualified: String::from("inner::private_helper"),
                        detail: String::from(
                            "inner::private_helper is private and has no eligible public contract in its logical module inner",
                        ),
                        remedy: concat!(
                            "if a genuine production entrypoint or public interface reaches the private function ",
                            "in a supported production configuration, refactor it so an eligible production public ",
                            "contract in the same Cargo target and logical module reaches it; ",
                            "remove it only after proving it unreachable through every genuine production entrypoint ",
                            "and public interface in every supported production configuration, including other logical modules; ",
                            "do not widen private visibility merely for RTI eligibility; ",
                            "never add a test-only public API or a direct private-function contract",
                        ),
                    },
                    Unmapped {
                        qualified: String::from("private_helper"),
                        detail: String::from(
                            "private_helper is private and has no eligible public contract in its logical module ",
                        ),
                        remedy: concat!(
                            "if a genuine production entrypoint or public interface reaches the private function ",
                            "in a supported production configuration, refactor it so an eligible production public ",
                            "contract in the same Cargo target and logical module reaches it; ",
                            "remove it only after proving it unreachable through every genuine production entrypoint ",
                            "and public interface in every supported production configuration, including other logical modules; ",
                            "do not widen private visibility merely for RTI eligibility; ",
                            "never add a test-only public API or a direct private-function contract",
                        ),
                    },
                ]
            );
        }

        #[test]
        fn reports_every_unmapped_target_in_one_pass() {
            let inventory = inventory();
            let targets = vec![
                public(key("alpha", "issue_token")),
                public(key("alpha", "absent_function")),
            ];
            let module = vec![(
                key("alpha", "issue_token"),
                Visibility::PublicContract,
                ExplicitInputs::Present,
            )];

            let error =
                map_all(&targets, &module, &inventory).expect_err("both targets must refuse");

            assert_eq!(error.targets().len(), 2);
        }

        #[test]
        fn names_the_corrective_action_for_each_unmapped_target() {
            let inventory = inventory();
            let targets = vec![public(key("alpha", "absent_function"))];
            let module = vec![(
                key("alpha", "absent_function"),
                Visibility::PublicContract,
                ExplicitInputs::Present,
            )];

            let error = map_all(&targets, &module, &inventory).expect_err("the target must refuse");

            assert!(
                error
                    .to_string()
                    .contains("add at least one test below the reported contract prefix"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn maps_same_named_functions_on_distinct_owners() {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            let inventory = parse(OWNER_QUALIFIED, &runner).expect("the inventory must parse");
            let alpha = Owner::Inherent {
                type_path: TypePath::parse("Alpha").expect("the type path must parse"),
            };
            let beta = Owner::Inherent {
                type_path: TypePath::parse("Beta").expect("the type path must parse"),
            };
            let alpha_key = key_with("beta", "name", alpha);
            let beta_key = key_with("beta", "name", beta);
            let targets = vec![public(alpha_key.clone()), public(beta_key.clone())];
            let module = vec![
                (
                    alpha_key,
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
                (
                    beta_key,
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
            ];

            let mapped = map_all(&targets, &module, &inventory)
                .expect("distinct owners must map to distinct contract namespaces");

            assert_eq!(mapped.len(), 2);
        }

        #[test]
        fn keeps_case_distinct_functions_and_test_leaves_separate() {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            let inventory = parse(CASE_DISTINCT, &runner).expect("the inventory must parse");
            let lower = key("beta", "render");
            let upper = key("beta", "Render");
            let targets = vec![public(lower.clone()), public(upper.clone())];
            let module = [lower.clone(), upper.clone()]
                .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present));

            let mapped = map_all(&targets, &module, &inventory)
                .expect("case-distinct functions must map independently");
            let lower_tests = mapped
                .get(&lower)
                .expect("the lowercase function must map")
                .unit()
                .tests()
                .map(|test| test.name.to_string())
                .collect::<Vec<_>>();
            let upper_tests = mapped
                .get(&upper)
                .expect("the uppercase function must map")
                .unit()
                .tests()
                .map(|test| test.name.to_string())
                .collect::<Vec<_>>();

            assert_eq!(lower_tests, ["tests::render::Case"]);
            assert_eq!(upper_tests, ["tests::Render::case"]);
        }

        #[test]
        fn refuses_distinct_owners_that_project_to_one_namespace() {
            let url = key_with(
                "beta",
                "parse",
                Owner::Inherent {
                    type_path: TypePath::parse("Url").expect("the type path must parse"),
                },
            );
            let acronym = key_with(
                "beta",
                "parse",
                Owner::Inherent {
                    type_path: TypePath::parse("URL").expect("the type path must parse"),
                },
            );
            let module = [url.clone(), acronym]
                .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present));

            let error = map_all(&[public(url)], &module, &inventory())
                .expect_err("the projected collision must refuse");

            assert!(error.to_string().contains("tests::url::parse"));
        }

        #[test]
        fn reports_a_contract_failure_class() {
            let inventory = inventory();
            let targets = vec![public(key("alpha", "absent_function"))];
            let module = vec![(
                key("alpha", "absent_function"),
                Visibility::PublicContract,
                ExplicitInputs::Present,
            )];

            let error = map_all(&targets, &module, &inventory).expect_err("the target must refuse");

            assert_eq!(error.class(), FailureClass::Contract);
        }

        #[test]
        fn maps_a_private_target_through_its_modules_public_contracts() {
            let inventory = inventory();
            let id = FunctionId {
                key: key("beta", "is_large"),
                file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                span: SourceRange::new(0, 32).expect("the span must build"),
            };
            let target = TargetFunction::new(
                id,
                Visibility::PrivateImplementation,
                ExplicitInputs::Present,
                &CfgActivity::Active,
            )
            .expect("an active function must become a target");
            let module = vec![
                (
                    key("beta", "describe"),
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                ),
                (
                    key("beta", "is_large"),
                    Visibility::PrivateImplementation,
                    ExplicitInputs::Present,
                ),
            ];

            let mapped =
                map_all(&[target], &module, &inventory).expect("the private target must map");

            let scopes: Vec<String> = mapped
                .entries()
                .map(|(_key, contracts)| contracts.unit().scope())
                .collect();
            assert_eq!(scopes, vec!["tests::describe".to_owned()]);
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "generated values and fixed fixture identities must satisfy their constructors"
)]
mod proptests {
    use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
    use crate::discover::current::test_binary_entrypoint;
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier, ModulePath,
        Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::{RepositoryPath, Version};

    const LIST_ALL: &str = include_str!("../../fixture-harness/fixtures/nextest/list-all.json");

    fn inventory() -> TestInventory {
        let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
        parse(LIST_ALL, &runner).expect("the inventory must parse")
    }

    fn key_with(package: &str, name: &str, owner: Owner) -> FunctionKey {
        FunctionKey {
            target: CargoTarget {
                package: PackageName::parse(package).expect("the package must parse"),
                name: TargetName::parse(package).expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner,
            name: Identifier::parse(name).expect("the function name must parse"),
        }
    }

    fn key(package: &str, name: &str) -> FunctionKey {
        key_with(package, name, Owner::Free)
    }

    fn target(key: FunctionKey, visibility: Visibility) -> TargetFunction {
        if visibility == Visibility::BinaryEntrypoint {
            let parsed = test_binary_entrypoint(key.target.package.text(), key.target.name.text());
            assert_eq!(parsed.key(), &key);
            return parsed;
        }
        TargetFunction::new(
            FunctionId {
                key,
                file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                span: SourceRange::new(0, 64).expect("the span must build"),
            },
            visibility,
            ExplicitInputs::Present,
            &CfgActivity::Active,
        )
        .expect("the active function must become a target")
    }

    mod map_all {
        use super::{inventory, key, key_with, target};
        use crate::contracts::map::map_all;
        use crate::model::function::{ExplicitInputs, Owner, TypePath, Visibility};
        use proptest::prelude::{ProptestConfig, any, prop_assert, prop_assert_eq, proptest};

        proptest! {
            #[test]
            fn dispatches_generated_binary_process_contracts(ignored in any::<bool>()) {
                use crate::contracts::inventory::{SUPPORTED_RUNNER, parse};
                use crate::model::function::TargetKind;
                use crate::model::repository::Version;

                let mut function = key("beta", "main");
                function.target.kind = TargetKind::Binary;
                let test_count: usize = 2;
                #[expect(clippy::disallowed_methods, reason = "serde_json's builder unwraps serialization of these infallible primitive fixture values")]
                let document = serde_json::json!({
                    "test-count": test_count,
                    "rust-suites": {"beta::beta": {
                        "package-name": "beta", "binary-id": "beta::beta",
                        "binary-name": "beta", "kind": "test", "status": "listed",
                        "testcases": {
                            "tests::main::unit": {"ignored": ignored, "filter-match": {"status": "matches"}},
                            "proptests::main::property": {"ignored": false, "filter-match": {"status": "matches"}}
                        }
                    }}
                }).to_string();
                let inventory = parse(&document, &Version::parse(SUPPORTED_RUNNER).expect("the pin must parse")).expect("the generated inventory must validate");
                let selected = target(function.clone(), Visibility::BinaryEntrypoint);
                let mapped = map_all(&[selected], &[(function.clone(), Visibility::BinaryEntrypoint, ExplicitInputs::None)], &inventory);
                if ignored {
                    let error = mapped.expect_err("the ignored required provider must refuse");
                    prop_assert_eq!(error.targets().len(), 1);
                    let refusal = error.targets().first().expect("one refusal must exist");
                    prop_assert_eq!(&refusal.qualified, &function.qualified());
                    prop_assert_eq!(&refusal.detail, &format!("the required contract test beta::beta::tests::main::unit of {} is ignored and would not run", function.qualified()));
                } else {
                    let contracts = mapped.expect("the process providers must map");
                    prop_assert_eq!(contracts.len(), 1);
                    let pair = contracts.get(&function).expect("the entrypoint must have contracts");
                    prop_assert_eq!(pair.unit().tests().map(ToString::to_string).collect::<Vec<_>>(), vec!["beta::beta::tests::main::unit"]);
                    let property = pair.property().expect("process inputs require property coverage");
                    prop_assert_eq!(property.tests().map(ToString::to_string).collect::<Vec<_>>(), vec!["beta::beta::proptests::main::property"]);
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn every_target_set_maps_completely_or_refuses_before_partial_success(reverse in any::<bool>()) {
                let valid_key = key("beta", "describe");
                let valid_module = vec![(
                    valid_key.clone(),
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                )];
                let valid = map_all(
                    &[target(valid_key, Visibility::PublicContract)],
                    &valid_module,
                    &inventory(),
                );
                let missing_key = key("alpha", "absent_function");
                let missing = map_all(
                    &[target(missing_key.clone(), Visibility::PublicContract)],
                    &[(
                        missing_key,
                        Visibility::PublicContract,
                        ExplicitInputs::Present,
                    )],
                    &inventory(),
                );
                let private_key = key("beta", "private_helper");
                let private = map_all(
                    &[target(private_key.clone(), Visibility::PrivateImplementation)],
                    &[
                        (
                            key("beta", "describe"),
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            private_key,
                            Visibility::PrivateImplementation,
                            ExplicitInputs::Present,
                        ),
                    ],
                    &inventory(),
                );
                let url = key_with(
                    "beta",
                    "parse",
                    Owner::Inherent {
                        type_path: TypePath::parse("Url").expect("the owner must parse"),
                    },
                );
                let acronym = key_with(
                    "beta",
                    "parse",
                    Owner::Inherent {
                        type_path: TypePath::parse("URL").expect("the owner must parse"),
                    },
                );
                let mut collision_module = [url.clone(), acronym]
                    .map(|key| (key, Visibility::PublicContract, ExplicitInputs::Present));
                if reverse {
                    collision_module.reverse();
                }
                let collision = map_all(
                    &[target(url, Visibility::PublicContract)],
                    &collision_module,
                    &inventory(),
                );
                let empty = map_all(&[], &[], &inventory());

                prop_assert!(valid.is_ok());
                prop_assert!(private.is_ok());
                prop_assert!(missing.is_err());
                prop_assert!(collision.is_err());
                prop_assert!(empty.is_ok());
            }
        }
    }

    mod preflight {
        use super::{key, key_with, target};
        use crate::contracts::map::preflight;
        use crate::model::function::{
            CargoTarget, ExplicitInputs, FunctionKey, ModulePath, Owner, PackageName, TraitPath,
            TypePath, Visibility,
        };
        use proptest::prelude::{ProptestConfig, any, prop_assert, prop_assert_eq, proptest};

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn malformed_entrypoints_refuse_only_in_the_selected_scope(name in "[a-z]{1,12}") {
                use crate::model::function::TargetKind;

                let scopes: [u8; 4] = [0, 1, 2, 3];
                for scope in scopes {
                let selected = target(key("beta", "describe"), Visibility::PublicContract);
                let mut candidate = key("beta", &name);
                match scope {
                    1 => candidate.target.package = PackageName::parse("other").expect("the package must parse"),
                    2 => candidate.target.kind = TargetKind::Binary,
                    3 => candidate.module_path = ModulePath::parse("nested").expect("the module must parse"),
                    _ => {}
                }
                let result = preflight(&[selected], &[(candidate.clone(), Visibility::BinaryEntrypoint, ExplicitInputs::None)]);
                if scope == 0 {
                    let error = result.expect_err("the malformed entrypoint in the selected scope must refuse");
                    prop_assert_eq!(error.targets().len(), 1);
                    let refusal = error.targets().first().expect("one refusal must exist");
                    prop_assert_eq!(&refusal.qualified, &candidate.qualified());
                    prop_assert_eq!(&refusal.detail, "binary entrypoint category has an invalid structural identity");
                } else {
                    prop_assert!(result.is_ok());
                }
                }
            }

            #[test]
            fn every_relevant_scope_is_unique_or_reports_all_colliders(reverse in any::<bool>()) {
                let url = key_with(
                    "beta",
                    "parse",
                    Owner::Inherent {
                        type_path: TypePath::parse("Url").expect("the owner must parse"),
                    },
                );
                let acronym = key_with(
                    "beta",
                    "parse",
                    Owner::Inherent {
                        type_path: TypePath::parse("URL").expect("the owner must parse"),
                    },
                );
                let mut collision_module = vec![
                    (
                        url.clone(),
                        Visibility::PublicContract,
                        ExplicitInputs::Present,
                    ),
                    (
                        acronym,
                        Visibility::PublicContract,
                        ExplicitInputs::Present,
                    ),
                ];
                if reverse {
                    collision_module.reverse();
                }
                let public_collision = preflight(
                    &[target(url.clone(), Visibility::PublicContract)],
                    &collision_module,
                );
                let private_collision = preflight(
                    &[target(key("beta", "helper"), Visibility::PrivateImplementation)],
                    &collision_module,
                );
                let unique = preflight(
                    &[target(url.clone(), Visibility::PublicContract)],
                    &[(
                        url.clone(),
                        Visibility::PublicContract,
                        ExplicitInputs::Present,
                    )],
                );
                let duplicate = preflight(
                    &[target(url.clone(), Visibility::PublicContract)],
                    &[
                        (
                            url.clone(),
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            url.clone(),
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                    ],
                );
                let free = key_with("beta", "url", Owner::Free);
                let method = key_with(
                    "beta",
                    "parse",
                    Owner::Inherent {
                        type_path: TypePath::parse("Url").expect("the owner must parse"),
                    },
                );
                let ancestor = preflight(
                    &[target(free.clone(), Visibility::PublicContract)],
                    &[
                        (
                            free,
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            method,
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                    ],
                );
                let descendant = key_with(
                    "beta",
                    "parse",
                    Owner::Inherent {
                        type_path: TypePath::parse("Url").expect("the owner must parse"),
                    },
                );
                let descendant_ancestor = preflight(
                    &[target(descendant.clone(), Visibility::PublicContract)],
                    &[
                        (
                            key_with("beta", "url", Owner::Free),
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            descendant,
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                    ],
                );
                let private_ancestor = preflight(
                    &[target(key("beta", "helper"), Visibility::PrivateImplementation)],
                    &[
                        (
                            key_with("beta", "url", Owner::Free),
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            key_with(
                                "beta",
                                "parse",
                                Owner::Inherent {
                                    type_path: TypePath::parse("Url")
                                        .expect("the owner must parse"),
                                },
                            ),
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                    ],
                );
                let unrelated = key_with("beta", "other", Owner::Free);
                let unrelated_ancestor = preflight(
                    &[target(unrelated.clone(), Visibility::PublicContract)],
                    &[
                        (
                            key_with("beta", "url", Owner::Free),
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            key_with(
                                "beta",
                                "parse",
                                Owner::Inherent {
                                    type_path: TypePath::parse("Url")
                                        .expect("the owner must parse"),
                                },
                            ),
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            unrelated,
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                    ],
                );
                let lower = key_with("beta", "render", Owner::Free);
                let upper = key_with("beta", "Render", Owner::Free);
                let case_distinct = preflight(
                    &[target(lower.clone(), Visibility::PublicContract)],
                    &[
                        (
                            lower,
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            upper,
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                    ],
                );
                let owner = format!("{}a", "aA".repeat(127));
                let unprojectable_key = key_with(
                    "beta",
                    "parse",
                    Owner::Inherent {
                        type_path: TypePath::parse(&owner).expect("the source owner must parse"),
                    },
                );
                let unprojectable = preflight(
                    &[target(
                        unprojectable_key.clone(),
                        Visibility::PublicContract,
                    )],
                    &[(
                        unprojectable_key.clone(),
                        Visibility::PublicContract,
                        ExplicitInputs::Present,
                    )],
                );
                let mut other_module = unprojectable_key.clone();
                other_module.module_path =
                    ModulePath::parse("other").expect("the other module must parse");
                let other_package = FunctionKey {
                    target: CargoTarget {
                        package: PackageName::parse("other").expect("the package must parse"),
                        ..url.target.clone()
                    },
                    ..url.clone()
                };
                let private = FunctionKey {
                    owner: unprojectable_key.owner,
                    ..key("beta", "private")
                };
                let irrelevant = FunctionKey {
                    module_path: ModulePath::parse("other").expect("the other module must parse"),
                    ..key("beta", "other")
                };
                let ignores_irrelevant = preflight(
                    &[target(url.clone(), Visibility::PublicContract)],
                    &[
                        (
                            url,
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            private,
                            Visibility::PrivateImplementation,
                            ExplicitInputs::Present,
                        ),
                        (
                            other_package,
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            other_module,
                            Visibility::PublicContract,
                            ExplicitInputs::Present,
                        ),
                        (
                            irrelevant,
                            Visibility::PrivateImplementation,
                            ExplicitInputs::Present,
                        ),
                    ],
                );
                let empty = preflight(&[], &[]);

                prop_assert!(public_collision.is_err());
                prop_assert!(private_collision.is_err());
                prop_assert!(unique.is_ok());
                prop_assert!(duplicate.is_err());
                prop_assert!(ancestor.is_err());
                prop_assert!(descendant_ancestor.is_err());
                prop_assert!(private_ancestor.is_err());
                prop_assert!(unrelated_ancestor.is_ok());
                prop_assert!(case_distinct.is_ok());
                prop_assert!(unprojectable.is_err());
                prop_assert!(ignores_irrelevant.is_ok());
                prop_assert!(empty.is_ok());
            }

            #[test]
            fn recursive_ancestor_collision_refusal_is_order_invariant_for_direct_selection(
                reverse in any::<bool>(),
            ) {
                let recursive = key_with(
                    "beta",
                    "from",
                    Owner::Trait {
                        trait_path: TraitPath::parse("Convert<Outer<Inner>>")
                            .expect("the recursive trait must parse"),
                        type_path: TypePath::parse("Error")
                            .expect("the implementing type must parse"),
                    },
                );
                let descendant = key_with(
                    "beta",
                    "child",
                    Owner::Inherent {
                        type_path: TypePath::parse("Error::Convert::From::Outer")
                            .expect("the descendant type must parse"),
                    },
                );
                let mut module = vec![
                    (
                        recursive.clone(),
                        Visibility::PublicContract,
                        ExplicitInputs::Present,
                    ),
                    (
                        descendant,
                        Visibility::PublicContract,
                        ExplicitInputs::Present,
                    ),
                ];
                if reverse {
                    module.reverse();
                }

                let error = preflight(
                    &[target(recursive, Visibility::PublicContract)],
                    &module,
                )
                .expect_err("a direct query must retain the recursive ancestor collision");
                let rendered = error.to_string();

                prop_assert!(rendered.contains(
                    "tests::error::convert::from::outer"
                ));
                prop_assert!(rendered.contains(
                    "tests::error::convert::from::outer::child"
                ));
                prop_assert!(rendered.contains(
                    "<Convert<Outer<Inner>> for Error>::from"
                ));
                prop_assert!(rendered.contains(
                    "Error::Convert::From::Outer::child"
                ));
            }
        }
    }
}
