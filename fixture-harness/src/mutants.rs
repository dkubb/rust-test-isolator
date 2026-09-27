//! The cargo-mutants selection, projection, and accounting contracts
//! (ARCHITECTURE Section 10.3, blockers 9 and 10).
//!
//! Proven against cargo-mutants 27.1.0:
//!
//! - `cargo mutants --list --json` reports each mutant with its
//!   package, file, structured owning-function name and span, mutation
//!   span, replacement, and genre, so candidates project onto a target
//!   function by structured attribution rather than name matching;
//! - execution selects mutants through `--re`, a regular-expression
//!   search over the mutant name; an anchored alternation of
//!   meta-escaped exact names is proven exact by a second
//!   `--list --json --re` whose result must equal the intended
//!   candidate set, and blanket escaping is proven to break selection
//!   because the engine reads `\<` and `\>` as word boundaries;
//! - a root package's default-member set hides its member mutants unless
//!   workspace-wide listings pass `--workspace`; exact per-target relisting
//!   and execution reach that same member through `--package`;
//! - additional arguments after `--` forward to the test tool
//!   (`--test-tool nextest` forwards a nextest filterset), and the same
//!   mutant flips between `MissedMutant` and `CaughtMutant` purely on
//!   the forwarded filter, so test scoping is enforceable;
//! - `mutants.out/outcomes.json` under `--output` accounts every
//!   planned mutant with exactly one summary from `CaughtMutant`,
//!   `MissedMutant`, `Timeout`, or `Unviable` (`Success` marks the
//!   baseline), and the process exit code alone does not encode the
//!   full result, so verdicts must parse the outcome document; and
//! - `--timeout` bounds each mutant's test phase; without it an
//!   infinite-loop mutant would inherit an auto budget, so the adapter
//!   always sets the budget explicitly.

#![expect(
    clippy::implicit_return,
    reason = "the harness uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the contract lifecycle from listing to accounting"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]
#![expect(
    clippy::single_call_fn,
    reason = "the escape helper is a named single-call function so the metacharacter set stays reviewable"
)]

use core::error;
use core::fmt;
use serde::Deserialize;
use std::collections::BTreeMap;

/// One failure while parsing mutants output or projecting a selection.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[non_exhaustive]
#[derive(Debug)]
pub enum Error {
    /// A mutants document did not match the proven schema.
    Parse {
        /// The underlying deserialization error.
        source: serde_json::Error,
    },
    /// An exact selection regular expression for zero mutants would
    /// select everything downstream; the caller must refuse earlier.
    EmptySelection,
    /// A planned mutant name is missing from, or duplicated or
    /// unplanned in, the parsed outcomes; the task verdict must not
    /// silently drop or invent a mutant.
    Unaccounted {
        /// The rendered accounting failure.
        detail: String,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { source } => {
                write!(
                    f,
                    "mutants output did not match the proven schema: {source}"
                )
            }
            Self::EmptySelection => {
                write!(f, "an exact mutant selection requires at least one name")
            }
            Self::Unaccounted { detail } => {
                write!(f, "mutant accounting failed: {detail}")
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
            Self::EmptySelection | Self::Unaccounted { .. } => None,
        }
    }
}

/// One planned mutant from `cargo mutants --list --json`.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Mutant {
    /// The unique mutant name `--re` searches, in
    /// `file:line:column: replace …` form.
    pub name: String,

    /// The owning package's name.
    pub package: String,

    /// The workspace-relative source file.
    pub file: String,

    /// The owning function, with its structured span.
    pub function: Function,

    /// The mutated source span inside the owning function.
    pub span: Span,

    /// The replacement source text.
    pub replacement: String,

    /// The mutation genre, such as `FnValue` or `BinaryOperator`.
    pub genre: String,
}

/// One mutant's owning function.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Function {
    /// The function's unqualified name.
    pub function_name: String,

    /// The function's rendered return type, such as `-> u64`.
    pub return_type: String,

    /// The function's full source span.
    pub span: Span,
}

/// One source span in line and column positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Span {
    /// The span's inclusive start.
    pub start: Position,

    /// The span's end.
    pub end: Position,
}

impl Span {
    /// Whether the other span starts and ends inside this span.
    #[inline]
    #[must_use]
    pub const fn contains(&self, other: &Self) -> bool {
        self.start.at_or_before(&other.start) && other.end.at_or_before(&self.end)
    }
}

/// One line and column position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct Position {
    /// The one-based line.
    pub line: u64,

    /// The one-based column.
    pub column: u64,
}

impl Position {
    /// Whether this position is at or before the other position.
    #[inline]
    #[must_use]
    pub const fn at_or_before(&self, other: &Self) -> bool {
        self.line < other.line || (self.line == other.line && self.column <= other.column)
    }
}

/// The parsed `mutants.out/outcomes.json` document.
#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct Outcomes {
    /// Every scenario outcome, baseline included.
    pub outcomes: Vec<Outcome>,

    /// The number of planned mutants.
    pub total_mutants: u64,

    /// The number of surviving mutants.
    pub missed: u64,

    /// The number of caught mutants.
    pub caught: u64,

    /// The number of timed-out mutants.
    pub timeout: u64,

    /// The number of unviable mutants.
    pub unviable: u64,

    /// The reporting tool's version.
    pub cargo_mutants_version: String,
}

/// One scenario's outcome.
#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct Outcome {
    /// What ran: the baseline or one mutant.
    pub scenario: Scenario,

    /// The scenario's one-word verdict.
    pub summary: Summary,
}

/// One executed scenario.
#[expect(
    clippy::large_enum_variant,
    reason = "outcomes are bounded by the planned mutant count; boxing would complicate parsing for no measurable gain"
)]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub enum Scenario {
    /// The unmutated baseline build and test run.
    Baseline,

    /// One mutant scenario.
    Mutant(Mutant),
}

/// One proven scenario verdict. Any other verdict fails parsing,
/// because an unproven outcome state must not be silently accepted.
#[expect(
    clippy::exhaustive_enums,
    reason = "the proven 27.1.0 verdicts are closed by the version pin: adding a verdict must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub enum Summary {
    /// The baseline built and its tests passed.
    Success,

    /// The mutant was caught by a failing test.
    CaughtMutant,

    /// The mutant survived the forwarded tests.
    MissedMutant,

    /// The mutant's test phase exceeded the explicit budget.
    Timeout,

    /// The mutant did not compile.
    Unviable,
}

/// Parses one `cargo mutants --list --json` document.
///
/// # Errors
///
/// Returns an error when the document does not match the proven
/// 27.1.0 schema.
#[inline]
pub fn parse_list(json: &str) -> Result<Vec<Mutant>, Error> {
    serde_json::from_str(json).map_err(|source| Error::Parse { source })
}

/// Parses one `mutants.out/outcomes.json` document.
///
/// # Errors
///
/// Returns an error when the document does not match the proven
/// 27.1.0 schema, including any unproven summary verdict.
#[inline]
pub fn parse_outcomes(json: &str) -> Result<Outcomes, Error> {
    serde_json::from_str(json).map_err(|source| Error::Parse { source })
}

/// Renders the anchored alternation of escaped exact mutant names for
/// `--re`.
///
/// The rendered expression is only a projection: the caller must run a
/// second `--list --json --re` and compare the listed set against the
/// intended candidates before executing mutants.
///
/// # Errors
///
/// Returns an error when the name set is empty.
#[inline]
pub fn exact_selection_regex(names: &[&str]) -> Result<String, Error> {
    if names.is_empty() {
        return Err(Error::EmptySelection);
    }
    let escaped: Vec<String> = names.iter().map(|name| escape(name)).collect();
    let alternation = escaped.join("|");
    Ok(format!("^(?:{alternation})$"))
}

/// Escapes one mutant name for literal use inside a regular
/// expression by backslash-escaping exactly the metacharacter set the
/// regex syntax reserves. Over-escaping is proven harmful, not safe:
/// the tool's engine reads `\<` and `\>` as word-boundary assertions,
/// so a blanket-escaped name silently selects nothing.
fn escape(name: &str) -> String {
    let mut escaped = String::new();
    for character in name.chars() {
        if matches!(
            character,
            '\\' | '.'
                | '+'
                | '*'
                | '?'
                | '('
                | ')'
                | '|'
                | '['
                | ']'
                | '{'
                | '}'
                | '^'
                | '$'
                | '#'
                | '&'
                | '-'
                | '~'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Accounts every planned mutant against the parsed outcomes: each
/// planned name must map to exactly one mutant verdict, and no mutant
/// verdict may be unplanned. The baseline is excluded.
///
/// # Errors
///
/// Returns an error when a planned mutant is missing, duplicated, or
/// joined by an unplanned mutant outcome.
#[inline]
pub fn account(
    planned: &[Mutant],
    outcomes: &Outcomes,
) -> Result<BTreeMap<String, Summary>, Error> {
    let mut verdicts = BTreeMap::new();
    for outcome in &outcomes.outcomes {
        match &outcome.scenario {
            Scenario::Baseline => {}
            Scenario::Mutant(mutant) => {
                if verdicts
                    .insert(mutant.name.clone(), outcome.summary)
                    .is_some()
                {
                    return Err(Error::Unaccounted {
                        detail: format!("mutant {:?} has more than one outcome", mutant.name),
                    });
                }
            }
        }
    }
    for mutant in planned {
        if !verdicts.contains_key(&mutant.name) {
            return Err(Error::Unaccounted {
                detail: format!("planned mutant {:?} has no outcome", mutant.name),
            });
        }
    }
    if verdicts.len() != planned.len() {
        return Err(Error::Unaccounted {
            detail: format!(
                "{} outcomes for {} planned mutants",
                verdicts.len(),
                planned.len()
            ),
        });
    }
    Ok(verdicts)
}

#[cfg(test)]
/// Mutants contract tests, grouped by contract function: checked-in
/// captures pin the parsed schemas, and real-tool runs prove listing,
/// exact projection, filter forwarding, and outcome accounting.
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
    mod span {
        mod contains {
            use crate::mutants::{Position, Span};

            fn span(start: (u64, u64), end: (u64, u64)) -> Span {
                Span {
                    start: Position {
                        line: start.0,
                        column: start.1,
                    },
                    end: Position {
                        line: end.0,
                        column: end.1,
                    },
                }
            }

            #[test]
            fn includes_boundaries_and_rejects_either_outside_endpoint() {
                let outer = span((2, 3), (4, 5));
                for (start, end, expected) in [
                    ((2, 3), (4, 5), true),
                    ((3, 0), (3, u64::MAX), true),
                    ((2, 3), (3, 0), true),
                    ((3, 0), (4, 5), true),
                    ((2, 2), (4, 5), false),
                    ((1, u64::MAX), (4, 5), false),
                    ((2, 3), (4, 6), false),
                    ((2, 3), (5, 0), false),
                ] {
                    assert_eq!(outer.contains(&span(start, end)), expected);
                }
                let widest = span((0, 0), (u64::MAX, u64::MAX));
                assert!(widest.contains(&widest));
                assert!(widest.contains(&outer));
                assert!(!outer.contains(&widest));
            }
        }
    }

    mod position {
        mod at_or_before {
            use crate::mutants::Position;

            #[test]
            fn orders_lines_before_columns_and_includes_equal_positions() {
                for (left, right, expected) in [
                    ((0, 0), (0, 0), true),
                    ((1, 2), (1, 3), true),
                    ((1, 3), (1, 2), false),
                    ((1, u64::MAX), (2, 0), true),
                    ((2, 0), (1, u64::MAX), false),
                    ((u64::MAX, u64::MAX), (u64::MAX, u64::MAX), true),
                    ((u64::MAX, 0), (u64::MAX, u64::MAX), true),
                    ((u64::MAX, u64::MAX), (u64::MAX, 0), false),
                ] {
                    let start = Position {
                        line: left.0,
                        column: left.1,
                    };
                    let end = Position {
                        line: right.0,
                        column: right.1,
                    };
                    assert_eq!(start.at_or_before(&end), expected);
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
                    use crate::mutants::Error;

                    #[test]
                    fn renders_each_failure_with_its_context() {
                        let source = serde_json::from_str::<bool>("{}")
                            .expect_err("an object cannot deserialize as a boolean");
                        let expected =
                            format!("mutants output did not match the proven schema: {source}");
                        assert_eq!(Error::Parse { source }.to_string(), expected);
                        assert_eq!(
                            Error::EmptySelection.to_string(),
                            "an exact mutant selection requires at least one name"
                        );
                        assert_eq!(
                            Error::Unaccounted {
                                detail: "missing mutant".to_owned()
                            }
                            .to_string(),
                            "mutant accounting failed: missing mutant"
                        );
                    }
                }
            }
        }

        mod error {
            mod error {
                mod source {
                    use crate::mutants::Error;
                    use core::error::Error as _;

                    #[test]
                    fn exposes_the_retained_parse_error() {
                        let expected = serde_json::from_str::<bool>("{}")
                            .expect_err("an object cannot deserialize as a boolean");
                        let detail = expected.to_string();
                        let failure = Error::Parse { source: expected };
                        let actual = failure
                            .source()
                            .expect("the parse cause must exist")
                            .downcast_ref::<serde_json::Error>()
                            .expect("the cause must retain its JSON error type");
                        assert_eq!(actual.to_string(), detail);
                    }

                    #[test]
                    fn selection_and_accounting_failures_have_no_source() {
                        for failure in [
                            Error::EmptySelection,
                            Error::Unaccounted {
                                detail: "missing mutant".to_owned(),
                            },
                        ] {
                            assert!(failure.source().is_none());
                        }
                    }
                }
            }
        }
    }

    use super::{
        Mutant, Outcomes, Scenario, Summary, account, exact_selection_regex, parse_list,
        parse_outcomes,
    };
    use crate::workspace::{STABLE_TOOLCHAIN, Workspace, owned_dir};
    use std::fs;
    use std::path::Path;

    /// The cargo-mutants exit code of a fully caught run.
    const CAUGHT_EXIT_CODE: i32 = 0;

    /// The cargo-mutants exit code when a mutant survives.
    const MISSED_EXIT_CODE: i32 = 2;

    /// The checked-in listing of the whole fixture workspace.
    const LIST: &str = include_str!("../fixtures/mutants/list.json");

    /// The checked-in outcome document of the alpha package run with its
    /// unit contract classes forwarded and a ten-second timeout budget.
    const OUTCOMES: &str = include_str!("../fixtures/mutants/outcomes.json");

    /// The sole mutant in the root-package workspace's hidden member.
    const MEMBER_MUTANT: &str = "member/src/lib.rs:5:5: replace witness -> u8 with 0";

    /// Runs one scrubbed `cargo mutants --list --json` in the workspace
    /// copy with the given extra arguments.
    fn list(fixture: &Workspace, extra: &[&str]) -> Vec<Mutant> {
        let mut command = fixture.cargo(STABLE_TOOLCHAIN);
        command.args(["mutants", "--list", "--json"]).args(extra);
        let output = command.output().expect("the tool must spawn");
        assert!(
            output.status.success(),
            "the listing must exit zero: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).expect("the listing must be UTF-8");
        parse_list(&stdout).expect("the real listing must match the proven schema")
    }

    /// Runs one scrubbed `cargo mutants` execution against the alpha
    /// package with the nextest test tool, an explicit timeout budget, an
    /// invocation-owned output directory, and the given selection and
    /// forwarded-filter arguments, returning the exit code and outcomes.
    fn run_mutants(
        fixture: &Workspace,
        output_dir: &Path,
        package: &str,
        selection: &[&str],
        forwarded_filterset: &str,
    ) -> (i32, Outcomes) {
        let mut command = fixture.cargo(STABLE_TOOLCHAIN);
        command
            .args([
                "mutants",
                "--no-config",
                "--package",
                package,
                "--test-tool",
                "nextest",
                "--timeout",
                "10",
                "--output",
            ])
            .arg(output_dir)
            .args(selection)
            .args(["--", "-E", forwarded_filterset]);
        let output = command.output().expect("the tool must spawn");
        let code = output
            .status
            .code()
            .expect("the tool must exit with a code");
        let outcomes_path = output_dir.join("mutants.out/outcomes.json");
        let json = fs::read_to_string(outcomes_path).expect("the outcome document must exist");
        let outcomes =
            parse_outcomes(&json).expect("the real outcome document must match the proven schema");
        (code, outcomes)
    }

    /// The verdicts of the non-baseline outcomes, in document order.
    fn mutant_verdicts(outcomes: &Outcomes) -> Vec<(String, Summary)> {
        outcomes
            .outcomes
            .iter()
            .filter_map(|outcome| match &outcome.scenario {
                Scenario::Baseline => None,
                Scenario::Mutant(mutant) => Some((mutant.name.clone(), outcome.summary)),
            })
            .collect()
    }

    mod parse_list {
        use super::{LIST, MEMBER_MUTANT, Workspace, exact_selection_regex, list, parse_list};
        use crate::mutants::Error;

        #[test]
        fn parses_the_captured_listing_with_structured_attribution() {
            let mutants = parse_list(LIST).expect("the capture must parse");
            assert_eq!(mutants.len(), 20);
            let double_until: Vec<_> = mutants
                .iter()
                .filter(|mutant| {
                    mutant.package == "alpha" && mutant.function.function_name == "double_until"
                })
                .collect();
            assert_eq!(double_until.len(), 7);
            for mutant in &double_until {
                assert_eq!(mutant.file, "alpha/src/lib.rs");
                assert!(
                    mutant.function.span.contains(&mutant.span),
                    "every mutation span must sit inside its owning function span"
                );
            }
        }

        #[test]
        fn distinguishes_same_named_functions_by_package_and_file() {
            let mutants = parse_list(LIST).expect("the capture must parse");
            let describes: Vec<(&str, &str)> = mutants
                .iter()
                .filter(|mutant| mutant.function.function_name == "describe")
                .map(|mutant| (mutant.package.as_str(), mutant.file.as_str()))
                .collect();
            assert!(describes.contains(&("alpha", "alpha/src/lib.rs")));
            assert!(describes.contains(&("beta", "beta/src/lib.rs")));
        }

        #[test]
        fn rejects_a_document_outside_the_schema() {
            assert!(
                matches!(parse_list("[{\"name\":1}]"), Err(Error::Parse { .. })),
                "a document without the proven fields must fail parsing"
            );
        }

        #[test]
        fn parses_the_real_tool_listing() {
            let fixture = Workspace::materialize().expect("the fixture workspace must materialize");
            let mutants = list(&fixture, &[]);
            assert_eq!(mutants.len(), 20, "the fixture workspace plans 20 mutants");
            let unviable_candidate = mutants
                .iter()
                .find(|mutant| mutant.function.function_name == "issue_token")
                .expect("the non-Default token function must plan a mutant");
            assert_eq!(unviable_candidate.replacement, "Default::default()");
        }

        #[test]
        fn root_default_members_hide_the_member() {
            let fixture = Workspace::materialize_member_workspace()
                .expect("the member workspace must materialize");

            let mutants = list(&fixture, &["--no-config"]);

            assert_eq!(mutants, Vec::new());
        }

        #[test]
        fn workspace_listing_reaches_the_member() {
            let fixture = Workspace::materialize_member_workspace()
                .expect("the member workspace must materialize");

            let mutants = list(&fixture, &["--no-config", "--workspace"]);
            let identities = mutants
                .iter()
                .map(|mutant| {
                    (
                        mutant.package.as_str(),
                        mutant.file.as_str(),
                        mutant.function.function_name.as_str(),
                        mutant.name.as_str(),
                        mutant.replacement.as_str(),
                    )
                })
                .collect::<Vec<_>>();

            assert_eq!(
                identities,
                [("member", "member/src/lib.rs", "witness", MEMBER_MUTANT, "0")]
            );
            assert!(
                mutants
                    .iter()
                    .all(|mutant| mutant.function.function_name != "values"),
                "the real complete listing must prove the iterator method generated no mutant"
            );
        }

        #[test]
        fn package_relisting_reaches_the_member() {
            let fixture = Workspace::materialize_member_workspace()
                .expect("the member workspace must materialize");
            let regex =
                exact_selection_regex(&[MEMBER_MUTANT]).expect("the member selection must render");

            let mutants = list(
                &fixture,
                &[
                    "--no-config",
                    "--package",
                    "member",
                    "--file",
                    "member/src/lib.rs",
                    "--re",
                    &regex,
                ],
            );
            let names = mutants
                .iter()
                .map(|mutant| mutant.name.as_str())
                .collect::<Vec<_>>();

            assert_eq!(names, [MEMBER_MUTANT]);
        }
    }

    mod exact_selection_regex {
        use super::{Workspace, exact_selection_regex, list};
        use crate::mutants::Error;

        #[test]
        fn escapes_every_reserved_character_through_the_public_projection() {
            for character in [
                '\\', '.', '+', '*', '?', '(', ')', '|', '[', ']', '{', '}', '^', '$', '#', '&',
                '-', '~',
            ] {
                let name = format!("x{character}y");
                assert_eq!(
                    exact_selection_regex(&[name.as_str()]).expect("one name must render"),
                    format!("^(?:x\\{character}y)$")
                );
            }
            let literal = "<\u{3bb}>\n";
            assert_eq!(
                exact_selection_regex(&[literal]).expect("one name must render"),
                format!("^(?:{literal})$")
            );
            assert_eq!(
                exact_selection_regex(&[""]).expect("one empty name must render"),
                "^(?:)$"
            );
        }

        #[test]
        fn anchors_the_alternation_and_escapes_only_metacharacters() {
            let regex = exact_selection_regex(&["a/b.rs:1:2: replace * with -> in f"])
                .expect("one name must render");
            assert_eq!(regex, "^(?:a/b\\.rs:1:2: replace \\* with \\-> in f)$");
        }

        #[test]
        fn rejects_an_empty_selection() {
            assert!(
                matches!(exact_selection_regex(&[]), Err(Error::EmptySelection)),
                "an exact selection requires at least one mutant name"
            );
        }

        #[test]
        fn a_second_listing_proves_the_projection_exact_in_the_real_tool() {
            let fixture = Workspace::materialize().expect("the fixture workspace must materialize");
            let all = list(&fixture, &[]);
            let intended: Vec<&str> = all
                .iter()
                .filter(|mutant| {
                    mutant.package == "alpha" && mutant.function.function_name == "double_until"
                })
                .map(|mutant| mutant.name.as_str())
                .collect();
            assert_eq!(intended.len(), 7);
            let regex = exact_selection_regex(&intended).expect("the candidate names must render");
            let selected = list(&fixture, &["--re", &regex]);
            let mut selected_names: Vec<&str> =
                selected.iter().map(|mutant| mutant.name.as_str()).collect();
            let mut intended_sorted = intended.clone();
            selected_names.sort_unstable();
            intended_sorted.sort_unstable();
            assert_eq!(
                selected_names, intended_sorted,
                "the projected regex must select exactly the intended candidates"
            );
        }
    }

    mod parse_outcomes {
        use super::{OUTCOMES, Summary, mutant_verdicts, parse_outcomes};
        use crate::mutants::Error;

        #[test]
        fn parses_the_captured_outcome_document() {
            let outcomes = parse_outcomes(OUTCOMES).expect("the capture must parse");
            assert_eq!(outcomes.cargo_mutants_version, "27.1.0");
            assert_eq!(outcomes.total_mutants, 15);
            assert_eq!(
                (
                    outcomes.caught,
                    outcomes.missed,
                    outcomes.unviable,
                    outcomes.timeout,
                ),
                (9, 4, 1, 1),
                "the alpha run must produce all four mutant verdict states"
            );
        }

        #[test]
        fn attributes_each_proven_state_to_its_deliberate_fixture() {
            let outcomes = parse_outcomes(OUTCOMES).expect("the capture must parse");
            let verdicts = mutant_verdicts(&outcomes);
            let verdict_of = |needle: &str| {
                verdicts
                    .iter()
                    .find(|(name, _)| name.contains(needle))
                    .map(|&(_, summary)| summary)
                    .expect("the deliberate fixture mutant must be present")
            };
            assert_eq!(
                verdict_of("replace issue_token -> Token with Default::default()"),
                Summary::Unviable,
                "a replacement needing a missing Default impl cannot compile"
            );
            assert_eq!(
                verdict_of("replace * with / in double_until"),
                Summary::Timeout,
                "the division mutant loops forever and must hit the explicit budget"
            );
            assert_eq!(
                verdict_of("replace > with >= in is_large"),
                Summary::MissedMutant,
                "the deliberate boundary gap must survive"
            );
            assert_eq!(
                verdict_of("replace describe -> &'static str with \"\""),
                Summary::CaughtMutant
            );
        }

        #[test]
        fn rejects_an_unproven_summary_verdict() {
            let doctored = OUTCOMES.replace("\"MissedMutant\"", "\"Quarantined\"");
            assert!(
                matches!(parse_outcomes(&doctored), Err(Error::Parse { .. })),
                "an unproven summary verdict must fail parsing"
            );
        }
    }

    mod account {
        use super::{LIST, OUTCOMES, Summary, account, parse_list, parse_outcomes};
        use crate::mutants::{Outcome, Scenario};

        #[test]
        fn rejects_duplicate_outcomes_instead_of_overwriting_a_verdict() {
            let planned: Vec<_> = parse_list(LIST)
                .expect("the capture must parse")
                .into_iter()
                .filter(|mutant| mutant.package == "alpha")
                .collect();
            let mut outcomes = parse_outcomes(OUTCOMES).expect("the capture must parse");
            let first = planned.first().expect("the capture plans mutants");
            outcomes.outcomes.push(Outcome {
                scenario: Scenario::Mutant(first.clone()),
                summary: Summary::CaughtMutant,
            });
            let failure =
                account(&planned, &outcomes).expect_err("a second outcome for one name must fail");
            assert_eq!(
                failure.to_string(),
                format!(
                    "mutant accounting failed: mutant {:?} has more than one outcome",
                    first.name
                )
            );
        }

        #[test]
        fn maps_every_planned_alpha_mutant_to_exactly_one_verdict() {
            let planned: Vec<_> = parse_list(LIST)
                .expect("the capture must parse")
                .into_iter()
                .filter(|mutant| mutant.package == "alpha")
                .collect();
            let outcomes = parse_outcomes(OUTCOMES).expect("the capture must parse");
            let verdicts = account(&planned, &outcomes).expect("every planned mutant must account");
            assert_eq!(verdicts.len(), 15);
            assert_eq!(
                verdicts
                    .values()
                    .filter(|&&summary| summary == Summary::CaughtMutant)
                    .count(),
                9
            );
        }

        #[test]
        fn fails_when_a_planned_mutant_has_no_outcome() {
            let planned = parse_list(LIST).expect("the capture must parse");
            let outcomes = parse_outcomes(OUTCOMES).expect("the capture must parse");
            assert!(
                account(&planned, &outcomes).is_err(),
                "beta mutants have no outcome in the alpha run and must not vanish"
            );
        }

        #[test]
        fn fails_when_an_outcome_is_unplanned() {
            let planned: Vec<_> = parse_list(LIST)
                .expect("the capture must parse")
                .into_iter()
                .filter(|mutant| mutant.package == "alpha" && mutant.genre == "BinaryOperator")
                .collect();
            let outcomes = parse_outcomes(OUTCOMES).expect("the capture must parse");
            assert!(
                account(&planned, &outcomes).is_err(),
                "outcomes outside the planned set must not be silently accepted"
            );
        }
    }

    mod run_mutants {
        use super::{
            CAUGHT_EXIT_CODE, MISSED_EXIT_CODE, Summary, Workspace, account, list, mutant_verdicts,
            owned_dir, run_mutants,
        };

        #[test]
        fn forwarded_filters_and_the_budget_produce_the_four_accounted_states() {
            let fixture = Workspace::materialize().expect("the fixture workspace must materialize");
            let planned = list(&fixture, &["--package", "alpha"]);
            assert_eq!(planned.len(), 15);
            let output_dir = owned_dir("mutants-out").expect("the output dir must create");
            let (code, outcomes) = run_mutants(
                &fixture,
                output_dir.path(),
                "alpha",
                &[],
                "package(=alpha) & test(/^tests::/)",
            );
            assert_ne!(
                code, CAUGHT_EXIT_CODE,
                "missed and timed-out mutants must not exit zero"
            );
            let verdicts = account(&planned, &outcomes).expect("every planned mutant must account");
            let count = |wanted: Summary| {
                verdicts
                    .values()
                    .filter(|&&summary| summary == wanted)
                    .count()
            };
            assert_eq!(count(Summary::CaughtMutant), 9);
            assert_eq!(count(Summary::MissedMutant), 4);
            assert_eq!(count(Summary::Unviable), 1);
            assert_eq!(count(Summary::Timeout), 1);
            assert!(
                !fixture.path().join("mutants.out").exists(),
                "--output must keep every report artifact outside the source tree"
            );
        }

        #[test]
        fn the_forwarded_filter_alone_flips_a_mutant_between_missed_and_caught() {
            let fixture = Workspace::materialize().expect("the fixture workspace must materialize");
            let all = list(&fixture, &[]);
            let target = all
                .iter()
                .find(|mutant| mutant.name.ends_with("replace > with < in is_large"))
                .expect("the helper mutant must be planned");
            let regex = super::exact_selection_regex(&[target.name.as_str()])
                .expect("one candidate must render");

            let excluded_dir = owned_dir("mutants-excluded").expect("the output dir must create");
            let (excluded_code, excluded) = run_mutants(
                &fixture,
                excluded_dir.path(),
                "alpha",
                &["--re", &regex],
                "package(=alpha) & test(=tests::issue_token::preserves_value)",
            );
            assert_eq!(
                excluded_code, MISSED_EXIT_CODE,
                "a missed mutant exits with code 2"
            );
            assert_eq!(
                mutant_verdicts(&excluded),
                vec![(target.name.clone(), Summary::MissedMutant)],
                "without its killing test the mutant must survive"
            );

            let included_dir = owned_dir("mutants-included").expect("the output dir must create");
            let (included_code, included) = run_mutants(
                &fixture,
                included_dir.path(),
                "alpha",
                &["--re", &regex],
                "package(=alpha) & test(=tests::describe::one_is_small)",
            );
            assert_eq!(
                included_code, CAUGHT_EXIT_CODE,
                "a fully caught run exits zero"
            );
            assert_eq!(
                mutant_verdicts(&included),
                vec![(target.name.clone(), Summary::CaughtMutant)],
                "with its killing test forwarded the same mutant must be caught"
            );
        }

        #[test]
        fn package_execution_reaches_the_member() {
            let fixture = Workspace::materialize_member_workspace()
                .expect("the member workspace must materialize");
            let output_dir = owned_dir("mutants-member-output")
                .expect("the member output directory must create");
            let regex = super::exact_selection_regex(&[super::MEMBER_MUTANT])
                .expect("the member selection must render");

            let (code, outcomes) = run_mutants(
                &fixture,
                output_dir.path(),
                "member",
                &["--file", "member/src/lib.rs", "--re", &regex],
                "package(=member) & test(=tests::witness::returns_one)",
            );
            let verdicts = mutant_verdicts(&outcomes);

            assert_eq!(code, CAUGHT_EXIT_CODE);
            assert_eq!(
                verdicts,
                [(super::MEMBER_MUTANT.to_owned(), Summary::CaughtMutant)]
            );
        }
    }
}

#[cfg(test)]
/// Mutants projection property tests: bounded-exhaustive sweeps over
/// the name alphabet, grouped by contract function.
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
    mod parse_outcomes {
        use crate::mutants::{Scenario, Summary, parse_list, parse_outcomes};
        use core::error::Error as _;
        use proptest::prelude::*;
        use proptest::{collection, sample};
        use serde_json::{Value, json};

        proptest! {
            #[test]
            fn preserves_generated_scenarios_summaries_and_metadata(
                states in collection::vec((any::<bool>(), sample::select(vec![
                    (Summary::Success, "Success"),
                    (Summary::CaughtMutant, "CaughtMutant"),
                    (Summary::MissedMutant, "MissedMutant"),
                    (Summary::Timeout, "Timeout"),
                    (Summary::Unviable, "Unviable"),
                ])), 0..12),
                counts in any::<[u64; 5]>(),
                version in ".{0,24}",
                name in ".{0,24}",
            ) {
                let listing = include_str!("../fixtures/mutants/list.json");
                let mut template = parse_list(listing).expect("the capture must parse")
                    .into_iter().next().expect("the capture contains mutants");
                template.name.clone_from(&name);
                let mut mutant_document = serde_json::from_str::<Vec<Value>>(listing)
                    .expect("the captured JSON must parse").into_iter().next()
                    .expect("the capture contains mutants");
                let _previous = mutant_document.as_object_mut().expect("a mutant is an object")
                    .insert("name".to_owned(), Value::from(name))
                    .expect("the captured mutant has a name");
                let records: Vec<_> = states.iter().map(|&(baseline, (_summary, wire))| {
                    let scenario = if baseline {
                        Value::from("Baseline")
                    } else {
                        json!({"Mutant": mutant_document})
                    };
                    json!({"scenario": scenario, "summary": wire})
                }).collect();
                let [total, missed, caught, timeout, unviable] = counts;
                let document = json!({
                    "outcomes": records,
                    "total_mutants": total,
                    "missed": missed,
                    "caught": caught,
                    "timeout": timeout,
                    "unviable": unviable,
                    "cargo_mutants_version": version,
                }).to_string();
                let parsed = parse_outcomes(&document).expect("the complete schema must parse");
                prop_assert_eq!(
                    (parsed.total_mutants, parsed.missed, parsed.caught, parsed.timeout,
                        parsed.unviable, parsed.cargo_mutants_version),
                    (total, missed, caught, timeout, unviable, version)
                );
                let expected: Vec<_> = states.iter().map(|&(baseline, (summary, _wire))| {
                    let scenario = if baseline {
                        Scenario::Baseline
                    } else {
                        Scenario::Mutant(template.clone())
                    };
                    (scenario, summary)
                }).collect();
                let actual: Vec<_> = parsed.outcomes.into_iter()
                    .map(|outcome| (outcome.scenario, outcome.summary)).collect();
                prop_assert_eq!(actual, expected);
            }

            #[test]
            fn retains_schema_errors_for_unknown_summaries_and_missing_fields(
                suffix in "[a-z]{0,16}",
            ) {
                let zero: u64 = 0;
                let unknown = json!({
                    "outcomes": [{"scenario": "Baseline", "summary": format!("Unproven{suffix}")}],
                    "total_mutants": zero, "missed": zero, "caught": zero,
                    "timeout": zero, "unviable": zero,
                    "cargo_mutants_version": "27.1.0",
                }).to_string();
                let incomplete = json!({"cargo_mutants_version": suffix}).to_string();
                for document in [unknown, incomplete] {
                    let failure = parse_outcomes(&document).expect_err("the schema is invalid");
                    let source = failure.source().expect("the JSON cause must be retained")
                        .downcast_ref::<serde_json::Error>()
                        .expect("the cause must retain its JSON error type");
                    prop_assert!(source.is_data());
                }
            }
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "serde_json's test-only json macro unwraps infallible primitive serialization"
    )]
    mod parse_list {
        use crate::mutants::{Function, Mutant, Position, Span, parse_list};
        use core::error::Error as _;
        use proptest::collection;
        use proptest::prelude::*;
        use serde_json::json;

        proptest! {
            #[test]
            fn preserves_every_generated_listing_field(
                names in collection::vec(".{0,16}", 0..12),
                package in ".{0,16}",
                file in ".{0,16}",
                function_name in ".{0,16}",
                return_type in ".{0,16}",
                replacement in ".{0,16}",
                genre in ".{0,16}",
                positions in any::<[u64; 8]>(),
            ) {
                let [function_start_line, function_start_column, function_end_line,
                    function_end_column, start_line, start_column, end_line, end_column] = positions;
                let documents: Vec<_> = names.iter().map(|name| json!({
                    "name": name,
                    "package": package,
                    "file": file,
                    "function": {
                        "function_name": function_name,
                        "return_type": return_type,
                        "span": {
                            "start": {"line": function_start_line, "column": function_start_column},
                            "end": {"line": function_end_line, "column": function_end_column},
                        },
                    },
                    "span": {
                        "start": {"line": start_line, "column": start_column},
                        "end": {"line": end_line, "column": end_column},
                    },
                    "replacement": replacement,
                    "genre": genre,
                })).collect();
                let document = serde_json::to_string(&documents)
                    .expect("generated JSON values must serialize");
                let expected: Vec<_> = names.into_iter().map(|name| Mutant {
                    name,
                    package: package.clone(),
                    file: file.clone(),
                    function: Function {
                        function_name: function_name.clone(),
                        return_type: return_type.clone(),
                        span: Span {
                            start: Position { line: function_start_line, column: function_start_column },
                            end: Position { line: function_end_line, column: function_end_column },
                        },
                    },
                    span: Span {
                        start: Position { line: start_line, column: start_column },
                        end: Position { line: end_line, column: end_column },
                    },
                    replacement: replacement.clone(),
                    genre: genre.clone(),
                }).collect();
                prop_assert_eq!(
                    parse_list(&document).expect("the complete listing schema must parse"),
                    expected
                );
            }

            #[test]
            fn retains_schema_errors_for_generated_incomplete_records(name in ".{0,32}") {
                let document = json!([{"name": name}]).to_string();
                let failure = parse_list(&document).expect_err("required fields are absent");
                let source = failure.source().expect("the JSON cause must be retained")
                    .downcast_ref::<serde_json::Error>()
                    .expect("the cause must retain its JSON error type");
                prop_assert!(source.is_data());
            }
        }
    }

    mod account {
        use crate::mutants::{Mutant, Outcome, Outcomes, Scenario, Summary, account, parse_list};
        use proptest::collection;
        use proptest::prelude::*;
        use std::collections::BTreeMap;

        fn document(planned: &[Mutant], summaries: &[Summary]) -> Outcomes {
            let count = |summary| {
                u64::try_from(
                    summaries
                        .iter()
                        .filter(|&&actual| actual == summary)
                        .count(),
                )
                .expect("the fixture count fits u64")
            };
            let mut outcomes = vec![Outcome {
                scenario: Scenario::Baseline,
                summary: Summary::Success,
            }];
            outcomes.extend(
                planned
                    .iter()
                    .zip(summaries)
                    .map(|(mutant, &summary)| Outcome {
                        scenario: Scenario::Mutant(mutant.clone()),
                        summary,
                    }),
            );
            Outcomes {
                outcomes,
                total_mutants: u64::try_from(planned.len()).expect("the fixture count fits u64"),
                missed: count(Summary::MissedMutant),
                caught: count(Summary::CaughtMutant),
                timeout: count(Summary::Timeout),
                unviable: count(Summary::Unviable),
                cargo_mutants_version: "27.1.0".to_owned(),
            }
        }

        proptest! {
            #[test]
            fn accounts_generated_names_and_rejects_invalid_inventories(
                prefix in "[a-z|.]{0,12}",
                summaries in collection::vec(prop_oneof![
                    Just(Summary::CaughtMutant),
                    Just(Summary::MissedMutant),
                    Just(Summary::Timeout),
                    Just(Summary::Unviable),
                ], 1..12),
            ) {
                let template = parse_list(include_str!("../fixtures/mutants/list.json"))
                    .expect("the captured listing must parse")
                    .into_iter().next().expect("the capture contains mutants");
                let planned: Vec<_> = summaries.iter().enumerate().map(|(index, _summary)| {
                    let mut mutant = template.clone();
                    mutant.name = format!("{prefix}-{index}");
                    mutant
                }).collect();
                let expected: BTreeMap<_, _> = planned.iter().zip(&summaries)
                    .map(|(mutant, &summary)| (mutant.name.clone(), summary)).collect();
                prop_assert_eq!(
                    account(&planned, &document(&planned, &summaries))
                        .expect("every planned name has exactly one outcome"),
                    expected
                );
                prop_assert_eq!(
                    account(&[], &document(&[], &[])).expect("the baseline is not a mutant"),
                    BTreeMap::new()
                );

                let mut missing = document(&planned, &summaries);
                let _removed = missing.outcomes.pop().expect("the generated inventory is nonempty");
                let last = planned.last().expect("the generated plan is nonempty");
                prop_assert_eq!(
                    account(&planned, &missing).expect_err("a missing outcome must fail").to_string(),
                    format!("mutant accounting failed: planned mutant {:?} has no outcome", last.name)
                );

                let first = planned.first().expect("the generated plan is nonempty");
                let mut duplicate = document(&planned, &summaries);
                duplicate.outcomes.push(Outcome {
                    scenario: Scenario::Mutant(first.clone()),
                    summary: Summary::CaughtMutant,
                });
                prop_assert_eq!(
                    account(&planned, &duplicate).expect_err("a duplicate outcome must fail").to_string(),
                    format!("mutant accounting failed: mutant {:?} has more than one outcome", first.name)
                );

                let mut extra_mutant = template;
                extra_mutant.name = format!("{prefix}-unplanned");
                let mut extra = document(&planned, &summaries);
                extra.outcomes.push(Outcome {
                    scenario: Scenario::Mutant(extra_mutant),
                    summary: Summary::CaughtMutant,
                });
                let extra_count = planned.len().checked_add(1).expect("the bounded count fits usize");
                prop_assert_eq!(
                    account(&planned, &extra).expect_err("an unplanned outcome must fail").to_string(),
                    format!("mutant accounting failed: {extra_count} outcomes for {} planned mutants", planned.len())
                );
            }
        }
    }

    mod span {
        mod contains {
            use crate::mutants::{Position, Span};
            use proptest::prelude::*;

            fn span(start: (u64, u64), end: (u64, u64)) -> Span {
                Span {
                    start: Position {
                        line: start.0,
                        column: start.1,
                    },
                    end: Position {
                        line: end.0,
                        column: end.1,
                    },
                }
            }

            proptest! {
                #[test]
                fn checks_both_generated_endpoint_bounds(
                    outer_start in any::<(u64, u64)>(),
                    outer_end in any::<(u64, u64)>(),
                    inner_start in any::<(u64, u64)>(),
                    inner_end in any::<(u64, u64)>(),
                ) {
                    let outer = span(outer_start, outer_end);
                    let inner = span(inner_start, inner_end);
                    prop_assert_eq!(
                        outer.contains(&inner),
                        outer_start <= inner_start && inner_end <= outer_end
                    );
                    prop_assert!(outer.contains(&outer));
                }
            }
        }
    }

    mod position {
        mod at_or_before {
            use crate::mutants::Position;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn matches_lexicographic_order_for_generated_coordinates(
                    left_line in any::<u64>(),
                    right_line in any::<u64>(),
                    left_column in any::<u64>(),
                    right_column in any::<u64>(),
                ) {
                    let left = Position { line: left_line, column: left_column };
                    let right = Position { line: right_line, column: right_column };
                    prop_assert_eq!(
                        left.at_or_before(&right),
                        (left_line, left_column) <= (right_line, right_column)
                    );
                    prop_assert!(left.at_or_before(&left));
                    let same_line = Position { line: left_line, column: right_column };
                    prop_assert_eq!(left.at_or_before(&same_line), left_column <= right_column);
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
                    use crate::mutants::Error;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn preserves_generated_failure_details(
                            text in "[a-z]{0,32}",
                            detail in ".{0,32}",
                        ) {
                            let document = format!("\"{text}\"");
                            let source = serde_json::from_str::<bool>(&document)
                                .expect_err("a JSON string cannot deserialize as a boolean");
                            let expected = format!(
                                "mutants output did not match the proven schema: {source}"
                            );
                            prop_assert_eq!(Error::Parse { source }.to_string(), expected);
                            prop_assert_eq!(
                                Error::EmptySelection.to_string(),
                                "an exact mutant selection requires at least one name"
                            );
                            let accounting_message = format!("mutant accounting failed: {detail}");
                            prop_assert_eq!(Error::Unaccounted { detail }.to_string(), accounting_message);
                        }
                    }
                }
            }
        }

        mod error {
            mod error {
                mod source {
                    use crate::mutants::Error;
                    use core::error::Error as _;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn preserves_generated_parse_causes(detail in "[a-z]{0,32}") {
                            let document = format!("\"{detail}\"");
                            let expected = serde_json::from_str::<bool>(&document)
                                .expect_err("a JSON string cannot deserialize as a boolean");
                            let message = expected.to_string();
                            let failure = Error::Parse { source: expected };
                            let actual = failure.source().expect("the parse cause must exist")
                                .downcast_ref::<serde_json::Error>()
                                .expect("the cause must retain its JSON error type");
                            prop_assert_eq!(actual.to_string(), message);
                        }

                        #[test]
                        fn generated_accounting_details_never_create_a_cause(
                            detail in ".{0,32}",
                        ) {
                            for failure in [Error::EmptySelection, Error::Unaccounted { detail }] {
                                prop_assert!(failure.source().is_none());
                            }
                        }
                    }
                }
            }
        }
    }

    use super::exact_selection_regex;

    /// The metacharacters the projection must escape; every other ASCII
    /// character must stay literal because the tool's engine reads
    /// unnecessary escapes such as `\<` as assertions, not literals.
    const META: [char; 18] = [
        '\\', '.', '+', '*', '?', '(', ')', '|', '[', ']', '{', '}', '^', '$', '#', '&', '-', '~',
    ];

    mod exact_selection_regex {
        use super::{META, exact_selection_regex};
        use crate::mutants::Error;
        use proptest::prelude::*;
        use proptest::{collection, sample};

        proptest! {
            #[test]
            fn projects_generated_name_lists_or_refuses_empty_selections(
                names in collection::vec("[a-z]{0,16}", 0..16),
            ) {
                let references: Vec<_> = names.iter().map(String::as_str).collect();
                if names.is_empty() {
                    prop_assert!(
                        matches!(exact_selection_regex(&references), Err(Error::EmptySelection)),
                        "an empty selection must fail with its exact error"
                    );
                } else {
                    prop_assert_eq!(
                        exact_selection_regex(&references).expect("a nonempty selection must render"),
                        format!("^(?:{})$", names.join("|"))
                    );
                }
            }

            #[test]
            fn preserves_generated_mixed_literal_and_reserved_fragments(
                fragments in collection::vec(sample::select(vec![
                    ("\\", "\\\\"), (".", "\\."), ("+", "\\+"), ("*", "\\*"),
                    ("?", "\\?"), ("(", "\\("), (")", "\\)"), ("|", "\\|"),
                    ("[", "\\["), ("]", "\\]"), ("{", "\\{"), ("}", "\\}"),
                    ("^", "\\^"), ("$", "\\$"), ("#", "\\#"), ("&", "\\&"),
                    ("-", "\\-"), ("~", "\\~"), ("<", "<"), (">", ">"),
                    ("\u{3bb}", "\u{3bb}"), ("\n", "\n"), ("a", "a"),
                ]), 0..32),
            ) {
                let name: String = fragments.iter().map(|&(literal, _encoded)| literal).collect();
                let encoded: String = fragments.iter().map(|&(_literal, encoded)| encoded).collect();
                prop_assert_eq!(
                    exact_selection_regex(&[name.as_str()]).expect("one name must render"),
                    format!("^(?:{encoded})$")
                );
            }
        }

        #[test]
        fn every_metacharacter_is_backslash_escaped() {
            for character in META {
                let name = format!("m{character}");
                let regex = exact_selection_regex(&[name.as_str()])
                    .expect("every one-name selection must render");
                assert_eq!(regex, format!("^(?:m\\{character})$"));
            }
        }

        #[test]
        fn every_other_ascii_character_stays_literal() {
            for code in u8::MIN..=127 {
                let character = char::from(code);
                if META.contains(&character) {
                    continue;
                }
                let name = format!("m{character}");
                let regex = exact_selection_regex(&[name.as_str()])
                    .expect("every one-name selection must render");
                assert_eq!(regex, format!("^(?:m{character})$"));
            }
        }

        #[test]
        fn unescaped_alternations_always_equal_the_name_count() {
            let names = ["a|b", "c.d", "e*f", "plain"];
            for size in 1..=names.len() {
                let selection = names.get(..size).expect("the slice bound is in range");
                let regex = exact_selection_regex(selection).expect("every selection must render");
                let unescaped_pipes = regex
                    .as_bytes()
                    .windows(2)
                    .filter(|pair| matches!(pair, &&[prev, b'|'] if prev != b'\\'))
                    .count();
                let separators = size.checked_sub(1).expect("the size is at least one");
                assert_eq!(unescaped_pipes, separators);
            }
        }
    }
}
