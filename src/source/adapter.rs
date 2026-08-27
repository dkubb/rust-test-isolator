//! The historical Rust source adapter proof (PLAN Stage 0.4 verdict).
//!
//! Production changed-function discovery lives in [`crate::discover`]. This
//! test-only module retains the original executable proof and its verdict:
//! `syn` with span locations plus the validated Kleene configuration evaluator
//! is sufficient for the supported matrix (ARCHITECTURE Section 15, blocker
//! 2). The probe showed exact owned byte spans for every supported function
//! shape, stable module and owner identity, and complete
//! active/inactive/unknown outcomes, so no compiler-derived source
//! map is required for the default mode.
//!
//! The adapter refuses, never guesses, for every enumerated
//! unsupported construct: macro definitions, invocations, and their
//! expansion-only items; module-level production items (constants,
//! statics, type aliases, struct/enum/union definitions, trait
//! definitions including default method bodies, trait aliases,
//! imports, extern crates, foreign modules, inner attributes, and
//! out-of-file module declarations); impl blocks with non-path self
//! types or negative polarity; owners distinguished only by generic
//! arguments; configuration predicates outside name, `key = "value"`,
//! `all`, `any`, and `not` (for example `version`, `accessible`, and
//! `sanitize`); atoms outside the built-in universe, including every
//! custom build-script configuration; inactive and unknown functions;
//! and historical identities that delete, move without expressible
//! rename, or match ambiguously.
//!
//! Same-named methods are disambiguated by owner-qualified identity
//! (blocker 4); a selected identity that still matches more than one
//! not-provably-excluded function refuses. A generic function has one
//! owned span, and every verification claim about it is a
//! source-level claim over the union of instantiations its tests
//! exercise; no per-monomorphization claim is exposed (blocker 8).

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible discovery is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the discovery pipeline from request to selection"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "the adapter factors one helper per discovery concern for readability"
)]

use crate::source::config::{Activity, Configuration};
use crate::source::index::{self, Entry, Function, Identity, Index};
use crate::source::intersect::selects;
use crate::source::mapping::{Outcome, Rename, map_function};
use core::error;
use core::fmt;
use core::ops::Range;

/// One selected change: both source sides, their changed byte
/// ranges, and the Git-reported renames relating them.
#[expect(
    clippy::exhaustive_structs,
    reason = "the request shape is closed by ARCHITECTURE Section 7: a new input must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change<'text> {
    /// The historical file contents.
    pub before: &'text str,
    /// The current file contents.
    pub after: &'text str,
    /// Changed byte ranges in the historical contents.
    pub before_hunks: Vec<Range<usize>>,
    /// Changed byte ranges in the current contents.
    pub after_hunks: Vec<Range<usize>>,
    /// Git-reported module-path renames from historical to current.
    pub renames: Vec<Rename>,
}

/// The explicit discovery result of one change.
#[expect(
    clippy::exhaustive_enums,
    reason = "the selection set is closed by ARCHITECTURE Section 7.3: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// Every changed range was explicitly ignorable, so no function
    /// verification is performed (the IDEA `empty_selection` outcome).
    Empty,
    /// The deduplicated target identities in discovery order.
    Targets(Vec<Identity>),
}

/// One typed discovery refusal.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the refusal set is closed by this module's contract: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A source side did not index.
    Index {
        /// The underlying indexing failure.
        source: index::Error,
    },
    /// A hunk touches an enumerated unsupported construct.
    Unsupported {
        /// The construct's rendered description.
        description: String,
        /// The construct's byte span on its side of the change.
        span: Range<usize>,
    },
    /// A hunk touches a function whose gates prove it not compiled.
    Inactive {
        /// The function's owner-qualified projection.
        qualified: String,
    },
    /// A hunk touches a function whose gates cannot be decided.
    Unknown {
        /// The function's owner-qualified projection.
        qualified: String,
    },
    /// A selected identity matches more than one not-provably-
    /// excluded function, so the owner-qualified convention cannot
    /// name it uniquely.
    Ambiguous {
        /// The colliding owner-qualified projection.
        qualified: String,
    },
    /// A changed historical function has no current target.
    Deleted {
        /// The deleted function's owner-qualified projection.
        qualified: String,
    },
    /// A changed historical function matches candidates that identity
    /// cannot select uniquely.
    Unmapped {
        /// The historical owner-qualified projection.
        qualified: String,
        /// Every candidate's owner-qualified projection.
        candidates: Vec<String>,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Index { source } => write!(f, "source side refused to index: {source}"),
            Self::Unsupported { description, span } => write!(
                f,
                "changed bytes {}..{} touch an unsupported construct: {description}",
                span.start, span.end
            ),
            Self::Inactive { qualified } => {
                write!(
                    f,
                    "function {qualified} is inactive under the configuration"
                )
            }
            Self::Unknown { qualified } => write!(
                f,
                "function {qualified} has a configuration gate that cannot be decided"
            ),
            Self::Ambiguous { qualified } => write!(
                f,
                "identity {qualified} matches more than one candidate function"
            ),
            Self::Deleted { qualified } => {
                write!(f, "historical function {qualified} has no current target")
            }
            Self::Unmapped {
                qualified,
                candidates,
            } => write!(
                f,
                "historical function {qualified} maps ambiguously to: {}",
                candidates.join(", ")
            ),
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
            Self::Index { source } => Some(source),
            Self::Unsupported { .. }
            | Self::Inactive { .. }
            | Self::Unknown { .. }
            | Self::Ambiguous { .. }
            | Self::Deleted { .. }
            | Self::Unmapped { .. } => None,
        }
    }
}

impl From<index::Error> for Error {
    #[inline]
    fn from(source: index::Error) -> Self {
        Self::Index { source }
    }
}

/// Discovers the target functions of one change, or refuses.
///
/// Both sides are indexed; every current hunk selects the functions
/// whose owned spans it touches, every historical hunk maps its
/// touched functions into the current index by structured identity,
/// and each selected identity must be active and unique. Hunks
/// touching only test modules or trivia are explicitly ignorable; a
/// change with nothing but ignorable hunks is the empty selection.
///
/// # Errors
///
/// Returns an error when a side does not index or any hunk resolves
/// to an enumerated refusal.
#[inline]
pub fn discover(change: &Change<'_>, configuration: &Configuration) -> Result<Selection, Error> {
    let before = Index::parse(change.before, configuration)?;
    let after = Index::parse(change.after, configuration)?;
    let mut targets: Vec<Identity> = Vec::new();
    for hunk in &change.after_hunks {
        for identity in touched_targets(&after, hunk)? {
            push_unique(&mut targets, identity);
        }
    }
    for hunk in &change.before_hunks {
        for identity in mapped_targets(&before, &after, hunk, &change.renames)? {
            push_unique(&mut targets, identity);
        }
    }
    for identity in &targets {
        require_verifiable(&after, identity)?;
    }
    if targets.is_empty() {
        Ok(Selection::Empty)
    } else {
        Ok(Selection::Targets(targets))
    }
}

/// The identities a current-side hunk selects, or a refusal for a
/// touched unsupported range or undecidable function.
fn touched_targets(after: &Index, hunk: &Range<usize>) -> Result<Vec<Identity>, Error> {
    let mut selected = Vec::new();
    for entry in after.entries() {
        match entry {
            Entry::Function(function) => {
                if selects(&function.span, hunk) {
                    require_active(function)?;
                    selected.push(function.identity.clone());
                }
            }
            Entry::TestModule { .. } => {}
            Entry::ModuleIdentity { span, description }
            | Entry::ModuleLevel { span, description } => {
                if selects(span, hunk) {
                    return Err(Error::Unsupported {
                        description: description.clone(),
                        span: span.clone(),
                    });
                }
            }
            Entry::Macro { span } => {
                if selects(span, hunk) {
                    return Err(Error::Unsupported {
                        description: "macro definition or invocation".to_owned(),
                        span: span.clone(),
                    });
                }
            }
        }
    }
    Ok(selected)
}

/// The current identities a historical-side hunk maps to, or a
/// refusal for unsupported ranges, deletes, and ambiguous moves.
fn mapped_targets(
    before: &Index,
    after: &Index,
    hunk: &Range<usize>,
    renames: &[Rename],
) -> Result<Vec<Identity>, Error> {
    let mut selected = Vec::new();
    for entry in before.entries() {
        match entry {
            Entry::Function(function) => {
                if selects(&function.span, hunk) {
                    match map_function(function, after, renames) {
                        Outcome::Mapped { current, .. } => selected.push(current),
                        Outcome::Deleted { historical } => {
                            return Err(Error::Deleted {
                                qualified: historical.qualified(),
                            });
                        }
                        Outcome::Ambiguous {
                            historical,
                            candidates,
                        } => {
                            return Err(Error::Unmapped {
                                qualified: historical.qualified(),
                                candidates: candidates.iter().map(Identity::qualified).collect(),
                            });
                        }
                    }
                }
            }
            Entry::TestModule { .. } => {}
            Entry::ModuleIdentity { span, description }
            | Entry::ModuleLevel { span, description } => {
                if selects(span, hunk) {
                    return Err(Error::Unsupported {
                        description: description.clone(),
                        span: span.clone(),
                    });
                }
            }
            Entry::Macro { span } => {
                if selects(span, hunk) {
                    return Err(Error::Unsupported {
                        description: "macro definition or invocation".to_owned(),
                        span: span.clone(),
                    });
                }
            }
        }
    }
    Ok(selected)
}

/// Refuses a selected function that is not provably compiled.
fn require_active(function: &Function) -> Result<(), Error> {
    match function.activity {
        Activity::Active => Ok(()),
        Activity::Inactive => Err(Error::Inactive {
            qualified: function.identity.qualified(),
        }),
        Activity::Unknown => Err(Error::Unknown {
            qualified: function.identity.qualified(),
        }),
    }
}

/// Refuses a selected identity that is not uniquely verifiable: more
/// than one not-provably-excluded carrier is ambiguous (blocker 4),
/// and an identity whose sole surviving carrier is undecidable or
/// excluded refuses like the carrier itself.
fn require_verifiable(after: &Index, identity: &Identity) -> Result<(), Error> {
    let carriers: Vec<&Function> = after
        .functions()
        .into_iter()
        .filter(|candidate| candidate.identity == *identity)
        .collect();
    let mut survivors = carriers
        .iter()
        .filter(|candidate| candidate.activity != Activity::Inactive);
    let Some(survivor) = survivors.next() else {
        return Err(Error::Inactive {
            qualified: identity.qualified(),
        });
    };
    if survivors.next().is_some() {
        return Err(Error::Ambiguous {
            qualified: identity.qualified(),
        });
    }
    require_active(survivor)
}

/// Appends an identity unless it is already selected, preserving
/// discovery order.
fn push_unique(targets: &mut Vec<Identity>, identity: Identity) {
    if !targets.contains(&identity) {
        targets.push(identity);
    }
}

#[cfg(test)]
/// Adapter evidence tests: the end-to-end discovery matrix of PLAN
/// Stage 0.4, grouped by contract function. Byte hunks are derived
/// from unique fixture substrings, never hand-counted offsets.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the adapter documents them"
)]
#[expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "fixture offset arithmetic on short constants cannot overflow"
)]
#[expect(
    clippy::panic,
    reason = "let-else destructuring in tests refuses with a panic by design"
)]
mod tests {
    use super::{Change, Selection};
    use crate::source::config::Configuration;
    use core::ops::Range;

    /// A validated unix-like evaluation set.
    fn unix_configuration() -> Configuration {
        Configuration::new(&["unix"], &[("target_os", "linux")], &["default"])
            .expect("the built-in fixture set must validate")
    }

    /// The byte range one unique needle occupies in a fixture text.
    fn range_of(text: &str, needle: &str) -> Range<usize> {
        let start = text.find(needle).expect("the needle must appear");
        assert_eq!(
            text.rfind(needle),
            Some(start),
            "the needle must be unique so the hunk is unambiguous"
        );
        start..start + needle.len()
    }

    /// An unchanged-file change request with the given current hunks.
    fn current_change(text: &str, hunks: Vec<Range<usize>>) -> Change<'_> {
        Change {
            before: text,
            after: text,
            before_hunks: Vec::new(),
            after_hunks: hunks,
            renames: Vec::new(),
        }
    }

    /// The owner-qualified projections of a target selection.
    fn qualified_targets(selection: &Selection) -> Vec<String> {
        match selection {
            Selection::Empty => Vec::new(),
            Selection::Targets(targets) => targets.iter().map(super::Identity::qualified).collect(),
        }
    }

    mod discover {
        use super::super::{Change, Error, Selection, discover};
        use super::{current_change, qualified_targets, range_of, unix_configuration};
        use crate::source::mapping::Rename;
        use fixture_harness::source::{
            API_MODULE, Assembly, CFG_CUSTOM_FUNCTION, CFG_TWINS, CFG_UNKNOWN_TWINS,
            CFG_WINDOWS_FUNCTION, FREE_FUNCTION, GENERIC_FUNCTION, GENERIC_ONLY_IMPLS,
            LINE_COMMENT, MACRO_DEFINITION, MACRO_INVOCATION, MODULE_ITEMS, SERVICE_MODULE,
            TEST_MODULE,
        };

        #[test]
        fn an_attribute_only_hunk_selects_the_owning_function() {
            let text = Assembly::new()
                .with(LINE_COMMENT)
                .with(FREE_FUNCTION)
                .text();
            let change = current_change(&text, vec![range_of(&text, "#[must_use]")]);
            let selection =
                discover(&change, &unix_configuration()).expect("the hunk must resolve");
            assert_eq!(qualified_targets(&selection), vec!["double".to_owned()]);
        }

        #[test]
        fn a_signature_only_hunk_selects_the_owning_function() {
            let text = Assembly::new().with(FREE_FUNCTION).text();
            let change = current_change(&text, vec![range_of(&text, "pub fn double(value: u64)")]);
            let selection =
                discover(&change, &unix_configuration()).expect("the hunk must resolve");
            assert_eq!(qualified_targets(&selection), vec!["double".to_owned()]);
        }

        #[test]
        fn a_where_clause_only_hunk_selects_the_owning_function() {
            let text = Assembly::new().with(GENERIC_FUNCTION).text();
            let change = current_change(
                &text,
                vec![range_of(&text, "where\n    T: core::fmt::Debug,")],
            );
            let selection =
                discover(&change, &unix_configuration()).expect("the hunk must resolve");
            assert_eq!(qualified_targets(&selection), vec!["describe".to_owned()]);
        }

        #[test]
        fn a_hunk_spanning_two_functions_selects_both() {
            let text = Assembly::new()
                .with(FREE_FUNCTION)
                .with(GENERIC_FUNCTION)
                .text();
            let start = range_of(&text, "value * 2").start;
            let end = range_of(&text, "pub fn describe").end;
            let spanning = start..end;
            let change = current_change(&text, vec![spanning]);
            let selection =
                discover(&change, &unix_configuration()).expect("the hunk must resolve");
            assert_eq!(
                qualified_targets(&selection),
                vec!["double".to_owned(), "describe".to_owned()]
            );
        }

        #[test]
        fn a_zero_width_deletion_point_inside_a_body_selects() {
            let text = Assembly::new().with(FREE_FUNCTION).text();
            let point = range_of(&text, "value * 2").start;
            let deletion_point = point..point;
            let change = current_change(&text, vec![deletion_point]);
            let selection =
                discover(&change, &unix_configuration()).expect("the hunk must resolve");
            assert_eq!(qualified_targets(&selection), vec!["double".to_owned()]);
        }

        #[test]
        fn a_test_module_hunk_is_the_empty_selection() {
            let text = Assembly::new().with(FREE_FUNCTION).with(TEST_MODULE).text();
            let change = current_change(&text, vec![range_of(&text, "double_doubles")]);
            let selection =
                discover(&change, &unix_configuration()).expect("the hunk must resolve");
            assert_eq!(selection, Selection::Empty);
        }

        #[test]
        fn a_comment_hunk_is_the_empty_selection() {
            let text = Assembly::new()
                .with(LINE_COMMENT)
                .with(FREE_FUNCTION)
                .text();
            let change = current_change(&text, vec![range_of(&text, LINE_COMMENT)]);
            let selection =
                discover(&change, &unix_configuration()).expect("the hunk must resolve");
            assert_eq!(selection, Selection::Empty);
        }

        #[test]
        fn a_change_without_hunks_is_the_empty_selection() {
            let text = Assembly::new().with(FREE_FUNCTION).text();
            let change = current_change(&text, Vec::new());
            let selection =
                discover(&change, &unix_configuration()).expect("the change must resolve");
            assert_eq!(selection, Selection::Empty);
        }

        #[test]
        fn a_module_level_hunk_refuses() {
            let text = Assembly::new().with(MODULE_ITEMS).text();
            let change = current_change(&text, vec![range_of(&text, "pub const LIMIT")]);
            let error = discover(&change, &unix_configuration())
                .expect_err("a module-level production change must refuse");
            let Error::Unsupported { description, .. } = error else {
                panic!("expected an unsupported refusal, got {error:?}");
            };
            assert_eq!(description, "constant");
        }

        #[test]
        fn a_macro_invocation_hunk_refuses() {
            let text = Assembly::new()
                .with(MACRO_DEFINITION)
                .with(MACRO_INVOCATION)
                .text();
            let change = current_change(&text, vec![range_of(&text, "make_answer!();")]);
            let error = discover(&change, &unix_configuration())
                .expect_err("a macro invocation change must refuse");
            let Error::Unsupported { description, .. } = error else {
                panic!("expected an unsupported refusal, got {error:?}");
            };
            assert_eq!(description, "macro definition or invocation");
        }

        #[test]
        fn an_inactive_function_hunk_refuses() {
            let text = Assembly::new().with(CFG_WINDOWS_FUNCTION).text();
            let change = current_change(&text, vec![range_of(&text, "when_windows")]);
            let error = discover(&change, &unix_configuration())
                .expect_err("an inactive function change must refuse");
            assert_eq!(
                error,
                Error::Inactive {
                    qualified: "when_windows".to_owned()
                }
            );
        }

        #[test]
        fn an_unknown_gate_hunk_refuses() {
            let text = Assembly::new().with(CFG_CUSTOM_FUNCTION).text();
            let change = current_change(&text, vec![range_of(&text, "when_custom")]);
            let error = discover(&change, &unix_configuration())
                .expect_err("an undecidable gate must refuse");
            assert_eq!(
                error,
                Error::Unknown {
                    qualified: "when_custom".to_owned()
                }
            );
        }

        #[test]
        fn exclusive_twins_select_uniquely_through_the_active_carrier() {
            let text = Assembly::new().with(CFG_TWINS).text();
            let change = current_change(&text, vec![range_of(&text, "    1\n")]);
            let selection =
                discover(&change, &unix_configuration()).expect("the hunk must resolve");
            assert_eq!(qualified_targets(&selection), vec!["twin".to_owned()]);
        }

        #[test]
        fn historical_exclusive_twins_map_through_the_active_current_carrier() {
            let text = Assembly::new().with(CFG_TWINS).text();
            let change = Change {
                before: &text,
                after: &text,
                before_hunks: vec![range_of(&text, "    1\n")],
                after_hunks: Vec::new(),
                renames: Vec::new(),
            };

            let selection = discover(&change, &unix_configuration())
                .expect("the historical twin must map through its active carrier");

            assert_eq!(qualified_targets(&selection), vec!["twin".to_owned()]);
        }

        #[test]
        fn twins_with_an_undecidable_gate_refuse_as_ambiguous() {
            let text = Assembly::new().with(CFG_UNKNOWN_TWINS).text();
            let change = current_change(&text, vec![range_of(&text, "    1\n")]);
            let error = discover(&change, &unix_configuration())
                .expect_err("an undecidable twin must refuse");
            assert_eq!(
                error,
                Error::Ambiguous {
                    qualified: "spare".to_owned()
                }
            );
        }

        #[test]
        fn unselected_module_level_items_beside_a_function_hunk_are_ignored() {
            let text = Assembly::new()
                .with(MODULE_ITEMS)
                .with(FREE_FUNCTION)
                .text();
            let change = current_change(&text, vec![range_of(&text, "value * 2")]);
            let selection =
                discover(&change, &unix_configuration()).expect("the hunk must resolve");
            assert_eq!(qualified_targets(&selection), vec!["double".to_owned()]);
        }

        #[test]
        fn an_unparseable_historical_side_refuses_to_index() {
            let after = Assembly::new().with(FREE_FUNCTION).text();
            let change = Change {
                before: "fn broken(",
                after: &after,
                before_hunks: Vec::new(),
                after_hunks: Vec::new(),
                renames: Vec::new(),
            };
            let error = discover(&change, &unix_configuration())
                .expect_err("an unparseable historical side must refuse");
            assert!(
                matches!(error, Error::Index { .. }),
                "expected an index refusal, got {error:?}"
            );
        }

        #[test]
        fn an_unparseable_current_side_refuses_to_index() {
            let before = Assembly::new().with(FREE_FUNCTION).text();
            let change = Change {
                before: &before,
                after: "fn broken(",
                before_hunks: Vec::new(),
                after_hunks: Vec::new(),
                renames: Vec::new(),
            };
            let error = discover(&change, &unix_configuration())
                .expect_err("an unparseable current side must refuse");
            assert!(
                matches!(error, Error::Index { .. }),
                "expected an index refusal, got {error:?}"
            );
        }

        #[test]
        fn owners_distinguished_only_by_generics_refuse_as_ambiguous() {
            let text = Assembly::new().with(GENERIC_ONLY_IMPLS).text();
            let change = current_change(&text, vec![range_of(&text, "12")]);
            let error = discover(&change, &unix_configuration())
                .expect_err("a generic-only owner collision must refuse");
            assert_eq!(
                error,
                Error::Ambiguous {
                    qualified: "Holder::get".to_owned()
                }
            );
        }

        #[test]
        fn a_mapped_function_with_only_inactive_carriers_refuses_as_inactive() {
            let text = Assembly::new().with(CFG_WINDOWS_FUNCTION).text();
            let change = Change {
                before: &text,
                after: &text,
                before_hunks: vec![range_of(&text, "when_windows")],
                after_hunks: Vec::new(),
                renames: Vec::new(),
            };
            let error = discover(&change, &unix_configuration())
                .expect_err("a target with only inactive carriers must refuse");
            assert_eq!(
                error,
                Error::Inactive {
                    qualified: "when_windows".to_owned()
                }
            );
        }

        #[test]
        fn a_historical_test_module_hunk_is_the_empty_selection() {
            let text = Assembly::new().with(FREE_FUNCTION).with(TEST_MODULE).text();
            let change = Change {
                before: &text,
                after: &text,
                before_hunks: vec![range_of(&text, "double_doubles")],
                after_hunks: Vec::new(),
                renames: Vec::new(),
            };
            let selection =
                discover(&change, &unix_configuration()).expect("the hunk must resolve");
            assert_eq!(selection, Selection::Empty);
        }

        #[test]
        fn a_historical_macro_hunk_refuses() {
            let text = Assembly::new()
                .with(MACRO_DEFINITION)
                .with(MACRO_INVOCATION)
                .text();
            let change = Change {
                before: &text,
                after: &text,
                before_hunks: vec![range_of(&text, "make_answer!();")],
                after_hunks: Vec::new(),
                renames: Vec::new(),
            };
            let error = discover(&change, &unix_configuration())
                .expect_err("a historical macro change must refuse");
            let Error::Unsupported { description, .. } = error else {
                panic!("expected an unsupported refusal, got {error:?}");
            };
            assert_eq!(description, "macro definition or invocation");
        }

        #[test]
        fn a_deleted_function_refuses_with_the_explicit_outcome() {
            let before = Assembly::new()
                .with(FREE_FUNCTION)
                .with(GENERIC_FUNCTION)
                .text();
            let after = Assembly::new().with(GENERIC_FUNCTION).text();
            let change = Change {
                before: &before,
                after: &after,
                before_hunks: vec![range_of(&before, "value * 2")],
                after_hunks: Vec::new(),
                renames: Vec::new(),
            };
            let error = discover(&change, &unix_configuration())
                .expect_err("a deleted function must refuse");
            assert_eq!(
                error,
                Error::Deleted {
                    qualified: "double".to_owned()
                }
            );
        }

        #[test]
        fn a_historical_module_level_hunk_refuses() {
            let before = Assembly::new()
                .with(MODULE_ITEMS)
                .with(FREE_FUNCTION)
                .text();
            let after = Assembly::new().with(FREE_FUNCTION).text();
            let change = Change {
                before: &before,
                after: &after,
                before_hunks: vec![range_of(&before, "pub type Pair")],
                after_hunks: Vec::new(),
                renames: Vec::new(),
            };
            let error = discover(&change, &unix_configuration())
                .expect_err("a historical module-level change must refuse");
            let Error::Unsupported { description, .. } = error else {
                panic!("expected an unsupported refusal, got {error:?}");
            };
            assert_eq!(description, "type alias");
        }

        #[test]
        fn a_rename_maps_both_sides_to_one_deduplicated_target() {
            let before = Assembly::new().with(API_MODULE).text();
            let after = Assembly::new().with(SERVICE_MODULE).text();
            let change = Change {
                before: &before,
                after: &after,
                before_hunks: vec![range_of(&before, "11")],
                after_hunks: vec![range_of(&after, "11")],
                renames: vec![Rename {
                    from: vec!["api".to_owned()],
                    to: vec!["service".to_owned()],
                }],
            };
            let selection = discover(&change, &unix_configuration()).expect("the rename must map");
            assert_eq!(
                qualified_targets(&selection),
                vec!["service::run".to_owned()]
            );
        }

        #[test]
        fn a_move_without_rename_information_refuses_with_candidates() {
            let before = Assembly::new().with(API_MODULE).text();
            let after = Assembly::new().with(SERVICE_MODULE).text();
            let change = Change {
                before: &before,
                after: &after,
                before_hunks: vec![range_of(&before, "11")],
                after_hunks: Vec::new(),
                renames: Vec::new(),
            };
            let error = discover(&change, &unix_configuration())
                .expect_err("an inexpressible move must refuse");
            assert_eq!(
                error,
                Error::Unmapped {
                    qualified: "api::run".to_owned(),
                    candidates: vec!["service::run".to_owned()]
                }
            );
        }
    }

    mod display {
        use super::super::Error;
        use crate::source::index;

        #[test]
        fn renders_an_index_refusal() {
            let error = Error::Index {
                source: index::Error::Parse {
                    message: "unexpected token".to_owned(),
                },
            };
            assert_eq!(
                error.to_string(),
                "source side refused to index: source file did not parse: unexpected token"
            );
        }

        #[test]
        fn renders_an_unsupported_refusal() {
            let error = Error::Unsupported {
                description: "constant".to_owned(),
                span: 3..9,
            };
            assert_eq!(
                error.to_string(),
                "changed bytes 3..9 touch an unsupported construct: constant"
            );
        }

        #[test]
        fn renders_an_inactive_refusal() {
            let error = Error::Inactive {
                qualified: "app::run".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "function app::run is inactive under the configuration"
            );
        }

        #[test]
        fn renders_an_unknown_refusal() {
            let error = Error::Unknown {
                qualified: "app::run".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "function app::run has a configuration gate that cannot be decided"
            );
        }

        #[test]
        fn renders_an_ambiguous_refusal() {
            let error = Error::Ambiguous {
                qualified: "app::run".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "identity app::run matches more than one candidate function"
            );
        }

        #[test]
        fn renders_a_deleted_refusal() {
            let error = Error::Deleted {
                qualified: "app::run".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "historical function app::run has no current target"
            );
        }

        #[test]
        fn renders_an_unmapped_refusal() {
            let error = Error::Unmapped {
                qualified: "api::run".to_owned(),
                candidates: vec!["service::run".to_owned(), "edge::run".to_owned()],
            };
            assert_eq!(
                error.to_string(),
                "historical function api::run maps ambiguously to: service::run, edge::run"
            );
        }
    }

    mod source {
        use super::super::Error;
        use crate::source::index;
        use core::error::Error as _;

        #[test]
        fn an_index_refusal_exposes_the_underlying_failure() {
            let error = Error::Index {
                source: index::Error::Parse {
                    message: "unexpected token".to_owned(),
                },
            };
            let inner = error
                .source()
                .expect("an index refusal must expose its source");
            assert_eq!(
                inner.to_string(),
                "source file did not parse: unexpected token"
            );
        }

        #[test]
        fn flat_refusals_have_no_source() {
            let refusals = [
                Error::Unsupported {
                    description: "constant".to_owned(),
                    span: 3..9,
                },
                Error::Inactive {
                    qualified: "app::run".to_owned(),
                },
                Error::Unknown {
                    qualified: "app::run".to_owned(),
                },
                Error::Ambiguous {
                    qualified: "app::run".to_owned(),
                },
                Error::Deleted {
                    qualified: "app::run".to_owned(),
                },
                Error::Unmapped {
                    qualified: "api::run".to_owned(),
                    candidates: vec!["service::run".to_owned()],
                },
            ];
            for error in refusals {
                assert!(
                    error.source().is_none(),
                    "refusal {error:?} wraps no source"
                );
            }
        }
    }

    mod from {
        use super::super::Error;
        use crate::source::index;

        #[test]
        fn wraps_an_index_failure() {
            let source = index::Error::Parse {
                message: "unexpected token".to_owned(),
            };
            assert_eq!(Error::from(source.clone()), Error::Index { source });
        }
    }
}
