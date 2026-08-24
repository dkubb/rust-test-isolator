//! Contract mapping for a whole invocation (ARCHITECTURE
//! Section 8.2; IDEA Section 5.3).
//!
//! Every discovered target is mapped before any test runs, and every
//! target that cannot be mapped is reported. The mapper does not stop
//! at the first refusal: a developer who has just changed five
//! functions should learn about all five missing contracts in one
//! pass rather than one per re-run.
//!
//! Two production functions in one module whose contract prefixes are
//! equal — same module and same item name on different owners — are a
//! collision the name-only convention cannot resolve. IDEA Section 5.3
//! requires reporting it and refusing rather than verifying one
//! function through another's tests, and the tool never invents a
//! private owner-qualified naming extension to paper over it.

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
use crate::contracts::public::{Contracts, map_public};
use crate::failure::FailureClass;
use crate::model::function::{ExplicitInputs, FunctionKey, TargetFunction, Visibility};
use core::error;
use core::fmt;
use std::collections::BTreeMap;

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
    if let Some(colliding) = collision(key, module) {
        return Err(Unmapped {
            qualified: key.qualified(),
            detail: format!(
                "the contract prefix is shared with {colliding}, which the name-only \
                 convention cannot distinguish"
            ),
            remedy: "rename one function, or move one to its own module",
        });
    }
    let mapped = match target.visibility() {
        Visibility::PublicContract => map_public(target, inventory),
        Visibility::PrivateImplementation => map_private(target, module, inventory),
    };
    mapped.map_err(|failure| Unmapped {
        qualified: key.qualified(),
        detail: failure.to_string(),
        remedy: failure.remedy(),
    })
}

/// The rendering of a function whose contract prefix collides with
/// this target's, when the module declares one.
fn collision(
    key: &FunctionKey,
    module: &[(FunctionKey, Visibility, ExplicitInputs)],
) -> Option<String> {
    module
        .iter()
        .map(|entry| &entry.0)
        .find(|candidate| {
            candidate.target == key.target
                && candidate.module_path == key.module_path
                && candidate.name == key.name
                && candidate.owner != key.owner
        })
        .map(FunctionKey::qualified)
}

#[cfg(test)]
/// Report tests: the complete unmapped report and the collision the
/// name-only convention cannot resolve, grouped by contract function.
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

    mod map_all {
        use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
        use crate::contracts::map::map_all;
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

        /// The parsed fixture inventory.
        fn inventory() -> TestInventory {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            parse(LIST_ALL, &runner).expect("the document must parse")
        }

        /// A root-module key in the named package with the given owner.
        fn key_with(package: &str, name: &str, owner: Owner) -> FunctionKey {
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
        fn public(key: FunctionKey) -> TargetFunction {
            let id = FunctionId {
                key,
                file: RepositoryPath::parse("src/lib.rs").expect("the path must parse"),
                span: SourceRange::new(0, 32).expect("the span must build"),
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
        fn maps_an_empty_target_set_to_an_empty_contract_map() {
            let mapped = map_all(&[], &[], &inventory()).expect("nothing must map to nothing");

            assert!(mapped.is_empty());
            assert_eq!(mapped.get(&key("beta", "describe")), None);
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
        #[should_panic(expected = "distinct owners must map to distinct contract namespaces")]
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
