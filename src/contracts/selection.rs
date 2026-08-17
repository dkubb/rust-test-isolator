//! Exact selection projection and round-trip validation
//! (ARCHITECTURE Sections 8.1 and 10.1).
//!
//! A filterset string is only a serialized projection of the intended
//! `TestId` set, so it is never trusted on its own. The adapter
//! renders `package(=<pkg>) & (test(=<name>) | …)`, lists again with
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
//! The unqualified `test(=…)` predicate matches across packages, which
//! is why the expression always conjoins `package(=…)` and why one
//! selection may never span two packages.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible projection is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the projection lifecycle from selection to round-trip"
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
    /// A name lies outside the proven-safe filterset alphabet.
    UnsafeName {
        /// The refused name.
        name: String,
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
            Self::UnsafeName { .. } => FailureClass::Tooling,
        }
    }

    /// The next useful corrective action (IDEA Section 5.8).
    #[inline]
    #[must_use]
    pub const fn remedy(&self) -> &'static str {
        match *self {
            Self::EmptySelection => "add at least one contract test for the target function",
            Self::MixedPackages { .. } => "verify one package's contracts per task",
            Self::UnsafeName { .. } => "rename the test to the ASCII identifier alphabet",
            Self::Projection { .. } => {
                "re-run after the reported tests are added, renamed, or un-ignored"
            }
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    #[expect(
        clippy::use_debug,
        reason = "a refused name is untrusted repository text; Debug formatting escapes it"
    )]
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
            Self::UnsafeName { name } => write!(
                f,
                "name {name:?} lies outside the proven-safe filterset alphabet"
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
/// package, or names a test outside the proven-safe alphabet.
#[inline]
pub fn render(tests: &[&TestId]) -> Result<String, Error> {
    render_with(tests, &mut safe)
}

/// Renders with an injectable alphabet check for invariant-boundary
/// tests.
fn render_with(
    tests: &[&TestId],
    accept: &mut dyn FnMut(&str) -> Result<(), Error>,
) -> Result<String, Error> {
    let package = single_package(tests)?;
    accept(package.text())?;
    let mut clauses: Vec<String> = Vec::with_capacity(tests.len());
    for test in tests {
        let name = test.name.to_string();
        accept(&name)?;
        clauses.push(format!("test(={name})"));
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
pub fn list_arguments(filterset: &str) -> [String; 7] {
    [
        "nextest".to_owned(),
        "list".to_owned(),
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

/// Accepts exactly the proven-safe package-and-test filterset alphabet:
/// ASCII alphanumerics, dashes, underscores, and colons.
fn safe(name: &str) -> Result<(), Error> {
    let accepted = !name.is_empty()
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | ':')
        });
    if accepted {
        return Ok(());
    }
    Err(Error::UnsafeName {
        name: name.to_owned(),
    })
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
    mod boundary_contract {
        use super::super::safe;
        use crate::contracts::selection::Error;
        use crate::failure::FailureClass;

        #[test]
        fn errors_retain_their_classes_renderings_and_remedies() {
            let errors = [
                Error::EmptySelection,
                Error::MixedPackages {
                    packages: vec!["alpha".to_owned(), "beta".to_owned()],
                },
                Error::UnsafeName {
                    name: "unsafe-name".to_owned(),
                },
                Error::Projection {
                    missing: vec!["alpha::missing".to_owned()],
                    extra: vec!["alpha::extra".to_owned()],
                },
            ];
            let classes = [
                FailureClass::Contract,
                FailureClass::Contract,
                FailureClass::Tooling,
                FailureClass::Contract,
            ];
            let remedies = [
                "add at least one contract test for the target function",
                "verify one package's contracts per task",
                "rename the test to the ASCII identifier alphabet",
                "re-run after the reported tests are added, renamed, or un-ignored",
            ];
            for ((error, class), remedy) in errors.into_iter().zip(classes).zip(remedies) {
                assert_eq!(error.class(), class);
                assert_eq!(error.remedy(), remedy);
                assert!(!error.to_string().is_empty());
            }
        }

        #[test]
        fn accepts_the_safe_package_and_test_alphabets() {
            assert_eq!(
                safe("alpha-beta"),
                Ok(()),
                "a package-name dash must be safe"
            );
            assert_eq!(safe("alpha::tests_2"), Ok(()));
            for unsafe_name in ["", "alpha test"] {
                assert!(matches!(safe(unsafe_name), Err(Error::UnsafeName { .. })));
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
        TestId {
            binary: TestBinaryId {
                package: PackageName::parse(package).expect("the package must parse"),
                target: TargetName::parse(package).expect("the target must parse"),
                kind: BinaryKind::Library,
                runner_id: RunnerBinaryId::parse(package).expect("the binary ID must parse"),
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
                prefix_of::<Unit>(&key),
                vec![test_id("alpha", "tests::double::works")],
            )
            .expect("the unit set must build");
            let property = ContractSet::new(
                key.clone(),
                prefix_of::<Property>(&key),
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
        use super::super::{Error, render, render_with};
        use super::test_id;

        #[test]
        fn conjoins_the_package_with_the_exact_name_alternation() {
            let first = test_id("alpha", "tests::double::doubles_two");
            let second = test_id("alpha", "proptests::double::holds");

            let rendered = render(&[&first, &second]).expect("the selection must render");

            assert_eq!(
                rendered,
                "package(=alpha) & (test(=tests::double::doubles_two) | \
                 test(=proptests::double::holds))"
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
                "package(=alpha-beta) & (test(=tests::double::works))"
            );
        }

        #[test]
        fn retains_a_test_name_alphabet_failure() {
            let test = test_id("alpha", "tests::double::works");
            let mut calls: u8 = 0;
            let mut refuse_test = |name: &str| {
                calls = calls.wrapping_add(1);
                if calls == 1 {
                    return Ok(());
                }
                Err(Error::UnsafeName {
                    name: name.to_owned(),
                })
            };

            let error = render_with(&[&test], &mut refuse_test)
                .expect_err("a test-name alphabet failure must propagate");

            assert!(matches!(error, Error::UnsafeName { .. }));
        }

        #[test]
        fn retains_a_package_name_alphabet_failure() {
            let test = test_id("alpha", "tests::double::works");
            let mut refuse_package = |name: &str| {
                Err(Error::UnsafeName {
                    name: name.to_owned(),
                })
            };

            let error = render_with(&[&test], &mut refuse_package)
                .expect_err("a package-name alphabet failure must propagate");

            assert_eq!(
                error,
                Error::UnsafeName {
                    name: "alpha".to_owned()
                }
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
        use fixture_harness::nextest::render_exact_filterset;

        #[test]
        fn matches_the_reference_projection() {
            let first = test_id("alpha", "tests::double::doubles_two");
            let second = test_id("alpha", "proptests::double::holds");
            let expected = render_exact_filterset(
                "alpha",
                &["tests::double::doubles_two", "proptests::double::holds"],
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
#[expect(
    clippy::single_call_fn,
    reason = "named property fixtures keep generation separate from the act under test"
)]
mod proptests {
    use super::render;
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

    mod render {
        use super::*;

        proptest! {
            #[test]
            fn projects_every_valid_package_name(package in package_names()) {
                let test = test_id(&package, "tests::double::works");
                let expected = Ok(format!(
                    "package(={package}) & (test(=tests::double::works))"
                ));

                let rendered = render(&[&test]);

                prop_assert_eq!(rendered, expected);
            }

            #[test]
            fn projects_every_valid_test_name(name in test_names()) {
                let test = test_id("alpha", &name);
                let expected = Ok(format!("package(=alpha) & (test(={name}))"));

                let rendered = render(&[&test]);

                prop_assert_eq!(rendered, expected);
            }
        }
    }
}
