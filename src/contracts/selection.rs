//! Exact selection projection and round-trip validation
//! (ARCHITECTURE Sections 8.1 and 10.1).
//!
//! A filterset string is only a serialized projection of the intended
//! `TestId` set, so it is never trusted on its own. The adapter
//! renders `package(=<pkg>) & ((binary_id(=<binary>) & test(=<name>)) | …)`,
//! lists again with
//! that expression, and compares the runner's matched set back to the
//! intended set before a single test runs. That round-trip is the
//! ratified Stage 0.5 requirement and it is what turns a string into
//! evidence.
//!
//! `--ignore-default-filter` is mandatory. The spike proved that a
//! repository `.config/nextest.toml` default filter silently masks an
//! exactly selected test, reporting it as a `default-filter` mismatch
//! rather than an error, so a run without the flag can quietly verify
//! nothing.
//!
//! The unqualified `test(=…)` predicate matches across packages and test
//! binaries. The expression therefore conjoins both `package(=…)` and the
//! retained nextest `binary_id(=…)`; one selection may never span two
//! packages.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible projection is intentionally expressed with `?` for readability"
)]
#![cfg_attr(
    test,
    expect(
        clippy::arbitrary_source_item_ordering,
        reason = "tests group by public contract after their shared fixture helpers"
    )
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each projection step is one named single-call helper so the rules stay reviewable"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::contracts::inventory::TestInventory;
use crate::failure::FailureClass;
use crate::model::contract::{ContractSet, Property, TestId, Unit};
use crate::model::function::PackageName;
use core::error;
use core::fmt;
use std::collections::BTreeSet;

/// The flag that keeps a repository default filter from silently
/// masking an exactly selected test.
pub const IGNORE_DEFAULT_FILTER: &str = "--ignore-default-filter";

/// One failure while projecting or validating a selection.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the projection refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// An exact filterset for zero tests would select nothing.
    EmptySelection,
    /// One selection names tests in more than one package, which no
    /// single `package(=…)` conjunction can express.
    MixedPackages {
        /// The packages the selection names, in canonical order.
        packages: Vec<String>,
    },
    /// The runner's matched set is not the intended set.
    Projection {
        /// Intended tests the runner did not match.
        missing: Vec<String>,
        /// Tests the runner matched that were not intended.
        extra: Vec<String>,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    ///
    /// A projection that does not round-trip is a contract failure:
    /// the convention named tests the runner does not agree exist.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match *self {
            Self::EmptySelection | Self::Projection { .. } | Self::MixedPackages { .. } => {
                FailureClass::Contract
            }
        }
    }

    /// The next useful corrective action (IDEA Section 5.8).
    #[inline]
    #[must_use]
    pub const fn remedy(&self) -> &'static str {
        match *self {
            Self::EmptySelection => "add at least one contract test for the target function",
            Self::MixedPackages { .. } => "verify one package's contracts per task",
            Self::Projection { .. } => {
                "re-run after the reported tests are added, renamed, or un-ignored"
            }
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySelection => {
                write!(f, "an exact selection requires at least one test")
            }
            Self::MixedPackages { packages } => write!(
                f,
                "one selection cannot span the packages {}",
                packages.join(", ")
            ),
            Self::Projection { missing, extra } => write!(
                f,
                "the rendered selection does not round-trip: missing [{}], unexpected [{}]",
                missing.join(", "),
                extra.join(", ")
            ),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// The union of one target's unit and property contracts, which is
/// exactly what a default-mode task runs (IDEA Section 5.4).
#[inline]
#[must_use]
pub fn union<'set>(
    unit: &'set ContractSet<Unit>,
    property: &'set ContractSet<Property>,
) -> Vec<&'set TestId> {
    let mut selected: BTreeSet<&TestId> = unit.tests().collect();
    selected.extend(property.tests());
    selected.into_iter().collect()
}

/// Renders the exact filterset selecting precisely the named tests.
///
/// # Errors
///
/// Returns an error when the selection is empty, spans more than one
/// package.
#[inline]
pub fn render(tests: &[&TestId]) -> Result<String, Error> {
    let package = single_package(tests)?;
    let mut clauses: Vec<String> = Vec::with_capacity(tests.len());
    for test in tests {
        let name = test.name.to_string();
        let binary = test.binary.runner_id.text();
        clauses.push(format!("(binary_id(={binary}) & test(={name}))"));
    }
    Ok(format!("package(={package}) & ({})", clauses.join(" | ")))
}

/// The argument vector that lists exactly one rendered selection.
///
/// `--ignore-default-filter` is not optional: without it a repository
/// default filter masks the selection and the round-trip would compare
/// against a silently narrowed set.
#[inline]
#[must_use]
pub fn list_arguments(filterset: &str) -> [String; 8] {
    [
        "nextest".to_owned(),
        "list".to_owned(),
        "--workspace".to_owned(),
        "--message-format".to_owned(),
        "json".to_owned(),
        IGNORE_DEFAULT_FILTER.to_owned(),
        "-E".to_owned(),
        filterset.to_owned(),
    ]
}

/// Proves that a re-listed inventory matches exactly the intended
/// tests.
///
/// # Errors
///
/// Returns an error when the runner matched a different set, naming
/// every missing and unexpected test.
#[inline]
pub fn verify(intended: &[&TestId], relisted: &TestInventory) -> Result<(), Error> {
    if intended.is_empty() {
        return Err(Error::EmptySelection);
    }
    let wanted: BTreeSet<String> = intended.iter().copied().map(TestId::to_string).collect();
    let matched: BTreeSet<String> = relisted
        .matched()
        .into_iter()
        .map(TestId::to_string)
        .collect();
    let missing: Vec<String> = wanted.difference(&matched).cloned().collect();
    let extra: Vec<String> = matched.difference(&wanted).cloned().collect();
    if missing.is_empty() && extra.is_empty() {
        return Ok(());
    }
    Err(Error::Projection { missing, extra })
}

/// The single package one selection names.
fn single_package<'set>(tests: &[&'set TestId]) -> Result<&'set PackageName, Error> {
    let packages: BTreeSet<&PackageName> = tests.iter().map(|test| &test.binary.package).collect();
    let mut named = packages.iter();
    match (named.next(), named.next()) {
        (None, _) => Err(Error::EmptySelection),
        (Some(only), None) => Ok(only),
        (Some(_), Some(_)) => Err(Error::MixedPackages {
            packages: packages.into_iter().map(PackageName::to_string).collect(),
        }),
    }
}

#[cfg(test)]
/// Projection tests: the rendered filterset, the mandatory flag, and
/// the round-trip that turns a string back into evidence, grouped by
/// contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    mod error {
        mod class {
            use crate::contracts::selection::Error;
            use crate::failure::FailureClass;

            #[test]
            fn classifies_every_selection_refusal_as_a_contract_failure() {
                let errors = [
                    Error::EmptySelection,
                    Error::MixedPackages {
                        packages: vec!["alpha".to_owned(), "beta".to_owned()],
                    },
                    Error::Projection {
                        missing: vec!["alpha::missing".to_owned()],
                        extra: vec!["alpha::extra".to_owned()],
                    },
                ];

                let observed: Vec<FailureClass> = errors.iter().map(Error::class).collect();

                assert_eq!(observed, vec![FailureClass::Contract; errors.len()]);
            }
        }

        mod remedy {
            use crate::contracts::selection::Error;

            #[test]
            fn gives_every_selection_refusal_its_exact_remedy() {
                let errors = [
                    Error::EmptySelection,
                    Error::MixedPackages {
                        packages: vec!["alpha".to_owned(), "beta".to_owned()],
                    },
                    Error::Projection {
                        missing: vec!["alpha::missing".to_owned()],
                        extra: vec!["alpha::extra".to_owned()],
                    },
                ];
                let remedies = [
                    "add at least one contract test for the target function",
                    "verify one package's contracts per task",
                    "re-run after the reported tests are added, renamed, or un-ignored",
                ];

                let observed: Vec<&str> = errors.iter().map(Error::remedy).collect();

                assert_eq!(observed, remedies);
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::contracts::selection::Error;

                    #[test]
                    fn renders_every_selection_refusal_exactly() {
                        let cases = [
                            (
                                Error::EmptySelection,
                                "an exact selection requires at least one test",
                            ),
                            (
                                Error::MixedPackages {
                                    packages: vec!["alpha".to_owned(), "beta".to_owned()],
                                },
                                "one selection cannot span the packages alpha, beta",
                            ),
                            (
                                Error::Projection {
                                    missing: vec!["alpha::missing".to_owned()],
                                    extra: vec!["alpha::extra".to_owned()],
                                },
                                "the rendered selection does not round-trip: missing [alpha::missing], unexpected [alpha::extra]",
                            ),
                        ];

                        let observed: Vec<String> = cases
                            .iter()
                            .map(|(error, _expected)| error.to_string())
                            .collect();
                        let expected: Vec<&str> =
                            cases.iter().map(|(_error, expected)| *expected).collect();

                        assert_eq!(observed, expected);
                    }
                }
            }
        }
    }

    use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
    use crate::model::contract::{BinaryKind, RunnerBinaryId, TestBinaryId, TestId, TestName};
    use crate::model::function::{
        CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
        TargetName,
    };
    use crate::model::repository::Version;

    /// One test identity in the named package.
    fn test_id(package: &str, name: &str) -> TestId {
        test_id_in_binary(package, package, name)
    }

    /// One test identity in an explicit nextest binary.
    fn test_id_in_binary(package: &str, binary: &str, name: &str) -> TestId {
        TestId {
            binary: TestBinaryId {
                package: PackageName::parse(package).expect("the package must parse"),
                target: TargetName::parse(package).expect("the target must parse"),
                kind: BinaryKind::Library,
                runner_id: RunnerBinaryId::parse(binary).expect("the binary ID must parse"),
            },
            name: TestName::parse(name).expect("the name must parse"),
        }
    }

    /// One root-module function key in `alpha`.
    fn function_key(name: &str) -> FunctionKey {
        FunctionKey {
            target: CargoTarget {
                package: PackageName::parse("alpha").expect("the package must parse"),
                name: TargetName::parse("alpha").expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner: Owner::Free,
            name: Identifier::parse(name).expect("the function name must parse"),
        }
    }

    mod union {
        use super::super::union;
        use super::{function_key, test_id};
        use crate::contracts::public::prefix_of;
        use crate::model::contract::{ContractSet, Property, Unit};

        #[test]
        fn combines_unit_and_property_contracts_in_canonical_order() {
            let key = function_key("double");
            let unit = ContractSet::new(
                key.clone(),
                prefix_of::<Unit>(&key).expect("the unit prefix must project"),
                vec![test_id("alpha", "tests::double::works")],
            )
            .expect("the unit set must build");
            let property = ContractSet::new(
                key.clone(),
                prefix_of::<Property>(&key).expect("the property prefix must project"),
                vec![test_id("alpha", "proptests::double::holds")],
            )
            .expect("the property set must build");

            let selected = union(&unit, &property)
                .into_iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();

            assert_eq!(
                selected,
                vec![
                    "alpha::proptests::double::holds".to_owned(),
                    "alpha::tests::double::works".to_owned(),
                ]
            );
        }
    }

    /// An inventory listing the named tests as matches.
    fn matched_inventory(package: &str, names: &[&str]) -> TestInventory {
        let cases: Vec<String> = names
            .iter()
            .map(|name| {
                format!(
                    "\"{name}\":{{\"ignored\":false,\"filter-match\":{{\"status\":\"matches\"}}}}"
                )
            })
            .collect();
        let document = format!(
            "{{\"test-count\":{},\"rust-suites\":{{\"{package}\":{{\"package-name\":\"{package}\",\
             \"binary-id\":\"{package}\",\"binary-name\":\"{package}\",\"kind\":\"lib\",\
             \"status\":\"listed\",\"testcases\":{{{}}}}}}}}}",
            names.len(),
            cases.join(",")
        );
        let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
        parse(&document, &runner).expect("the document must parse")
    }

    mod render {
        use super::super::render;
        use super::{test_id, test_id_in_binary};

        #[test]
        fn conjoins_the_package_with_the_exact_name_alternation() {
            let first = test_id("alpha", "tests::double::doubles_two");
            let second = test_id("alpha", "proptests::double::holds");

            let rendered = render(&[&first, &second]).expect("the selection must render");

            assert_eq!(
                rendered,
                "package(=alpha) & ((binary_id(=alpha) & \
                 test(=tests::double::doubles_two)) | (binary_id(=alpha) & \
                 test(=proptests::double::holds)))"
            );
        }

        #[test]
        fn refuses_an_empty_selection() {
            let error = render(&[]).expect_err("an empty selection must refuse");

            assert!(
                error.to_string().contains("at least one test"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_selection_spanning_two_packages() {
            let first = test_id("alpha", "tests::double::doubles_two");
            let second = test_id("beta", "tests::double::doubles_two");

            let error = render(&[&first, &second]).expect_err("a mixed selection must refuse");

            assert!(
                error.to_string().contains("cannot span the packages"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn renders_a_hyphenated_package_name() {
            let test = test_id("alpha-beta", "tests::double::works");

            let rendered = render(&[&test]).expect("a dashed package must render");

            assert_eq!(
                rendered,
                "package(=alpha-beta) & ((binary_id(=alpha-beta) & \
                 test(=tests::double::works)))"
            );
        }

        #[test]
        fn qualifies_a_duplicate_name_with_the_retained_binary_id() {
            let test = test_id_in_binary("alpha", "alpha::collision", "tests::double::works");

            let rendered = render(&[&test]).expect("the binary selection must render");

            assert_eq!(
                rendered,
                "package(=alpha) & ((binary_id(=alpha::collision) & \
                 test(=tests::double::works)))"
            );
        }
    }

    mod list_arguments {
        use super::super::{IGNORE_DEFAULT_FILTER, list_arguments};

        #[test]
        fn always_passes_the_default_filter_override() {
            let arguments = list_arguments("package(=alpha) & (test(=tests::a::b))");

            assert!(
                arguments.contains(&IGNORE_DEFAULT_FILTER.to_owned()),
                "the mandatory flag is missing: {arguments:?}"
            );
        }

        #[test]
        fn always_selects_the_workspace() {
            let arguments = list_arguments("package(=alpha) & (test(=tests::a::b))");

            assert!(
                arguments.contains(&"--workspace".to_owned()),
                "the workspace flag is missing: {arguments:?}"
            );
        }

        #[test]
        fn requests_the_machine_readable_list() {
            let arguments = list_arguments("package(=alpha) & (test(=tests::a::b))");

            assert_eq!(
                arguments.first().map(String::as_str),
                Some("nextest"),
                "the vector must invoke nextest: {arguments:?}"
            );
            assert!(
                arguments.contains(&"json".to_owned()),
                "the vector must request JSON: {arguments:?}"
            );
        }
    }

    mod verify {
        use super::super::verify;
        use super::{matched_inventory, test_id};

        #[test]
        fn accepts_a_selection_that_round_trips_exactly() {
            let intended = test_id("alpha", "tests::double::doubles_two");
            let relisted = matched_inventory("alpha", &["tests::double::doubles_two"]);

            let checked = verify(&[&intended], &relisted);

            assert_eq!(checked, Ok(()));
        }

        #[test]
        fn reports_an_intended_test_the_runner_did_not_match() {
            let intended = test_id("alpha", "tests::double::doubles_two");
            let other = test_id("alpha", "tests::double::doubles_three");
            let relisted = matched_inventory("alpha", &["tests::double::doubles_three"]);

            let error =
                verify(&[&intended, &other], &relisted).expect_err("a missing test must refuse");

            assert!(
                error
                    .to_string()
                    .contains("missing [alpha::tests::double::doubles_two]"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn reports_a_test_the_runner_matched_unexpectedly() {
            let intended = test_id("alpha", "tests::double::doubles_two");
            let relisted = matched_inventory(
                "alpha",
                &["tests::double::doubles_two", "tests::double::extra_case"],
            );

            let error = verify(&[&intended], &relisted).expect_err("an extra match must refuse");

            assert!(
                error
                    .to_string()
                    .contains("unexpected [alpha::tests::double::extra_case]"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_empty_intended_set_before_execution() {
            let relisted = matched_inventory("alpha", &["tests::double::doubles_two"]);

            let error = verify(&[], &relisted).expect_err("zero intended tests must refuse");

            assert!(
                error.to_string().contains("at least one test"),
                "unexpected rendering: {error}"
            );
        }
    }

    mod parity {
        use super::super::render;
        use super::test_id;
        use fixture_harness::nextest::render_binary_exact_filterset;

        #[test]
        fn matches_the_reference_projection() {
            let first = test_id("alpha", "tests::double::doubles_two");
            let second = test_id("alpha", "proptests::double::holds");
            let expected = render_binary_exact_filterset(
                "alpha",
                &[
                    ("alpha", "tests::double::doubles_two"),
                    ("alpha", "proptests::double::holds"),
                ],
            )
            .expect("the reference must render");

            let rendered = render(&[&first, &second]).expect("the selection must render");

            assert_eq!(rendered, expected);
        }
    }
}

#[cfg(test)]
/// Exact-selection properties, grouped by public contract.
#[expect(
    clippy::expect_used,
    reason = "property fixtures materialize values from an independent valid grammar"
)]
mod proptests {
    use super::{Error, list_arguments, render};
    use crate::failure::FailureClass;
    use crate::model::contract::{BinaryKind, RunnerBinaryId, TestBinaryId, TestId, TestName};
    use crate::model::function::{PackageName, TargetName};
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::string::string_regex;

    /// Cargo's accepted package-name grammar, bounded below the model's byte
    /// limit so generation never depends on the parser under test.
    fn package_names() -> impl Strategy<Value = String> {
        string_regex("[A-Za-z][A-Za-z0-9_-]{0,31}")
            .expect("the package-name generator must compile")
    }

    /// The model's accepted test-name projection grammar, generated without
    /// using its parser as an oracle.
    fn test_names() -> impl Strategy<Value = String> {
        let identifier = string_regex("[A-Za-z_][A-Za-z0-9_]{0,15}")
            .expect("the identifier generator must compile");
        vec(identifier, 1..=8).prop_map(|components| components.join("::"))
    }

    /// Every selection refusal with generated diagnostic payloads.
    fn errors() -> impl Strategy<Value = Error> {
        prop_oneof![
            Just(Error::EmptySelection),
            vec("[a-z]{1,12}", 1..=4).prop_map(|packages| Error::MixedPackages { packages }),
            (vec("[a-z:]{1,24}", 0..=4), vec("[a-z:]{1,24}", 0..=4))
                .prop_map(|(missing, extra)| Error::Projection { missing, extra }),
        ]
    }

    /// One exact test identity in the generated package.
    fn test_id(package: &str, name: &str) -> TestId {
        TestId {
            binary: TestBinaryId {
                package: PackageName::parse(package).expect("the package must parse"),
                target: TargetName::parse(package).expect("the target must parse"),
                kind: BinaryKind::Library,
                runner_id: RunnerBinaryId::parse(package).expect("the binary ID must parse"),
            },
            name: TestName::parse(name).expect("the test name must parse"),
        }
    }

    mod error {
        mod class {
            use super::super::*;

            proptest! {
                #[test]
                fn classifies_every_generated_refusal_as_contract(error in errors()) {
                    let observed = error.class();

                    prop_assert_eq!(observed, FailureClass::Contract);
                }
            }
        }

        mod remedy {
            use super::super::*;

            proptest! {
                #[test]
                fn maps_every_generated_refusal_to_its_exact_remedy(error in errors()) {
                    let expected = match &error {
                        Error::EmptySelection => {
                            "add at least one contract test for the target function"
                        }
                        Error::MixedPackages { .. } => {
                            "verify one package's contracts per task"
                        }
                        Error::Projection { .. } => {
                            "re-run after the reported tests are added, renamed, or un-ignored"
                        }
                    };

                    let observed = error.remedy();

                    prop_assert_eq!(observed, expected);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::*;

                    proptest! {
                        #[test]
                        fn renders_every_generated_refusal_exactly(error in errors()) {
                            let expected = match &error {
                                Error::EmptySelection => {
                                    "an exact selection requires at least one test".to_owned()
                                }
                                Error::MixedPackages { packages } => format!(
                                    "one selection cannot span the packages {}",
                                    packages.join(", ")
                                ),
                                Error::Projection { missing, extra } => format!(
                                    "the rendered selection does not round-trip: missing [{}], unexpected [{}]",
                                    missing.join(", "),
                                    extra.join(", ")
                                ),
                            };

                            let observed = error.to_string();

                            prop_assert_eq!(observed, expected);
                        }
                    }
                }
            }
        }
    }

    mod list_arguments {
        use super::*;

        proptest! {
            #[test]
            fn preserves_every_generated_filterset(filterset in ".{0,128}") {
                let arguments = list_arguments(&filterset);

                prop_assert_eq!(arguments.last(), Some(&filterset));
                prop_assert_eq!(
                    arguments.iter().filter(|argument| *argument == "--workspace").count(),
                    1
                );
            }
        }
    }

    mod render {
        use super::*;

        proptest! {
            #[test]
            fn projects_every_valid_package_name(package in package_names()) {
                let test = test_id(&package, "tests::double::works");
                let expected = Ok(format!(
                    "package(={package}) & ((binary_id(={package}) & \
                     test(=tests::double::works)))"
                ));

                let rendered = render(&[&test]);

                prop_assert_eq!(rendered, expected);
            }

            #[test]
            fn projects_every_valid_test_name(name in test_names()) {
                let test = test_id("alpha", &name);
                let expected = Ok(format!(
                    "package(=alpha) & ((binary_id(=alpha) & test(={name})))"
                ));

                let rendered = render(&[&test]);

                prop_assert_eq!(rendered, expected);
            }

            #[test]
            fn refuses_every_generated_mixed_package_selection(
                package in package_names(),
                first_name in test_names(),
                second_name in test_names(),
            ) {
                let other_package = format!("{package}-other");
                let first = test_id(&package, &first_name);
                let second = test_id(&other_package, &second_name);
                let mut packages = vec![package, other_package];
                packages.sort();
                let expected = Err(Error::MixedPackages { packages });

                let rendered = render(&[&first, &second]);

                prop_assert_eq!(rendered, expected);
            }
        }
    }
}
