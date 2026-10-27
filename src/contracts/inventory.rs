//! The pinned nextest inventory (ARCHITECTURE Section 8.1).
//!
//! The list document carries no schema version of its own, so schema
//! acceptance rides entirely on the tool-version pin: this parser
//! refuses any runner version other than the one the Stage 0.5 spike
//! proved, before it reads a single field.
//!
//! The retained fields are exactly the ones the contract depends on —
//! package name, binary ID, binary name, target kind, suite status,
//! test name, ignored state, and filter-match status. Every other
//! field of the proven document is deliberately ignored and named
//! here so the choice is explicit rather than accidental: the build
//! metadata, package ID, binary path, build platform, and working
//! directory describe how the suite was built, not which tests exist.
//!
//! Two ratified rules are load-bearing. `test-count` counts *listed*
//! tests rather than matched ones, so the matched set is read from
//! each case's `filter-match` status and zero matches is decided from
//! that set before execution. A mismatch reason outside the proven set
//! fails closed, because an unproven exclusion cause must never be
//! read as an ordinary non-match.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible parsing is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the parsing pipeline from raw document to inventory"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each parsing step is one named single-call helper so the schema rules stay reviewable"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 4.3 names the inventory types; the adapter keeps the documented spelling"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::failure::FailureClass;
use crate::model::contract::{self, BinaryKind, RunnerBinaryId, TestBinaryId, TestId, TestName};
use crate::model::function::{PackageName, TargetName};
use crate::model::repository::Version;
use core::error;
use core::fmt;
use serde::Deserialize;
use std::collections::BTreeMap;

/// The only runner version whose list schema this build accepts,
/// proven by the Stage 0.5 spike.
pub const SUPPORTED_RUNNER: &str = "0.9.122";

/// The suite status of a suite whose cases the document lists.
pub const LISTED_STATUS: &str = "listed";

/// The suite status of a suite the current filterset excluded whole;
/// the proven captures show it with no test cases at all, so it
/// contributes nothing to the inventory rather than hiding tests.
pub const SKIPPED_STATUS: &str = "skipped";

/// One failure while reading the runner's inventory.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the inventory refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The runner is not the pinned version, so its schema is not the
    /// proven schema.
    UnsupportedRunner {
        /// The pinned version.
        expected: &'static str,
        /// The reported version.
        found: String,
    },
    /// The document did not match the proven schema.
    Schema {
        /// The rendered deserialization failure.
        detail: String,
    },
    /// A suite reported a status the proven capture never showed.
    SuiteStatus {
        /// The suite's binary ID.
        suite: String,
        /// The reported status.
        status: String,
    },
    /// A suite reported a target kind outside the supported set.
    BinaryKind {
        /// The suite's binary ID.
        suite: String,
        /// The reported kind.
        kind: String,
    },
    /// A reported name lies outside the validated model grammar.
    Identity {
        /// The suite's binary ID.
        suite: String,
        /// The component that could not be parsed.
        component: String,
        /// The underlying model failure.
        source: contract::Error,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    ///
    /// Every refusal here is an external-tool failure: an unsupported
    /// version, an unproven schema, or output the adapter cannot read.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        FailureClass::Tooling
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedRunner { expected, found } => write!(
                f,
                "cargo-nextest {found} is unsupported; the proven schema is pinned to {expected}"
            ),
            Self::Schema { detail } => write!(
                f,
                "the nextest list document did not match the proven schema: {detail}"
            ),
            Self::SuiteStatus { suite, status } => {
                write!(f, "suite {suite} reports the unproven status {status}")
            }
            Self::BinaryKind { suite, kind } => {
                write!(f, "suite {suite} reports the unsupported kind {kind}")
            }
            Self::Identity {
                suite,
                component,
                source,
            } => write!(f, "suite {suite} names an unusable {component}: {source}"),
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
            Self::Identity { source, .. } => Some(source),
            Self::UnsupportedRunner { .. }
            | Self::Schema { .. }
            | Self::SuiteStatus { .. }
            | Self::BinaryKind { .. } => None,
        }
    }
}

/// Why one listed test is not selected (ARCHITECTURE Section 8.1).
#[expect(
    clippy::exhaustive_enums,
    reason = "the proven mismatch reasons are closed by the version pin: adding a reason must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MismatchReason {
    /// The test is `#[ignore]` and `--run-ignored` was absent.
    Ignored,
    /// The filterset expression did not select the test.
    Expression,
    /// The repository's configured default filter excluded the test,
    /// which is what `--ignore-default-filter` exists to prevent.
    DefaultFilter,
}

impl MismatchReason {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ignored => "ignored",
            Self::Expression => "expression",
            Self::DefaultFilter => "default-filter",
        }
    }
}

impl fmt::Display for MismatchReason {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One listed test's filter decision.
#[expect(
    clippy::exhaustive_enums,
    reason = "a listed test either matches or reports a proven reason: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FilterOutcome {
    /// The runner selects the test.
    Matches,
    /// The runner does not select the test.
    Mismatch {
        /// The proven reason.
        reason: MismatchReason,
    },
}

/// One listed test with the evidence selection depends on.
#[expect(
    clippy::exhaustive_structs,
    reason = "an entry is exactly its identity, ignored state, and filter outcome: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InventoryEntry {
    /// The test's exact identity.
    pub id: TestId,
    /// Whether the test carries `#[ignore]`.
    pub ignored: bool,
    /// Whether the current filter and configuration select it.
    pub filter: FilterOutcome,
}

/// One parsed runner inventory (ARCHITECTURE Section 4.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestInventory {
    /// The runner version that produced the document.
    runner: Version,
    /// Every listed test in canonical identity order.
    entries: Vec<InventoryEntry>,
    /// The runner's own count of listed tests, retained so a parser
    /// that silently dropped a case can be detected.
    listed: u64,
}

impl TestInventory {
    /// Combines separately built owner inventories without changing test identity.
    pub(crate) fn append(&mut self, mut other: Self) -> Result<(), Error> {
        let listed = self
            .listed
            .checked_add(other.listed)
            .ok_or_else(|| Error::Schema {
                detail: "combined inventory test count exceeds u64".to_owned(),
            })?;
        if other.entries.iter().any(|candidate| {
            self.entries
                .binary_search_by(|entry| entry.id.cmp(&candidate.id))
                .is_ok()
        }) {
            return Err(Error::Schema {
                detail: "owner inventories contain a duplicate test identity".to_owned(),
            });
        }
        self.entries.append(&mut other.entries);
        self.entries.sort();
        self.listed = listed;
        Ok(())
    }

    /// The runner version that produced the document.
    #[inline]
    #[must_use]
    pub const fn runner(&self) -> &Version {
        &self.runner
    }

    /// Every listed test in canonical identity order.
    #[inline]
    #[must_use]
    pub fn entries(&self) -> &[InventoryEntry] {
        &self.entries
    }

    /// The runner's own count of listed tests, which is not the
    /// matched count.
    #[inline]
    #[must_use]
    pub const fn listed(&self) -> u64 {
        self.listed
    }

    /// The exactly matched tests: every entry whose filter outcome is
    /// a match. Zero matches is decided from this set before any test
    /// runs.
    #[inline]
    #[must_use]
    pub fn matched(&self) -> Vec<&TestId> {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.filter, FilterOutcome::Matches))
            .map(|entry| &entry.id)
            .collect()
    }

    /// The entry naming one test, when the inventory lists it.
    #[inline]
    #[must_use]
    pub fn entry(&self, id: &TestId) -> Option<&InventoryEntry> {
        self.entries.iter().find(|entry| entry.id == *id)
    }
}

/// One raw list document, retaining only the contract-bearing fields.
///
/// The ignored remainder is named in the module documentation:
/// `rust-build-meta`, and each suite's `package-id`, `binary-path`,
/// `build-platform`, `cwd`, and per-case `kind`, describe how the
/// suite was built rather than which tests exist.
#[derive(Debug, Deserialize)]
struct RawList {
    /// The runner's count of listed test cases, never the matched set.
    #[serde(rename = "test-count")]
    test_count: u64,
    /// The listed suites, keyed by the runner's binary ID.
    #[serde(rename = "rust-suites")]
    rust_suites: BTreeMap<String, RawSuite>,
}

/// One raw listed suite.
#[derive(Debug, Deserialize)]
struct RawSuite {
    /// The owning package's name.
    #[serde(rename = "package-name")]
    package_name: String,
    /// The runner's stable binary ID.
    #[serde(rename = "binary-id")]
    binary_id: String,
    /// The compiled test binary's name, which is the Cargo target.
    #[serde(rename = "binary-name")]
    binary_name: String,
    /// The target kind, such as `lib`.
    kind: String,
    /// The listing status.
    status: String,
    /// The suite's cases, keyed by fully qualified test name.
    testcases: BTreeMap<String, RawCase>,
}

/// One raw listed case.
#[derive(Debug, Deserialize)]
struct RawCase {
    /// Whether the case carries `#[ignore]`.
    ignored: bool,
    /// The case's filter decision.
    #[serde(rename = "filter-match")]
    filter_match: RawFilterMatch,
}

/// One raw filter decision.
#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
enum RawFilterMatch {
    /// The runner selects the case.
    Matches,
    /// The runner does not select the case.
    Mismatch {
        /// The proven reason; an unproven reason fails deserialization.
        reason: MismatchReason,
    },
}

/// Parses one `cargo nextest list --message-format json` document
/// produced by the pinned runner.
///
/// # Errors
///
/// Returns an error when the runner is not the pinned version, the
/// document does not match the proven schema, a suite reports an
/// unproven status or unsupported kind, or a reported name lies
/// outside the validated model grammar.
#[inline]
pub fn parse(json: &str, runner: &Version) -> Result<TestInventory, Error> {
    require_supported(runner)?;
    let raw: RawList = serde_json::from_str(json).map_err(|source| Error::Schema {
        detail: source.to_string(),
    })?;
    let mut entries: Vec<InventoryEntry> = Vec::new();
    for (suite_id, suite) in &raw.rust_suites {
        if suite.status == SKIPPED_STATUS {
            if suite.testcases.is_empty() {
                continue;
            }
            return Err(Error::SuiteStatus {
                suite: suite_id.clone(),
                status: format!("{SKIPPED_STATUS} with {} cases", suite.testcases.len()),
            });
        }
        if suite.status != LISTED_STATUS {
            return Err(Error::SuiteStatus {
                suite: suite_id.clone(),
                status: suite.status.clone(),
            });
        }
        let binary = binary_id(suite_id, suite)?;
        for (name, case) in &suite.testcases {
            entries.push(InventoryEntry {
                id: TestId {
                    binary: binary.clone(),
                    name: test_name(suite_id, name)?,
                },
                ignored: case.ignored,
                filter: outcome(&case.filter_match),
            });
        }
    }
    entries.sort();
    Ok(TestInventory {
        runner: runner.clone(),
        entries,
        listed: raw.test_count,
    })
}

/// Refuses any runner other than the pinned one.
///
/// # Errors
///
/// Returns an error when the reported version is not the pin.
#[inline]
pub fn require_supported(runner: &Version) -> Result<(), Error> {
    if runner.to_string() == SUPPORTED_RUNNER {
        return Ok(());
    }
    Err(Error::UnsupportedRunner {
        expected: SUPPORTED_RUNNER,
        found: runner.to_string(),
    })
}

/// The validated identity of one suite's test binary.
fn binary_id(suite_id: &str, suite: &RawSuite) -> Result<TestBinaryId, Error> {
    binary_id_with(suite_id, suite, &mut RunnerBinaryId::parse)
}

/// Parses one suite identity with an injectable runner-ID parser for
/// invariant-boundary tests.
fn binary_id_with(
    suite_id: &str,
    suite: &RawSuite,
    parse_runner: &mut dyn FnMut(&str) -> Result<RunnerBinaryId, contract::Error>,
) -> Result<TestBinaryId, Error> {
    let named = |component: &str, source: contract::Error| Error::Identity {
        suite: suite_id.to_owned(),
        component: component.to_owned(),
        source,
    };
    let package = PackageName::parse(&suite.package_name)
        .map_err(|source| named("package name", contract::Error::from(source)))?;
    let target = TargetName::parse(&suite.binary_name)
        .map_err(|source| named("target name", contract::Error::from(source)))?;
    let kind = binary_kind(suite_id, &suite.kind)?;
    let expected = expected_binary_id(&package, &target, kind);
    if suite_id != expected {
        return Err(named(
            "suite key",
            contract::Error::Malformed {
                domain: "runner binary ID",
                detail: format!("expected {expected:?}, found {suite_id:?}"),
            },
        ));
    }
    if suite.binary_id != expected {
        return Err(named(
            "binary ID",
            contract::Error::Malformed {
                domain: "runner binary ID",
                detail: format!("expected {expected:?}, found {:?}", suite.binary_id),
            },
        ));
    }
    let runner_id = parse_runner(&suite.binary_id).map_err(|source| named("binary ID", source))?;
    Ok(TestBinaryId {
        package,
        target,
        kind,
        runner_id,
    })
}

/// The stable nextest binary ID for one structured suite identity.
fn expected_binary_id(package: &PackageName, target: &TargetName, kind: BinaryKind) -> String {
    match kind {
        BinaryKind::Library => package.to_string(),
        BinaryKind::Binary => format!("{package}::bin/{target}"),
        BinaryKind::Test => format!("{package}::{target}"),
    }
}

/// The supported binary kind one reported kind names.
fn binary_kind(suite_id: &str, kind: &str) -> Result<BinaryKind, Error> {
    match kind {
        "lib" => Ok(BinaryKind::Library),
        "bin" => Ok(BinaryKind::Binary),
        "test" => Ok(BinaryKind::Test),
        other => Err(Error::BinaryKind {
            suite: suite_id.to_owned(),
            kind: other.to_owned(),
        }),
    }
}

/// The validated name of one listed test.
fn test_name(suite_id: &str, name: &str) -> Result<TestName, Error> {
    TestName::parse(name).map_err(|source| Error::Identity {
        suite: suite_id.to_owned(),
        component: format!("test name {name}"),
        source,
    })
}

/// The filter outcome one raw decision records.
const fn outcome(raw: &RawFilterMatch) -> FilterOutcome {
    match *raw {
        RawFilterMatch::Matches => FilterOutcome::Matches,
        RawFilterMatch::Mismatch { reason } => FilterOutcome::Mismatch { reason },
    }
}

#[cfg(test)]
/// Inventory tests: the ratified list-schema rules, the version gate,
/// and parity with the ratified Stage 0.5 reference parser, grouped by
/// contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    /// The checked-in unfiltered inventory of the fixture workspace.
    const LIST_ALL: &str = include_str!("../../fixture-harness/fixtures/nextest/list-all.json");

    /// The checked-in inventory captured with a repository default
    /// filter masking an exactly selected test.
    const LIST_DEFAULT_FILTER: &str =
        include_str!("../../fixture-harness/fixtures/nextest/list-default-filter-mismatch.json");

    mod test_inventory {
        mod append {
            use crate::contracts::inventory::{Error, SUPPORTED_RUNNER, TestInventory, parse};
            use crate::model::repository::Version;
            fn inventory(package: &str, listed: u64) -> TestInventory {
                inventory_with_state(package, listed, false)
            }

            /// The same parsed identity may carry independently different valid metadata.
            fn inventory_with_state(package: &str, listed: u64, ignored: bool) -> TestInventory {
                let filter = if ignored {
                    r#"{"status":"mismatch","reason":"ignored"}"#
                } else {
                    r#"{"status":"matches"}"#
                };
                let document = format!(
                    r#"{{"test-count":{listed},"rust-suites":{{"{package}":{{"package-name":"{package}","binary-id":"{package}","binary-name":"{package}","kind":"lib","status":"listed","testcases":{{"tests::probe::works":{{"ignored":{ignored},"filter-match":{filter}}}}}}}}}}}"#
                );
                parse(
                    &document,
                    &Version::parse(SUPPORTED_RUNNER).expect("runner pin"),
                )
                .expect("valid owner inventory")
            }

            #[test]
            fn combines_three_disjoint_packages_in_canonical_order() {
                let alpha = inventory("alpha", 1);
                let beta = inventory_with_state("beta", 1, true);
                let gamma = inventory_with_state("gamma", 1, true);
                let pair_entries = alpha
                    .entries()
                    .iter()
                    .chain(beta.entries())
                    .cloned()
                    .collect::<Vec<_>>();
                let final_entries = pair_entries
                    .iter()
                    .chain(gamma.entries())
                    .cloned()
                    .collect::<Vec<_>>();
                let mut combined = beta;

                combined.append(alpha).expect("second owner");
                let pair = combined.clone();
                combined.append(gamma).expect("third owner");

                assert_eq!(pair.entries(), pair_entries.as_slice());
                assert_eq!(pair.listed(), 2);
                assert_eq!(pair.runner().to_string(), SUPPORTED_RUNNER);
                assert_eq!(combined.entries(), final_entries.as_slice());
                assert_eq!(combined.listed(), 3);
                assert_eq!(combined.runner().to_string(), SUPPORTED_RUNNER);
            }

            #[test]
            fn refuses_existing_identity_with_different_metadata_without_changing_the_accumulator()
            {
                let mut combined = inventory("alpha", 1);
                combined.append(inventory("beta", 1)).expect("second owner");
                let before = combined.clone();

                let error = combined
                    .append(inventory_with_state("alpha", 1, true))
                    .expect_err("same identity despite metadata difference");

                assert!(matches!(error, Error::Schema { .. }));
                assert!(error.to_string().contains("duplicate test identity"));
                assert_eq!(combined, before);
            }

            #[test]
            fn refuses_count_overflow_without_changing_the_first_inventory() {
                let mut combined = inventory("alpha", u64::MAX);
                let before = combined.clone();

                let error = combined
                    .append(inventory("beta", 1))
                    .expect_err("count overflow");

                assert!(matches!(error, Error::Schema { .. }));
                assert!(error.to_string().contains("test count exceeds u64"));
                assert_eq!(combined, before);
            }
        }
    }

    mod boundary_contract {
        use super::super::{RawSuite, binary_id_with};
        use crate::contracts::inventory::{Error, MismatchReason};
        use crate::failure::FailureClass;
        use crate::model::contract::{self, TestName};
        use core::error::Error as _;
        use std::collections::BTreeMap;

        #[test]
        fn error_variants_retain_their_class_sources_and_renderings() {
            let identity = TestName::parse("bad name").expect_err("spaces must refuse");
            let errors = [
                Error::UnsupportedRunner {
                    expected: "1.0.0",
                    found: "2.0.0".to_owned(),
                },
                Error::Schema {
                    detail: "broken".to_owned(),
                },
                Error::SuiteStatus {
                    suite: "alpha".to_owned(),
                    status: "broken".to_owned(),
                },
                Error::BinaryKind {
                    suite: "alpha".to_owned(),
                    kind: "bench".to_owned(),
                },
                Error::Identity {
                    suite: "alpha".to_owned(),
                    component: "test name".to_owned(),
                    source: identity,
                },
            ];
            for (position, error) in errors.into_iter().enumerate() {
                assert_eq!(error.class(), FailureClass::Tooling);
                assert_eq!(error.source().is_some(), position == 4);
                assert!(!error.to_string().is_empty());
            }
        }

        #[test]
        fn mismatch_reasons_have_stable_names_and_renderings() {
            let cases = [
                (MismatchReason::Ignored, "ignored"),
                (MismatchReason::Expression, "expression"),
                (MismatchReason::DefaultFilter, "default-filter"),
            ];
            for (reason, expected) in cases {
                assert_eq!(reason.name(), expected);
                assert_eq!(reason.to_string(), expected);
            }
        }

        #[test]
        fn retains_a_runner_binary_id_parser_failure() {
            let suite = RawSuite {
                package_name: "alpha".to_owned(),
                binary_id: "alpha".to_owned(),
                binary_name: "alpha".to_owned(),
                kind: "lib".to_owned(),
                status: "listed".to_owned(),
                testcases: BTreeMap::new(),
            };
            let mut refuse = |_text: &str| {
                Err(contract::Error::Malformed {
                    domain: "runner binary ID",
                    detail: "injected".to_owned(),
                })
            };

            let error = binary_id_with("alpha", &suite, &mut refuse)
                .expect_err("a runner ID parser failure must propagate");

            assert!(matches!(error, Error::Identity { .. }));
        }
    }

    mod parse {
        use super::{LIST_ALL, LIST_DEFAULT_FILTER};
        use crate::contracts::inventory::{FilterOutcome, MismatchReason, SUPPORTED_RUNNER, parse};
        use crate::model::repository::Version;

        /// The pinned runner version.
        fn runner() -> Version {
            Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse")
        }

        #[test]
        fn retains_every_listed_test_in_canonical_order() {
            let inventory = parse(LIST_ALL, &runner()).expect("the document must parse");

            let names: Vec<String> = inventory
                .entries()
                .iter()
                .map(|entry| entry.id.to_string())
                .collect();

            assert_eq!(
                names,
                vec![
                    "alpha::proptests::double_until::result_reaches_limit_for_small_inputs"
                        .to_owned(),
                    "alpha::tests::describe::one_is_small".to_owned(),
                    "alpha::tests::double_until::doubles_three_past_one_hundred".to_owned(),
                    "alpha::tests::double_until::ignored_probe".to_owned(),
                    "alpha::tests::issue_token::preserves_value".to_owned(),
                    "beta::proptests::describe::classification_is_total".to_owned(),
                    "beta::tests::describe::one_is_small".to_owned(),
                ]
            );
            assert_eq!(inventory.runner(), &runner());
            let last = inventory
                .entries()
                .last()
                .expect("the capture must list tests");
            assert_eq!(inventory.entry(&last.id), Some(last));
        }

        #[test]
        fn counts_listed_tests_rather_than_matched_tests() {
            let inventory = parse(LIST_DEFAULT_FILTER, &runner()).expect("the document must parse");

            let listed = inventory.listed();
            let matched = inventory.matched().len();

            assert!(
                u64::try_from(matched).is_ok_and(|count| count < listed),
                "the default-filter capture lists more than it matches: {listed} listed, \
                 {matched} matched"
            );
        }

        #[test]
        fn reads_the_matched_set_from_the_filter_status() {
            let inventory = parse(LIST_ALL, &runner()).expect("the document must parse");

            let matched: Vec<String> = inventory
                .matched()
                .into_iter()
                .map(TestId::to_string)
                .collect();

            assert!(
                !matched.iter().any(|name| name.ends_with("ignored_probe")),
                "an ignored test never matches: {matched:?}"
            );
        }

        #[test]
        fn keeps_an_ignored_test_with_its_reason() {
            let inventory = parse(LIST_ALL, &runner()).expect("the document must parse");

            let ignored = inventory
                .entries()
                .iter()
                .find(|entry| entry.ignored)
                .expect("the capture lists one ignored test");

            assert_eq!(
                ignored.filter,
                FilterOutcome::Mismatch {
                    reason: MismatchReason::Ignored
                }
            );
        }

        #[test]
        fn keeps_a_default_filter_mismatch_with_its_reason() {
            let inventory = parse(LIST_DEFAULT_FILTER, &runner()).expect("the document must parse");

            let masked = inventory
                .entries()
                .iter()
                .find(|entry| {
                    entry.filter
                        == FilterOutcome::Mismatch {
                            reason: MismatchReason::DefaultFilter,
                        }
                })
                .map(|entry| entry.id.to_string());

            assert!(
                masked.is_some(),
                "the capture must carry a default-filter mismatch"
            );
        }

        #[test]
        fn distinguishes_one_name_in_two_packages() {
            let inventory = parse(LIST_ALL, &runner()).expect("the document must parse");

            let shared: Vec<String> = inventory
                .entries()
                .iter()
                .filter(|entry| entry.id.name.to_string() == "tests::describe::one_is_small")
                .map(|entry| entry.id.binary.package.to_string())
                .collect();

            assert_eq!(shared, vec!["alpha".to_owned(), "beta".to_owned()]);
        }

        #[test]
        fn accepts_nextests_stable_binary_target_id() {
            let document = r#"{"test-count":1,"rust-suites":{
                "llm-inference::bin/llm-inference":{
                "package-name":"llm-inference",
                "binary-id":"llm-inference::bin/llm-inference",
                "binary-name":"llm-inference","kind":"bin","status":"listed",
                "testcases":{"tests::smoke":{"ignored":false,
                "filter-match":{"status":"matches"}}}}}}"#;

            let inventory =
                parse(document, &runner()).expect("nextest's stable binary-target ID must parse");

            let binary = inventory
                .entries()
                .first()
                .map(|entry| &entry.id.binary)
                .expect("the listed test must retain its binary identity");
            assert_eq!(binary.runner_id.text(), "llm-inference::bin/llm-inference");
        }

        #[test]
        fn accepts_nextests_stable_integration_test_target_id() {
            let document = r#"{"test-count":1,"rust-suites":{"alpha::integration":{
                "package-name":"alpha","binary-id":"alpha::integration",
                "binary-name":"integration","kind":"test","status":"listed",
                "testcases":{"tests::smoke":{"ignored":false,
                "filter-match":{"status":"matches"}}}}}}"#;

            let inventory = parse(document, &runner())
                .expect("nextest's stable integration-test ID must parse");

            assert_eq!(inventory.listed(), 1);
        }

        #[test]
        fn refuses_a_binary_id_inconsistent_with_its_structured_target() {
            let document = r#"{"test-count":0,"rust-suites":{
                "llm-inference::bin/llm-inference":{
                "package-name":"llm-inference","binary-id":"llm-inference",
                "binary-name":"llm-inference","kind":"bin","status":"listed",
                "testcases":{}}}}"#;

            let error = parse(document, &runner())
                .expect_err("the inconsistent binary ID must fail closed");

            assert!(
                error.to_string().contains(
                    "expected \"llm-inference::bin/llm-inference\", found \"llm-inference\""
                ),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_invalid_package_name() {
            let document = r#"{"test-count":0,"rust-suites":{"alpha":{
                "package-name":"","binary-id":"alpha","binary-name":"alpha",
                "kind":"lib","status":"listed","testcases":{}}}}"#;

            let error =
                parse(document, &runner()).expect_err("an invalid package name must fail closed");

            assert!(error.to_string().contains("unusable package name"));
        }

        #[test]
        fn refuses_an_invalid_target_name() {
            let document = r#"{"test-count":0,"rust-suites":{"alpha":{
                "package-name":"alpha","binary-id":"alpha","binary-name":"",
                "kind":"lib","status":"listed","testcases":{}}}}"#;

            let error =
                parse(document, &runner()).expect_err("an invalid target name must fail closed");

            assert!(error.to_string().contains("unusable target name"));
        }

        #[test]
        fn refuses_a_suite_key_inconsistent_with_its_structured_target() {
            let document = r#"{"test-count":0,"rust-suites":{"alias":{
                "package-name":"llm-inference",
                "binary-id":"llm-inference::bin/llm-inference",
                "binary-name":"llm-inference","kind":"bin","status":"listed",
                "testcases":{}}}}"#;

            let error = parse(document, &runner())
                .expect_err("the inconsistent suite key must fail closed");

            assert!(
                error
                    .to_string()
                    .contains("expected \"llm-inference::bin/llm-inference\", found \"alias\""),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_unsupported_runner_before_reading_the_document() {
            let unsupported = Version::parse("0.9.121").expect("the version must parse");

            let error = parse("not json at all", &unsupported)
                .expect_err("an unsupported runner must refuse");

            assert!(
                error.to_string().contains("is unsupported"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_document_outside_the_proven_schema() {
            let error = parse("{}", &runner()).expect_err("a foreign document must refuse");

            assert!(
                error.to_string().contains("proven schema"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_unproven_mismatch_reason() {
            let document = r#"{"test-count":1,"rust-suites":{"alpha":{"package-name":"alpha",
                "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed",
                "testcases":{"tests::a::b":{"ignored":false,
                "filter-match":{"status":"mismatch","reason":"invented"}}}}}}"#;

            let error =
                parse(document, &runner()).expect_err("an unproven reason must fail closed");

            assert!(
                error.to_string().contains("proven schema"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn drops_a_whole_suite_the_filterset_excluded() {
            let inventory = parse(LIST_DEFAULT_FILTER, &runner()).expect("the document must parse");

            let packages: Vec<String> = inventory
                .entries()
                .iter()
                .map(|entry| entry.id.binary.package.to_string())
                .collect();

            assert!(
                !packages.iter().any(|package| package == "beta"),
                "a skipped suite lists no cases: {packages:?}"
            );
        }

        #[test]
        fn refuses_a_skipped_suite_that_still_lists_cases() {
            let document = r#"{"test-count":1,"rust-suites":{"alpha":{"package-name":"alpha",
                "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"skipped",
                "testcases":{"tests::a::b":{"ignored":false,
                "filter-match":{"status":"matches"}}}}}}"#;

            let error = parse(document, &runner())
                .expect_err("a skipped suite with cases must fail closed");

            assert!(
                error.to_string().contains("skipped with 1 cases"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_unproven_suite_status() {
            let document = r#"{"test-count":0,"rust-suites":{"alpha":{"package-name":"alpha",
                "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"invented",
                "testcases":{}}}}"#;

            let error =
                parse(document, &runner()).expect_err("an unproven status must fail closed");

            assert!(
                error.to_string().contains("unproven status"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_unsupported_target_kind() {
            let document = r#"{"test-count":0,"rust-suites":{"alpha":{"package-name":"alpha",
                "binary-id":"alpha","binary-name":"alpha","kind":"bench","status":"listed",
                "testcases":{}}}}"#;

            let error =
                parse(document, &runner()).expect_err("an unsupported kind must fail closed");

            assert!(
                error.to_string().contains("unsupported kind"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_test_name_outside_the_validated_grammar() {
            let document = r#"{"test-count":1,"rust-suites":{"alpha":{"package-name":"alpha",
                "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed",
                "testcases":{"tests::a::case with spaces":{"ignored":false,
                "filter-match":{"status":"matches"}}}}}}"#;

            let error = parse(document, &runner()).expect_err("an unusable name must fail closed");

            assert!(
                error.to_string().contains("unusable test name"),
                "unexpected rendering: {error}"
            );
        }

        use crate::model::contract::TestId;
    }

    mod parity {
        use super::LIST_ALL;
        use crate::contracts::inventory::{SUPPORTED_RUNNER, parse};
        use crate::model::contract::TestId;
        use crate::model::repository::Version;
        use fixture_harness::nextest::parse_list;

        #[test]
        fn matches_the_reference_parsers_matched_set() {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            let reference = parse_list(LIST_ALL).expect("the reference must parse");

            let inventory = parse(LIST_ALL, &runner).expect("the document must parse");

            assert_eq!(
                inventory
                    .matched()
                    .into_iter()
                    .map(TestId::to_string)
                    .collect::<Vec<String>>(),
                reference
                    .matched()
                    .into_iter()
                    .map(|id| format!("{}::{}", id.suite_id, id.name))
                    .collect::<Vec<String>>()
            );
        }

        #[test]
        fn matches_the_reference_parsers_listed_count() {
            let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned version must parse");
            let reference = parse_list(LIST_ALL).expect("the reference must parse");

            let inventory = parse(LIST_ALL, &runner).expect("the document must parse");

            assert_eq!(inventory.listed(), reference.test_count);
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "generated valid fixtures and explicit refusal checks report failures through the harness"
)]
mod proptests {
    mod test_inventory {
        mod append {
            use crate::contracts::inventory::{SUPPORTED_RUNNER, TestInventory, parse};
            use crate::model::repository::Version;
            use proptest::prelude::*;
            fn inventory(package: &str, listed: u64) -> TestInventory {
                inventory_with_state(package, listed, false)
            }

            /// The same parsed identity may carry independently different valid metadata.
            fn inventory_with_state(package: &str, listed: u64, ignored: bool) -> TestInventory {
                let filter = if ignored {
                    r#"{"status":"mismatch","reason":"ignored"}"#
                } else {
                    r#"{"status":"matches"}"#
                };
                let document = format!(
                    r#"{{"test-count":{listed},"rust-suites":{{"{package}":{{"package-name":"{package}","binary-id":"{package}","binary-name":"{package}","kind":"lib","status":"listed","testcases":{{"tests::probe::works":{{"ignored":{ignored},"filter-match":{filter}}}}}}}}}}}"#
                );
                parse(
                    &document,
                    &Version::parse(SUPPORTED_RUNNER).expect("runner pin"),
                )
                .expect("valid owner inventory")
            }

            proptest! {
                #[test]
                fn keeps_three_disjoint_owners_in_canonical_order(
                    first in "[a-h][a-z]{0,6}", middle in "[i-q][a-z]{0,6}", last in "[r-z][a-z]{0,6}",
                ) {
                    let alpha = inventory(&first, 1);
                    let beta = inventory_with_state(&middle, 1, true);
                    let gamma = inventory_with_state(&last, 1, true);
                    let pair_entries = alpha.entries().iter().chain(beta.entries()).cloned().collect::<Vec<_>>();
                    let final_entries = pair_entries.iter().chain(gamma.entries()).cloned().collect::<Vec<_>>();
                    let mut combined = beta;

                    combined.append(alpha).expect("second owner");
                    let pair = combined.clone();
                    combined.append(gamma).expect("third owner");

                    prop_assert_eq!(pair.entries(), pair_entries.as_slice());
                    prop_assert_eq!(pair.listed(), 2);
                    prop_assert_eq!(pair.runner().to_string(), SUPPORTED_RUNNER);
                    prop_assert_eq!(combined.entries(), final_entries.as_slice());
                    prop_assert_eq!(combined.listed(), 3);
                    prop_assert_eq!(combined.runner().to_string(), SUPPORTED_RUNNER);
                }

                #[test]
                fn preserves_each_disjoint_owner_or_refuses_count_overflow(
                    alpha in "[a-m][a-z0-9_]{0,8}", beta in "[n-z][a-z0-9_]{0,8}", first in any::<u64>(), second in any::<u64>(),
                ) {
                    let mut combined = inventory(&beta, first);
                    let before = combined.clone();
                    let total = u128::from(first).checked_add(u128::from(second)).expect("two u64 counts fit u128");

                    let result = combined.append(inventory(&alpha, second));

                    if let Ok(expected) = u64::try_from(total) {
                        prop_assert!(result.is_ok());
                        prop_assert_eq!(combined.listed(), expected);
                        let owners = combined.entries().iter().map(|entry| entry.id.binary.package.to_string()).collect::<Vec<_>>();
                        prop_assert_eq!(owners, vec![alpha, beta]);
                    } else {
                        prop_assert!(result.is_err());
                        prop_assert_eq!(combined, before);
                    }
                }

                #[test]
                fn refuses_each_existing_identity_despite_different_metadata(
                    package in "[a-z][a-z0-9_]{0,8}", first in u64::MIN..1_000_000, second in u64::MIN..1_000_000,
                ) {
                    let mut combined = inventory(&package, first);
                    combined.append(inventory(&format!("{package}-other"), 1)).expect("distinct second owner");
                    let before = combined.clone();

                    let error = combined.append(inventory_with_state(&package, second, true)).expect_err("duplicate identity");

                    prop_assert!(error.to_string().contains("duplicate test identity"));
                    prop_assert_eq!(combined, before);
                }
            }
        }
    }
}
