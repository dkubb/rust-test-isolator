//! The cargo-nextest machine-readable list schema and exact-selection
//! contracts (ARCHITECTURE Section 8.1, blocker 5).
//!
//! Proven against cargo-nextest 0.9.122 with
//! `cargo nextest list --message-format json`:
//!
//! - the document has no schema-version field of its own, so schema
//!   acceptance rides on the tool-version pin;
//! - `test-count` counts every listed test case, not the matched set;
//!   the matched set is exactly the test cases whose `filter-match`
//!   status is `matches`, and zero matches is decided from that set;
//! - an ignored test lists with `"ignored": true` and mismatch reason
//!   `ignored` even when a filterset selects it exactly, so a required
//!   test that is ignored is detectable, and refusable, before any run;
//! - a repository `default-filter` masks an exactly selected test with
//!   mismatch reason `default-filter`; `--ignore-default-filter`
//!   restores it, so exact selection must pass that flag; and
//! - the same fully qualified test name can exist in several packages or
//!   binaries, so an exact filterset conjoins `package(=…)` and the retained
//!   `binary_id(=…)`; and
//! - `--workspace` is required when a root package's default-member set hides
//!   the selected member package from both listing and execution.

#![expect(
    clippy::implicit_return,
    reason = "the harness uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible parsing is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the contract lifecycle from parsing to projection"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use core::error;
use core::fmt;
use serde::Deserialize;
use std::collections::BTreeMap;

/// One failure while parsing an inventory or rendering a filterset.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[non_exhaustive]
#[derive(Debug)]
pub enum Error {
    /// The list document did not match the proven schema.
    Parse {
        /// The underlying deserialization error.
        source: serde_json::Error,
    },
    /// A test or package name contains bytes outside the proven-safe
    /// filterset alphabet, so an exact filterset cannot be rendered.
    UnsafeName {
        /// The rejected name.
        name: String,
    },
    /// An exact filterset for zero tests would select nothing; the
    /// caller must refuse earlier with its own zero-match evidence.
    EmptySelection,
}

impl fmt::Display for Error {
    #[inline]
    #[expect(
        clippy::use_debug,
        reason = "a rejected name may contain metacharacters or control bytes; Debug formatting escapes them"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { source } => {
                write!(
                    f,
                    "nextest list output did not match the proven schema: {source}"
                )
            }
            Self::UnsafeName { name } => {
                write!(
                    f,
                    "name {name:?} is outside the proven-safe filterset alphabet"
                )
            }
            Self::EmptySelection => {
                write!(f, "an exact filterset requires at least one test name")
            }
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
            Self::Parse { source } => Some(source),
            Self::UnsafeName { .. } | Self::EmptySelection => None,
        }
    }
}

/// One parsed `cargo nextest list --message-format json` document,
/// retaining the fields the inventory contract depends on.
#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct List {
    /// Every listed test case across every suite, including mismatched
    /// and ignored cases; never the matched count.
    #[serde(rename = "test-count")]
    pub test_count: u64,

    /// The listed suites, keyed by nextest's binary ID.
    #[serde(rename = "rust-suites")]
    pub rust_suites: BTreeMap<String, Suite>,
}

impl List {
    /// The exactly matched test IDs: every test case whose filter-match
    /// status is `matches`, in suite-then-name order. Zero-match
    /// detection is `matched().is_empty()`, decided before execution.
    #[inline]
    #[must_use]
    pub fn matched(&self) -> Vec<TestId> {
        let mut selected = Vec::new();
        for (suite_id, suite) in &self.rust_suites {
            for (name, case) in &suite.testcases {
                if matches!(case.filter_match, FilterMatch::Matches) {
                    selected.push(TestId {
                        suite_id: suite_id.clone(),
                        name: name.clone(),
                    });
                }
            }
        }
        selected
    }
}

/// One listed test suite (one test binary).
#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct Suite {
    /// The owning package's name.
    #[serde(rename = "package-name")]
    pub package_name: String,

    /// Nextest's stable binary ID for the suite.
    #[serde(rename = "binary-id")]
    pub binary_id: String,

    /// The compiled test binary's name.
    #[serde(rename = "binary-name")]
    pub binary_name: String,

    /// The target kind, such as `lib`.
    pub kind: String,

    /// The listing status; `listed` in every proven capture.
    pub status: String,

    /// The suite's test cases, keyed by fully qualified test name.
    pub testcases: BTreeMap<String, TestCase>,
}

/// One listed test case.
#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct TestCase {
    /// Whether the test is `#[ignore]`; an ignored test never matches
    /// without `--run-ignored`, even under an exact filterset.
    pub ignored: bool,

    /// Whether the current filterset and configuration select the test.
    #[serde(rename = "filter-match")]
    pub filter_match: FilterMatch,
}

/// One test case's filter decision.
#[expect(
    clippy::exhaustive_enums,
    reason = "the proven 0.9.122 filter statuses are closed by the version pin: adding a status must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum FilterMatch {
    /// The test is selected.
    Matches,
    /// The test is listed but not selected.
    Mismatch {
        /// Why the test is not selected.
        reason: MismatchReason,
    },
}

/// One proven reason a listed test is not selected. Any other reason
/// fails parsing, because an unproven exclusion cause must not be
/// silently accepted.
#[expect(
    clippy::exhaustive_enums,
    reason = "the proven 0.9.122 mismatch reasons are closed by the version pin: adding a reason must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MismatchReason {
    /// The test is `#[ignore]` and `--run-ignored` was absent.
    Ignored,
    /// The filterset expression did not select the test.
    Expression,
    /// The repository's configured `default-filter` excluded the test;
    /// exact selection therefore requires `--ignore-default-filter`.
    DefaultFilter,
}

/// One exactly selected test, addressed by suite and full name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub struct TestId {
    /// The owning suite's binary ID.
    pub suite_id: String,
    /// The fully qualified test name inside the suite.
    pub name: String,
}

/// Parses one `cargo nextest list --message-format json` document.
///
/// # Errors
///
/// Returns an error when the document does not match the proven
/// 0.9.122 schema, including any unproven mismatch reason.
#[inline]
pub fn parse_list(json: &str) -> Result<List, Error> {
    serde_json::from_str(json).map_err(|source| Error::Parse { source })
}

/// Renders the exact filterset selecting precisely the named tests in
/// the named package: `package(=…) & (test(=…) | …)`.
///
/// Every name must stay inside the proven-safe alphabet of ASCII
/// alphanumerics, underscores, and `::` separators, so the projection
/// cannot change meaning through filterset metacharacters; the
/// rendered expression is still only a projection, and the caller must
/// list again and compare the matched set before running tests.
///
/// # Errors
///
/// Returns an error when a name leaves the proven-safe alphabet or the
/// test set is empty.
#[inline]
pub fn render_exact_filterset(package: &str, tests: &[&str]) -> Result<String, Error> {
    validate_name(package)?;
    if tests.is_empty() {
        return Err(Error::EmptySelection);
    }
    let mut clauses = Vec::new();
    for name in tests {
        validate_name(name)?;
        clauses.push(format!("test(={name})"));
    }
    let union = clauses.join(" | ");
    Ok(format!("package(={package}) & ({union})"))
}

/// Renders one binary-qualified exact selection.
///
/// Each pair is the retained nextest binary ID and fully qualified test name.
/// The package conjunction is retained as an independent identity check.
///
/// # Errors
///
/// Returns an error when any projected name leaves the proven-safe alphabet
/// or the test set is empty.
#[inline]
pub fn render_binary_exact_filterset(
    package: &str,
    tests: &[(&str, &str)],
) -> Result<String, Error> {
    validate_name(package)?;
    if tests.is_empty() {
        return Err(Error::EmptySelection);
    }
    let mut clauses = Vec::new();
    for (binary, name) in tests {
        validate_name(binary)?;
        validate_name(name)?;
        clauses.push(format!("(binary_id(={binary}) & test(={name}))"));
    }
    Ok(format!("package(={package}) & ({})", clauses.join(" | ")))
}

/// Accepts exactly the proven-safe filterset alphabet: ASCII
/// alphanumerics, underscores, and colons.
fn validate_name(name: &str) -> Result<(), Error> {
    let safe = !name.is_empty()
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | ':'));
    if safe {
        Ok(())
    } else {
        Err(Error::UnsafeName {
            name: name.to_owned(),
        })
    }
}

#[cfg(test)]
/// Nextest contract tests, grouped by contract function: checked-in
/// captures pin the parsed schema, and real-tool runs prove the
/// selection contract end to end against invocation-owned directories.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {
    mod list {
        mod matched {
            use crate::nextest::{FilterMatch, List, MismatchReason, Suite, TestCase, TestId};
            use std::collections::BTreeMap;

            fn suite(binary_id: &str, testcases: BTreeMap<String, TestCase>) -> Suite {
                Suite {
                    package_name: "fixture".to_owned(),
                    binary_id: binary_id.to_owned(),
                    binary_name: "fixture".to_owned(),
                    kind: "lib".to_owned(),
                    status: "listed".to_owned(),
                    testcases,
                }
            }

            #[test]
            fn selects_only_matches_and_orders_by_suite_then_name() {
                let mut cases = BTreeMap::new();
                for (name, filter_match, ignored) in [
                    ("z", FilterMatch::Matches, false),
                    ("same", FilterMatch::Matches, true),
                    (
                        "ignored",
                        FilterMatch::Mismatch {
                            reason: MismatchReason::Ignored,
                        },
                        true,
                    ),
                    (
                        "expression",
                        FilterMatch::Mismatch {
                            reason: MismatchReason::Expression,
                        },
                        false,
                    ),
                    (
                        "default",
                        FilterMatch::Mismatch {
                            reason: MismatchReason::DefaultFilter,
                        },
                        false,
                    ),
                ] {
                    cases.insert(
                        name.to_owned(),
                        TestCase {
                            ignored,
                            filter_match,
                        },
                    );
                }
                let listing = List {
                    test_count: u64::MAX,
                    rust_suites: BTreeMap::from([
                        ("z".to_owned(), suite("z", cases)),
                        (
                            "a".to_owned(),
                            suite(
                                "a",
                                BTreeMap::from([(
                                    "same".to_owned(),
                                    TestCase {
                                        ignored: false,
                                        filter_match: FilterMatch::Matches,
                                    },
                                )]),
                            ),
                        ),
                    ]),
                };
                assert_eq!(
                    listing.matched(),
                    vec![
                        TestId {
                            suite_id: "a".to_owned(),
                            name: "same".to_owned()
                        },
                        TestId {
                            suite_id: "z".to_owned(),
                            name: "same".to_owned()
                        },
                        TestId {
                            suite_id: "z".to_owned(),
                            name: "z".to_owned()
                        },
                    ]
                );
            }

            #[test]
            fn empty_inventories_and_empty_suites_select_nothing() {
                let mut listing = List {
                    test_count: 0,
                    rust_suites: BTreeMap::new(),
                };
                assert!(listing.matched().is_empty());
                listing
                    .rust_suites
                    .insert("empty".to_owned(), suite("empty", BTreeMap::new()));
                assert!(listing.matched().is_empty());
            }
        }
    }

    #[expect(
        clippy::module_inception,
        reason = "RTI's Error trait contract repeats the trait and type names"
    )]
    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::nextest::Error;

                    #[test]
                    fn renders_each_failure_with_its_context() {
                        let source = serde_json::from_str::<bool>("{}")
                            .expect_err("an object cannot deserialize as a boolean");
                        let expected = format!(
                            "nextest list output did not match the proven schema: {source}"
                        );
                        assert_eq!(Error::Parse { source }.to_string(), expected);
                        assert_eq!(
                            Error::UnsafeName {
                                name: "bad\n\"name)".to_owned()
                            }
                            .to_string(),
                            r#"name "bad\n\"name)" is outside the proven-safe filterset alphabet"#
                        );
                        assert_eq!(
                            Error::EmptySelection.to_string(),
                            "an exact filterset requires at least one test name"
                        );
                    }
                }
            }
        }

        mod error {
            mod error {
                mod source {
                    use crate::nextest::Error;
                    use core::error::Error as _;

                    #[test]
                    fn exposes_the_retained_json_error() {
                        let source = serde_json::from_str::<bool>("{}")
                            .expect_err("an object cannot deserialize as a boolean");
                        let message = source.to_string();
                        let failure = Error::Parse { source };
                        let actual = failure
                            .source()
                            .expect("the parse cause must exist")
                            .downcast_ref::<serde_json::Error>()
                            .expect("the cause must retain its JSON error type");
                        assert_eq!(actual.to_string(), message);
                    }

                    #[test]
                    fn unsafe_names_and_empty_selections_have_no_source() {
                        for failure in [
                            Error::UnsafeName {
                                name: "unsafe)".to_owned(),
                            },
                            Error::EmptySelection,
                        ] {
                            assert!(failure.source().is_none());
                        }
                    }
                }
            }
        }
    }

    use super::{
        FilterMatch, List, MismatchReason, TestId, parse_list, render_binary_exact_filterset,
        render_exact_filterset,
    };
    use crate::workspace::{self, STABLE_TOOLCHAIN, Workspace};
    use std::path::Path;
    use std::process::Command;

    /// The checked-in unfiltered inventory of the fixture workspace.
    const LIST_ALL: &str = include_str!("../fixtures/nextest/list-all.json");

    /// The checked-in inventory captured with a repository `default-filter`
    /// masking an exactly selected test.
    const LIST_DEFAULT_FILTER: &str =
        include_str!("../fixtures/nextest/list-default-filter-mismatch.json");

    /// Runs one scrubbed `cargo nextest list --message-format json` in the
    /// workspace copy and parses the proven schema.
    fn list(fixture: &Workspace, target: &Path, extra: &[&str]) -> List {
        let mut command = fixture.cargo(STABLE_TOOLCHAIN);
        command
            .env("CARGO_TARGET_DIR", target)
            .args(["nextest", "list", "--message-format", "json"])
            .args(extra);
        let output = run(&mut command);
        parse_list(&output).expect("the real listing must match the proven schema")
    }

    /// Runs one command to completion and returns its standard output,
    /// panicking with the captured standard error on failure.
    fn run(command: &mut Command) -> String {
        let output = command.output().expect("the tool must spawn");
        assert!(
            output.status.success(),
            "the tool must exit zero: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("the tool output must be UTF-8")
    }

    mod parse_list {
        use super::{
            FilterMatch, LIST_ALL, LIST_DEFAULT_FILTER, MismatchReason, Workspace, list,
            parse_list, workspace,
        };
        use crate::nextest::Error;

        #[test]
        fn parses_an_empty_inventory_without_inventing_suites() {
            let parsed = parse_list(r#"{"test-count":0,"rust-suites":{}}"#)
                .expect("an empty inventory satisfies the schema");
            assert_eq!(parsed.test_count, 0);
            assert!(parsed.rust_suites.is_empty());
        }

        #[test]
        fn parses_the_captured_inventory() {
            let parsed = parse_list(LIST_ALL).expect("the capture must parse");
            assert_eq!(parsed.test_count, 7);
            let suites: Vec<&str> = parsed.rust_suites.keys().map(String::as_str).collect();
            assert_eq!(suites, ["alpha", "beta"]);
            let alpha = parsed
                .rust_suites
                .get("alpha")
                .expect("the alpha suite must be listed");
            assert_eq!(alpha.package_name, "alpha");
            assert_eq!(alpha.binary_id, "alpha");
            assert_eq!(alpha.binary_name, "alpha");
            assert_eq!(alpha.kind, "lib");
            assert_eq!(alpha.status, "listed");
            assert_eq!(alpha.testcases.len(), 5);
        }

        #[test]
        fn represents_the_ignored_test_as_a_pre_run_mismatch() {
            let parsed = parse_list(LIST_ALL).expect("the capture must parse");
            let case = parsed
                .rust_suites
                .get("alpha")
                .expect("the alpha suite must be listed")
                .testcases
                .get("tests::double_until::ignored_probe")
                .expect("the ignored test must still be listed");
            assert!(case.ignored, "the ignored flag must be explicit");
            assert_eq!(
                case.filter_match,
                FilterMatch::Mismatch {
                    reason: MismatchReason::Ignored,
                }
            );
        }

        #[test]
        fn represents_a_default_filter_mask_on_an_exact_selection() {
            let parsed = parse_list(LIST_DEFAULT_FILTER).expect("the capture must parse");
            let case = parsed
                .rust_suites
                .get("alpha")
                .expect("the alpha suite must be listed")
                .testcases
                .get("tests::describe::one_is_small")
                .expect("the masked test must still be listed");
            assert_eq!(
                case.filter_match,
                FilterMatch::Mismatch {
                    reason: MismatchReason::DefaultFilter,
                }
            );
        }

        #[test]
        fn rejects_an_unproven_mismatch_reason() {
            let doctored = LIST_ALL.replace("\"reason\":\"ignored\"", "\"reason\":\"planet\"");
            assert!(
                matches!(parse_list(&doctored), Err(Error::Parse { .. })),
                "an unproven exclusion cause must fail parsing"
            );
        }

        #[test]
        fn rejects_a_document_outside_the_schema() {
            assert!(
                matches!(parse_list("{\"test-count\":1}"), Err(Error::Parse { .. })),
                "a document without the proven fields must fail parsing"
            );
        }

        #[test]
        fn parses_the_real_tool_inventory() {
            let fixture = Workspace::materialize().expect("the fixture workspace must materialize");
            let target =
                workspace::owned_dir("nextest-target").expect("the target dir must create");
            let parsed = list(&fixture, target.path(), &[]);
            assert_eq!(parsed.test_count, 8);
            let ignored = parsed
                .rust_suites
                .get("alpha")
                .expect("the alpha suite must be listed")
                .testcases
                .get("tests::double_until::ignored_probe")
                .expect("the ignored test must be listed");
            assert!(ignored.ignored);
            assert_eq!(
                parsed.matched().len(),
                7,
                "every non-ignored test must match without a filterset"
            );
        }
    }

    mod matched {
        use super::{TestId, parse_list};

        #[test]
        fn selects_exactly_the_matching_cases_from_the_masked_capture() {
            let parsed = parse_list(super::LIST_DEFAULT_FILTER).expect("the capture must parse");
            assert_eq!(
                parsed.matched(),
                Vec::<TestId>::new(),
                "a default-filter mask must leave zero matches for the exact selection"
            );
        }
    }

    mod render_binary_exact_filterset {
        use crate::nextest::{Error, render_binary_exact_filterset};

        #[test]
        fn retains_binary_identity_selection_order_and_duplicates() {
            let actual = render_binary_exact_filterset(
                "alpha",
                &[
                    ("zeta", "tests::same"),
                    ("beta", "tests::same"),
                    ("zeta", "tests::same"),
                ],
            )
            .expect("safe binary-qualified identities must render");

            assert_eq!(
                actual,
                "package(=alpha) & ((binary_id(=zeta) & test(=tests::same)) | (binary_id(=beta) & test(=tests::same)) | (binary_id(=zeta) & test(=tests::same)))"
            );
        }

        #[test]
        fn rejects_an_empty_selection() {
            let actual = render_binary_exact_filterset("alpha", &[]);

            assert!(matches!(actual, Err(Error::EmptySelection)));
        }

        #[test]
        fn rejects_an_empty_package_before_the_empty_selection() {
            let actual = render_binary_exact_filterset("", &[]);

            assert!(matches!(actual, Err(Error::UnsafeName { name }) if name.is_empty()));
        }

        #[test]
        fn rejects_a_package_metacharacter() {
            let actual = render_binary_exact_filterset("alpha)", &[("alpha", "tests::same")]);

            assert!(matches!(actual, Err(Error::UnsafeName { name }) if name == "alpha)"));
        }

        #[test]
        fn rejects_a_binary_metacharacter_before_the_test_name() {
            let actual = render_binary_exact_filterset("alpha", &[("alpha)", "tests(evil)")]);

            assert!(matches!(actual, Err(Error::UnsafeName { name }) if name == "alpha)"));
        }

        #[test]
        fn rejects_a_test_metacharacter_after_a_safe_binary() {
            let actual = render_binary_exact_filterset("alpha", &[("alpha", "tests(evil)")]);

            assert!(matches!(actual, Err(Error::UnsafeName { name }) if name == "tests(evil)"));
        }
    }

    mod render_exact_filterset {
        use super::{
            TestId, Workspace, list, render_binary_exact_filterset, render_exact_filterset, run,
            workspace,
        };

        #[test]
        fn renders_a_package_scoped_union() {
            let filterset = render_exact_filterset(
                "alpha",
                &[
                    "tests::describe::one_is_small",
                    "tests::issue_token::preserves_value",
                ],
            )
            .expect("safe names must render");
            assert_eq!(
                filterset,
                "package(=alpha) & (test(=tests::describe::one_is_small) \
                 | test(=tests::issue_token::preserves_value))"
            );
        }

        #[test]
        fn rejects_a_name_outside_the_safe_alphabet() {
            assert!(
                render_exact_filterset("alpha", &["tests::describe(evil)"]).is_err(),
                "a filterset metacharacter in a test name must be rejected"
            );
        }

        #[test]
        fn rejects_an_unsafe_package_name() {
            assert!(
                render_exact_filterset("alpha)", &["tests::describe::one_is_small"]).is_err(),
                "a filterset metacharacter in a package name must be rejected"
            );
        }

        #[test]
        fn rejects_an_empty_selection() {
            assert!(
                render_exact_filterset("alpha", &[]).is_err(),
                "an exact filterset requires at least one test name"
            );
        }

        #[test]
        fn round_trips_exact_selection_against_the_real_tool() {
            let fixture = Workspace::materialize().expect("the fixture workspace must materialize");
            let target =
                workspace::owned_dir("nextest-target").expect("the target dir must create");
            let intended = TestId {
                suite_id: "alpha".to_owned(),
                name: "tests::describe::one_is_small".to_owned(),
            };

            // The same test name exists in both packages and in two alpha
            // binaries, so an exact projection needs both qualifiers.
            let unqualified = list(
                &fixture,
                target.path(),
                &["-E", "test(=tests::describe::one_is_small)"],
            );
            assert_eq!(
                unqualified.matched().len(),
                3,
                "an unqualified exact name must be ambiguous across packages and binaries"
            );

            let package_only = render_exact_filterset("alpha", &["tests::describe::one_is_small"])
                .expect("the package-only witness must render");
            assert_eq!(
                list(&fixture, target.path(), &["-E", &package_only])
                    .matched()
                    .len(),
                2,
                "a package qualifier alone must remain ambiguous across alpha binaries",
            );

            let filterset = render_binary_exact_filterset(
                "alpha",
                &[("alpha", "tests::describe::one_is_small")],
            )
            .expect("safe identities must render");
            let qualified = list(&fixture, target.path(), &["-E", &filterset]);
            assert_eq!(
                qualified.matched(),
                vec![intended.clone()],
                "the projected filterset must select exactly the intended test"
            );

            // Zero matches is decided from the matched set of a listing.
            let absent = render_binary_exact_filterset(
                "alpha",
                &[("alpha", "tests::describe::nonexistent")],
            )
            .expect("safe identities must render");
            let zero = list(&fixture, target.path(), &["-E", &absent]);
            assert_eq!(zero.matched(), Vec::<TestId>::new());

            // A repository default-filter silently masks the exact
            // selection; `--ignore-default-filter` restores it, so the
            // adapter must always pass that flag.
            fixture
                .write_file(
                    ".config/nextest.toml",
                    "[profile.default]\ndefault-filter = \"not test(/tests::describe::/)\"\n",
                )
                .expect("the nextest configuration must install");
            let masked = list(&fixture, target.path(), &["-E", &filterset]);
            assert_eq!(
                masked.matched(),
                Vec::<TestId>::new(),
                "a repository default-filter must be able to mask an exact selection"
            );
            let restored = list(
                &fixture,
                target.path(),
                &["--ignore-default-filter", "-E", &filterset],
            );
            assert_eq!(
                restored.matched(),
                vec![intended],
                "--ignore-default-filter must restore the exact selection"
            );
            fixture
                .remove_file(".config/nextest.toml")
                .expect("the nextest configuration must uninstall");
        }

        #[test]
        fn reaches_a_member_hidden_by_the_root_default_member_set() {
            let fixture = Workspace::materialize_member_workspace()
                .expect("the member workspace must materialize");
            let list_target = workspace::owned_dir("nextest-member-list-target")
                .expect("the list target must create");
            let run_target = workspace::owned_dir("nextest-member-run-target")
                .expect("the run target must create");
            let filterset = render_binary_exact_filterset(
                "member",
                &[("member", "tests::witness::returns_one")],
            )
            .expect("the member filterset must render");

            let hidden = list(
                &fixture,
                list_target.path(),
                &["--ignore-default-filter", "-E", &filterset],
            );
            let selected = list(
                &fixture,
                list_target.path(),
                &["--workspace", "--ignore-default-filter", "-E", &filterset],
            );

            assert_eq!(hidden.matched(), Vec::<TestId>::new());
            assert_eq!(
                selected.matched(),
                vec![TestId {
                    suite_id: "member".to_owned(),
                    name: "tests::witness::returns_one".to_owned(),
                }]
            );

            let mut command = fixture.cargo(workspace::STABLE_TOOLCHAIN);
            command
                .env("CARGO_TARGET_DIR", run_target.path())
                .env("NEXTEST_EXPERIMENTAL_LIBTEST_JSON", "1")
                .args([
                    "nextest",
                    "run",
                    "--workspace",
                    "--message-format",
                    "libtest-json-plus",
                    "--message-format-version",
                    "0.1",
                    "--ignore-default-filter",
                    "--no-fail-fast",
                    "-E",
                    &filterset,
                ]);
            let output = run(&mut command);

            assert!(output.contains("tests::witness::returns_one"));
            assert!(output.contains("\"event\":\"ok\""));
        }
    }
}

#[cfg(test)]
/// Nextest projection property tests: bounded-exhaustive sweeps over
/// the filterset alphabet, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "property tests live inline with the code under test"
)]
mod proptests {
    #[expect(
        clippy::disallowed_methods,
        reason = "serde_json's test-only json macro unwraps infallible primitive serialization"
    )]
    mod parse_list {
        use crate::nextest::{FilterMatch, MismatchReason, parse_list};
        use core::error::Error as _;
        use proptest::prelude::*;
        use proptest::{collection, sample};
        use serde_json::{Map, json};
        use std::collections::BTreeMap;

        proptest! {
            #[test]
            fn preserves_generated_suite_and_case_fields(
                cases in collection::vec((any::<bool>(), sample::select(vec![
                    (FilterMatch::Matches, None),
                    (FilterMatch::Mismatch { reason: MismatchReason::Ignored }, Some("ignored")),
                    (FilterMatch::Mismatch { reason: MismatchReason::Expression }, Some("expression")),
                    (FilterMatch::Mismatch { reason: MismatchReason::DefaultFilter }, Some("default-filter")),
                ])), 0..12),
                test_count in any::<u64>(),
                suite_id in ".{0,16}",
                package in ".{0,16}",
                binary_id in ".{0,16}",
                binary_name in ".{0,16}",
                kind in ".{0,16}",
                status in ".{0,16}",
                prefix in ".{0,16}",
            ) {
                let mut case_documents = Map::new();
                let mut expected = BTreeMap::new();
                for (index, (ignored, (filter_match, reason))) in cases.into_iter().enumerate() {
                    let name = format!("{prefix}-{index}");
                    let filter = reason.map_or_else(
                        || json!({"status": "matches"}),
                        |wire_reason| json!({"status": "mismatch", "reason": wire_reason}),
                    );
                    case_documents.insert(name.clone(), json!({
                        "ignored": ignored, "filter-match": filter,
                    }));
                    expected.insert(name, (ignored, filter_match));
                }
                let mut suites = Map::new();
                suites.insert(suite_id.clone(), json!({
                    "package-name": package,
                    "binary-id": binary_id,
                    "binary-name": binary_name,
                    "kind": kind,
                    "status": status,
                    "testcases": case_documents,
                }));
                let document = json!({"test-count": test_count, "rust-suites": suites}).to_string();
                let parsed = parse_list(&document).expect("the complete schema must parse");
                prop_assert_eq!(parsed.test_count, test_count);
                prop_assert_eq!(parsed.rust_suites.len(), 1);
                let suite = parsed.rust_suites.get(&suite_id).expect("the exact suite key must remain");
                prop_assert_eq!(
                    (suite.package_name.as_str(), suite.binary_id.as_str(),
                        suite.binary_name.as_str(), suite.kind.as_str(), suite.status.as_str()),
                    (package.as_str(), binary_id.as_str(), binary_name.as_str(), kind.as_str(), status.as_str())
                );
                let actual: BTreeMap<_, _> = suite.testcases.iter()
                    .map(|(name, case)| (name.clone(), (case.ignored, case.filter_match))).collect();
                prop_assert_eq!(actual, expected);
            }

            #[test]
            fn retains_errors_for_unknown_filters_and_missing_fields(suffix in "[a-z]{0,16}") {
                let count: u64 = 1;
                let filters = [
                    json!({"status": format!("unproven{suffix}")}),
                    json!({"status": "mismatch", "reason": format!("unproven{suffix}")}),
                ];
                let mut documents = vec![json!({"test-count": count}).to_string()];
                for filter in filters {
                    documents.push(json!({
                        "test-count": count,
                        "rust-suites": {"fixture": {
                            "package-name": "fixture", "binary-id": "fixture",
                            "binary-name": "fixture", "kind": "lib", "status": "listed",
                            "testcases": {"test": {"ignored": false, "filter-match": filter}},
                        }},
                    }).to_string());
                }
                for document in documents {
                    let failure = parse_list(&document).expect_err("the schema is invalid");
                    let source = failure.source().expect("the JSON cause must be retained")
                        .downcast_ref::<serde_json::Error>()
                        .expect("the cause must retain its JSON error type");
                    prop_assert!(source.is_data());
                }
            }
        }
    }

    mod list {
        mod matched {
            use crate::nextest::{FilterMatch, List, MismatchReason, Suite, TestCase, TestId};
            use proptest::prelude::*;
            use proptest::{collection, sample};
            use std::collections::BTreeMap;

            proptest! {
                #[test]
                fn preserves_generated_selection_identity_and_order(
                    suites in collection::vec(collection::vec((
                        any::<bool>(), any::<bool>(), sample::select(vec![
                            MismatchReason::Ignored, MismatchReason::Expression,
                            MismatchReason::DefaultFilter,
                        ]),
                    ), 0..8), 0..8),
                    test_count in any::<u64>(),
                    suite_prefix in ".{0,16}",
                    test_prefix in ".{0,16}",
                ) {
                    let mut rust_suites = BTreeMap::new();
                    let mut expected = Vec::new();
                    for (suite_index, cases) in suites.into_iter().enumerate().rev() {
                        let suite_id = format!("{suite_prefix}-{suite_index}");
                        let mut testcases = BTreeMap::new();
                        for (test_index, (selected, ignored, reason)) in cases.into_iter().enumerate().rev() {
                            let name = format!("{test_prefix}-{test_index}");
                            let filter_match = if selected {
                                expected.push(TestId { suite_id: suite_id.clone(), name: name.clone() });
                                FilterMatch::Matches
                            } else {
                                FilterMatch::Mismatch { reason }
                            };
                            testcases.insert(name, TestCase { ignored, filter_match });
                        }
                        rust_suites.insert(suite_id.clone(), Suite {
                            package_name: "fixture".to_owned(),
                            binary_id: suite_id,
                            binary_name: "fixture".to_owned(),
                            kind: "lib".to_owned(),
                            status: "listed".to_owned(),
                            testcases,
                        });
                    }
                    expected.sort_unstable();
                    let listing = List { test_count, rust_suites };
                    prop_assert_eq!(listing.matched(), expected);
                }
            }
        }
    }

    #[expect(
        clippy::module_inception,
        reason = "RTI's Error trait contract repeats the trait and type names"
    )]
    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::nextest::Error;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn preserves_generated_parse_details_and_escaped_names(
                            detail in "[a-z]{0,32}",
                            name in ".{0,32}",
                        ) {
                            let document = format!("\"{detail}\"");
                            let source = serde_json::from_str::<bool>(&document)
                                .expect_err("a JSON string cannot deserialize as a boolean");
                            let parse_message = format!(
                                "nextest list output did not match the proven schema: {source}"
                            );
                            prop_assert_eq!(Error::Parse { source }.to_string(), parse_message);
                            let name_message = format!(
                                "name {name:?} is outside the proven-safe filterset alphabet"
                            );
                            prop_assert_eq!(Error::UnsafeName { name }.to_string(), name_message);
                            prop_assert_eq!(
                                Error::EmptySelection.to_string(),
                                "an exact filterset requires at least one test name"
                            );
                        }
                    }
                }
            }
        }

        mod error {
            mod error {
                mod source {
                    use crate::nextest::Error;
                    use core::error::Error as _;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn preserves_generated_parse_causes(detail in "[a-z]{0,32}") {
                            let document = format!("\"{detail}\"");
                            let source = serde_json::from_str::<bool>(&document)
                                .expect_err("a JSON string cannot deserialize as a boolean");
                            let message = source.to_string();
                            let failure = Error::Parse { source };
                            let actual = failure.source().expect("the parse cause must exist")
                                .downcast_ref::<serde_json::Error>()
                                .expect("the cause must retain its JSON error type");
                            prop_assert_eq!(actual.to_string(), message);
                        }

                        #[test]
                        fn generated_names_do_not_create_error_causes(name in ".{0,32}") {
                            for failure in [Error::UnsafeName { name }, Error::EmptySelection] {
                                prop_assert!(failure.source().is_none());
                            }
                        }
                    }
                }
            }
        }
    }

    mod render_binary_exact_filterset {
        use crate::nextest::{Error, render_binary_exact_filterset};
        use proptest::collection;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn generated_identities_preserve_exact_clauses(
                package in "[A-Za-z0-9_:]{1,24}",
                identities in collection::vec(
                    ("[A-Za-z0-9_:]{1,24}", "[A-Za-z0-9_:]{1,24}"), 1..8),
            ) {
                let selection: Vec<(&str, &str)> = identities.iter()
                    .map(|(binary, name)| (binary.as_str(), name.as_str())).collect();
                let clauses: Vec<String> = identities.iter()
                    .map(|(binary, name)| format!("(binary_id(={binary}) & test(={name}))")).collect();
                let expected = format!("package(={package}) & ({})", clauses.join(" | "));

                let actual = render_binary_exact_filterset(&package, &selection)
                    .expect("generated safe identities must render");

                prop_assert_eq!(actual, expected);
            }

            #[test]
            fn generated_safe_packages_reject_empty_selection(package in "[A-Za-z0-9_:]{1,24}") {
                let actual = render_binary_exact_filterset(&package, &[]);

                prop_assert!(matches!(actual, Err(Error::EmptySelection)));
            }

            #[test]
            fn generated_unsafe_packages_retain_the_rejected_name(
                name in prop_oneof![Just(String::new()), "[^A-Za-z0-9_:]"],
            ) {
                let actual = render_binary_exact_filterset(&name, &[("alpha", "tests::same")]);

                prop_assert!(matches!(actual, Err(Error::UnsafeName { name: rejected }) if rejected == name), "the unsafe package must be retained exactly");
            }

            #[test]
            fn generated_unsafe_binaries_retain_the_rejected_name(
                name in prop_oneof![Just(String::new()), "[^A-Za-z0-9_:]"],
            ) {
                let actual = render_binary_exact_filterset("alpha", &[(name.as_str(), "tests::same")]);

                prop_assert!(matches!(actual, Err(Error::UnsafeName { name: rejected }) if rejected == name), "the unsafe binary must be retained exactly");
            }

            #[test]
            fn generated_unsafe_tests_retain_the_rejected_name(
                name in prop_oneof![Just(String::new()), "[^A-Za-z0-9_:]"],
            ) {
                let actual = render_binary_exact_filterset("alpha", &[("alpha", name.as_str())]);

                prop_assert!(matches!(actual, Err(Error::UnsafeName { name: rejected }) if rejected == name), "the unsafe test must be retained exactly");
            }
        }
    }

    mod render_exact_filterset {
        use crate::nextest::{Error, render_exact_filterset};
        use proptest::collection;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn generated_names_preserve_exact_selection_order(
                package in "[A-Za-z0-9_:]{1,24}",
                names in collection::vec("[A-Za-z0-9_:]{1,24}", 1..8),
            ) {
                let selection: Vec<&str> = names.iter().map(String::as_str).collect();
                let clauses: Vec<String> = names.iter()
                    .map(|name| format!("test(={name})")).collect();
                let expected = format!("package(={package}) & ({})", clauses.join(" | "));

                let actual = render_exact_filterset(&package, &selection)
                    .expect("generated safe selections must render");

                prop_assert_eq!(actual, expected);
            }

            #[test]
            fn generated_safe_packages_reject_empty_selection(package in "[A-Za-z0-9_:]{1,24}") {
                let actual = render_exact_filterset(&package, &[]);

                prop_assert!(matches!(actual, Err(Error::EmptySelection)));
            }

            #[test]
            fn generated_unsafe_packages_retain_the_rejected_name(
                name in prop_oneof![Just(String::new()), "[^A-Za-z0-9_:]"],
            ) {
                let actual = render_exact_filterset(&name, &["tests::same"]);

                prop_assert!(matches!(actual, Err(Error::UnsafeName { name: rejected }) if rejected == name), "the unsafe package must be retained exactly");
            }

            #[test]
            fn generated_unsafe_tests_retain_the_rejected_name(
                name in prop_oneof![Just(String::new()), "[^A-Za-z0-9_:]"],
            ) {
                let actual = render_exact_filterset("alpha", &["tests::first", name.as_str()]);

                prop_assert!(matches!(actual, Err(Error::UnsafeName { name: rejected }) if rejected == name), "the unsafe test must be retained exactly");
            }
        }

        #[test]
        fn every_safe_alphabet_character_renders_inside_its_clause() {
            let safe: Vec<char> = ('a'..='z')
                .chain('A'..='Z')
                .chain('0'..='9')
                .chain(['_', ':'])
                .collect();
            for character in safe {
                let name = format!("tests::case{character}");
                let filterset = render_exact_filterset("alpha", &[name.as_str()])
                    .expect("every safe-alphabet name must render");
                assert_eq!(filterset, format!("package(=alpha) & (test(={name}))"));
            }
        }

        #[test]
        fn every_ascii_character_outside_the_safe_alphabet_is_rejected() {
            for code in u8::MIN..=127 {
                let character = char::from(code);
                if character.is_ascii_alphanumeric() || matches!(character, '_' | ':') {
                    continue;
                }
                let name = format!("tests::case{character}");
                assert!(
                    render_exact_filterset("alpha", &[name.as_str()]).is_err(),
                    "character {code} must be rejected"
                );
            }
        }

        #[test]
        fn clause_count_always_equals_the_selection_size() {
            let names = ["tests::a::one", "tests::b::two", "tests::c::three"];
            for size in 1..=names.len() {
                let selection = names.get(..size).expect("the slice bound is in range");
                let filterset = render_exact_filterset("alpha", selection)
                    .expect("every safe-alphabet selection must render");
                assert_eq!(filterset.matches("test(=").count(), size);
                let separators = size.checked_sub(1).expect("the size is at least one");
                assert_eq!(filterset.matches(" | ").count(), separators);
            }
        }
    }
}
