//! Historical-to-current identity mapping (ARCHITECTURE
//! Section 7.4).
//!
//! A changed historical function is related to a current function by
//! structured module, owner, and item identity, with Git rename
//! information applied as module-path substitution before matching.
//! Line numbers are corroborating evidence only: a mapped outcome
//! reports its line delta but no outcome ever depends on it, and a
//! candidate that identity matching cannot select uniquely is refused
//! with all candidate evidence rather than resolved by proximity.
//! Deletes and moves the supported identity cannot express have
//! explicit refusal outcomes; the tool never verifies a nearby
//! function as a fallback.

#![expect(
    clippy::implicit_return,
    reason = "the mapper uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the pipeline from rename table to mapping outcome"
)]
#![expect(
    clippy::single_call_fn,
    reason = "the mapper factors one helper per matching concern for readability"
)]

use crate::source::index::{Function, Identity, Index};

/// One Git-reported module-path rename: a historical path prefix and
/// the current prefix that replaces it.
#[expect(
    clippy::exhaustive_structs,
    reason = "the rename record is closed by ARCHITECTURE Section 7.4: a new field must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    /// The historical module-path prefix.
    pub from: Vec<String>,
    /// The current module-path prefix.
    pub to: Vec<String>,
}

/// The non-empty raw declarations carrying one exact current identity.
///
/// Keeping the first carrier outside the remainder makes an empty exact match
/// unrepresentable after [`map_function`] returns [`Outcome::Mapped`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactCarriers {
    /// The first exact declaration in source order.
    first: Function,
    /// Every remaining exact declaration in source order.
    rest: Vec<Function>,
}

impl ExactCarriers {
    /// Borrows the non-empty carrier set as its first declaration and
    /// remaining declarations.
    #[inline]
    #[must_use]
    pub(crate) fn split(&self) -> (&Function, &[Function]) {
        (&self.first, &self.rest)
    }
}

/// The explicit outcome of mapping one historical function.
#[expect(
    clippy::exhaustive_enums,
    reason = "the outcome set is closed by ARCHITECTURE Section 7.4: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// One canonical current identity matches, whether one declaration or
    /// several cfg-exclusive raw carriers hold it.
    Mapped {
        /// The current function's identity.
        current: Identity,
        /// The non-empty raw declarations carrying the identity.
        carriers: ExactCarriers,
        /// The absolute line distance between the historical and
        /// current declarations; corroborating evidence only, never
        /// part of the decision.
        line_delta: usize,
    },
    /// No current function carries the expected identity or shares
    /// its owner and name: the function was deleted.
    Deleted {
        /// The unmatched historical identity.
        historical: Identity,
    },
    /// Identity matching could not select uniquely; every candidate
    /// is reported and none is chosen by proximity.
    Ambiguous {
        /// The unmatched historical identity.
        historical: Identity,
        /// Every current candidate sharing the owner and name.
        candidates: Vec<Identity>,
    },
}

/// Maps one historical function into the current index.
///
/// The expected identity is the historical identity with the first
/// matching rename prefix substituted. One or more exact matches map the
/// canonical identity; downstream configuration-aware projection selects a
/// unique raw carrier when cfg-exclusive declarations share it. Otherwise
/// every current function sharing the owner and name is reported as a
/// candidate, even a single line-adjacent one, because a move the identity
/// cannot express must be refused, not guessed.
#[inline]
#[must_use]
pub fn map_function(historical: &Function, current: &Index, renames: &[Rename]) -> Outcome {
    let expected = renamed_identity(&historical.identity, renames);
    let exact: Vec<&Function> = current
        .functions()
        .into_iter()
        .filter(|candidate| candidate.identity == expected)
        .collect();
    if let Some(first) = exact.first() {
        let line_delta = exact.iter().skip(1).fold(
            historical.line.abs_diff(first.line),
            |closest, candidate| closest.min(historical.line.abs_diff(candidate.line)),
        );
        return Outcome::Mapped {
            current: expected,
            carriers: ExactCarriers {
                first: (*first).clone(),
                rest: exact
                    .iter()
                    .skip(1)
                    .map(|candidate| (*candidate).clone())
                    .collect(),
            },
            line_delta,
        };
    }
    let named: Vec<Identity> = current
        .functions()
        .into_iter()
        .filter(|candidate| {
            candidate.identity.owner == expected.owner && candidate.identity.name == expected.name
        })
        .map(|candidate| candidate.identity.clone())
        .collect();
    if named.is_empty() {
        Outcome::Deleted {
            historical: historical.identity.clone(),
        }
    } else {
        Outcome::Ambiguous {
            historical: historical.identity.clone(),
            candidates: named,
        }
    }
}

/// The historical identity with the first matching rename prefix
/// substituted, or the identity unchanged when no prefix matches.
fn renamed_identity(historical: &Identity, renames: &[Rename]) -> Identity {
    for rename in renames {
        if let Some(suffix) = historical.module_path.strip_prefix(rename.from.as_slice()) {
            let mut module_path = rename.to.clone();
            module_path.extend(suffix.iter().cloned());
            return Identity {
                module_path,
                owner: historical.owner.clone(),
                name: historical.name.clone(),
            };
        }
    }
    historical.clone()
}

#[cfg(test)]
/// Mapping tests: the explicit rename, move, delete, and ambiguity
/// outcomes of ARCHITECTURE Section 7.4, grouped by contract
/// function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the mapper documents them"
)]
#[expect(
    clippy::panic,
    reason = "let-else destructuring in tests refuses with a panic by design"
)]
mod tests {
    use crate::source::config::Configuration;
    use crate::source::index::{Function, Index};
    use fixture_harness::source::Assembly;

    /// A validated unix-like evaluation set.
    fn unix_configuration() -> Configuration {
        Configuration::new(&["unix"], &[("target_os", "linux")], &["default"])
            .expect("the built-in fixture set must validate")
    }

    /// Parses an assembly under the unix fixture configuration.
    fn parse(assembly: &Assembly) -> Index {
        Index::parse(&assembly.text(), &unix_configuration()).expect("the fixture must index")
    }

    /// The single function whose qualified projection matches.
    fn function<'index>(index: &'index Index, qualified: &str) -> &'index Function {
        let mut matches = index
            .functions()
            .into_iter()
            .filter(|candidate| candidate.identity.qualified() == qualified);
        let found = matches
            .next()
            .expect("the queried function must be indexed");
        assert!(
            matches.next().is_none(),
            "the queried function must be unique"
        );
        found
    }

    mod exact_carriers {
        mod split {
            use super::super::{Assembly, function, parse};
            use crate::source::mapping::{Outcome, map_function};
            use fixture_harness::source::{CFG_TWINS, FREE_FUNCTION};

            #[test]
            fn exposes_a_single_carrier_with_an_empty_remainder() {
                let assembly = Assembly::new().with(FREE_FUNCTION);
                let before = parse(&assembly);
                let after = parse(&assembly);
                let historical = function(&before, "double");
                let outcome = map_function(historical, &after, &[]);
                let Outcome::Mapped { carriers, .. } = outcome else {
                    panic!("one exact carrier must map, got {outcome:?}");
                };

                let (first, rest) = carriers.split();

                assert_eq!(first.identity, historical.identity);
                assert!(rest.is_empty());
            }

            #[test]
            fn exposes_one_first_carrier_and_the_ordered_remainder() {
                let before = parse(&Assembly::new().with("fn twin() -> u8 { 0 }\n"));
                let after = parse(&Assembly::new().with(CFG_TWINS));
                let historical = function(&before, "twin");
                let outcome = map_function(historical, &after, &[]);
                let Outcome::Mapped { carriers, .. } = outcome else {
                    panic!("exact twins must map, got {outcome:?}");
                };

                let (first, rest) = carriers.split();

                assert_eq!(first.identity, historical.identity);
                assert_eq!(rest.len(), 1);
                assert_eq!(
                    rest.first().map(|carrier| &carrier.identity),
                    Some(&first.identity)
                );
                assert!(
                    rest.first()
                        .is_some_and(|carrier| first.span.start < carrier.span.start),
                    "the remainder must retain source order"
                );
            }
        }
    }

    mod map_function {
        use super::super::{Outcome, Rename, map_function};
        use super::{Assembly, function, parse};
        use fixture_harness::source::{
            ALPHA_IMPL, API_MODULE, CFG_TWINS, FREE_FUNCTION, GENERIC_FUNCTION, LINE_COMMENT,
            SERVICE_MODULE, TYPE_ITEMS,
        };

        #[test]
        fn maps_an_identical_identity_with_zero_line_delta() {
            let assembly = Assembly::new().with(FREE_FUNCTION);
            let before = parse(&assembly);
            let after = parse(&assembly);
            let outcome = map_function(function(&before, "double"), &after, &[]);
            let Outcome::Mapped {
                current,
                carriers,
                line_delta,
            } = outcome
            else {
                panic!("an identical identity must map, got {outcome:?}");
            };
            assert_eq!(current, function(&after, "double").identity.clone());
            let (first, rest) = carriers.split();
            assert_eq!(first.identity, current);
            assert!(rest.is_empty());
            assert_eq!(line_delta, 0);
        }

        #[test]
        fn reports_a_line_delta_without_changing_the_outcome() {
            let before = parse(&Assembly::new().with(FREE_FUNCTION));
            let moved = parse(
                &Assembly::new()
                    .with(LINE_COMMENT)
                    .with(GENERIC_FUNCTION)
                    .with(FREE_FUNCTION),
            );
            let outcome = map_function(function(&before, "double"), &moved, &[]);
            let Outcome::Mapped {
                current,
                line_delta,
                ..
            } = outcome
            else {
                panic!("a moved-but-identical identity must map, got {outcome:?}");
            };
            assert_eq!(current, function(&moved, "double").identity.clone());
            assert!(
                line_delta > 0,
                "the declaration moved, so the delta is real"
            );
        }

        #[test]
        fn reports_the_closest_exact_carriers_line_delta() {
            const HISTORICAL: &str = "// one\n\
                 // two\n\
                 // three\n\
                 #[cfg(unix)]\n\
                 fn twin() -> u8 { 0 }";
            const CURRENT: &str = "#[cfg(unix)]\n\
                 fn twin() -> u8 { 1 }\n\
                 \n\
                 #[cfg(not(unix))]\n\
                 fn twin() -> u8 { 2 }";
            let before = parse(&Assembly::new().with(HISTORICAL));
            let after = parse(&Assembly::new().with(CURRENT));
            let historical = function(&before, "twin");

            let outcome = map_function(historical, &after, &[]);

            let Outcome::Mapped {
                carriers,
                line_delta,
                ..
            } = outcome
            else {
                panic!("exact twins must map, got {outcome:?}");
            };
            let (first, rest) = carriers.split();
            assert_eq!(rest.len(), 1, "the fixture contains two carriers");
            let later = rest.first().expect("the later carrier must exist");
            let first_delta = historical.line.abs_diff(first.line);
            let later_delta = historical.line.abs_diff(later.line);
            assert!(later_delta < first_delta, "the later carrier is closer");
            assert_eq!(line_delta, later_delta);
        }

        #[test]
        fn maps_across_a_git_reported_module_rename() {
            let before = parse(&Assembly::new().with(API_MODULE));
            let after = parse(&Assembly::new().with(SERVICE_MODULE));
            let renames = [Rename {
                from: vec!["api".to_owned()],
                to: vec!["service".to_owned()],
            }];
            let outcome = map_function(function(&before, "api::run"), &after, &renames);
            let Outcome::Mapped {
                current,
                line_delta,
                ..
            } = outcome
            else {
                panic!("an exact renamed identity must map, got {outcome:?}");
            };
            assert_eq!(current, function(&after, "service::run").identity.clone());
            assert_eq!(line_delta, 0);
        }

        #[test]
        fn a_non_matching_rename_prefix_is_skipped_not_applied() {
            let before = parse(&Assembly::new().with(API_MODULE));
            let after = parse(&Assembly::new().with(SERVICE_MODULE));
            let renames = [
                Rename {
                    from: vec!["gateway".to_owned()],
                    to: vec!["edge".to_owned()],
                },
                Rename {
                    from: vec!["api".to_owned()],
                    to: vec!["service".to_owned()],
                },
            ];
            let outcome = map_function(function(&before, "api::run"), &after, &renames);
            let Outcome::Mapped {
                current,
                line_delta,
                ..
            } = outcome
            else {
                panic!("the first matching rename must map, got {outcome:?}");
            };
            assert_eq!(current, function(&after, "service::run").identity.clone());
            assert_eq!(line_delta, 0);
        }

        #[test]
        fn a_deleted_function_returns_the_explicit_deleted_outcome() {
            let before = parse(&Assembly::new().with(FREE_FUNCTION).with(GENERIC_FUNCTION));
            let after = parse(
                &Assembly::new()
                    .with(TYPE_ITEMS)
                    .with(ALPHA_IMPL)
                    .with(GENERIC_FUNCTION),
            );
            let historical = function(&before, "double");
            assert_eq!(
                map_function(historical, &after, &[]),
                Outcome::Deleted {
                    historical: historical.identity.clone()
                }
            );
        }

        #[test]
        fn a_move_without_rename_information_refuses_with_candidate_evidence() {
            let before = parse(&Assembly::new().with(API_MODULE));
            let after = parse(&Assembly::new().with(SERVICE_MODULE));
            let historical = function(&before, "api::run");
            assert_eq!(
                map_function(historical, &after, &[]),
                Outcome::Ambiguous {
                    historical: historical.identity.clone(),
                    candidates: vec![function(&after, "service::run").identity.clone()]
                }
            );
        }

        #[test]
        fn line_proximity_never_resolves_a_candidate() {
            let before = parse(&Assembly::new().with(API_MODULE));
            let after = parse(&Assembly::new().with(SERVICE_MODULE));
            let historical = function(&before, "api::run");
            let current = function(&after, "service::run");
            assert_eq!(
                historical.line, current.line,
                "the candidate sits on the identical line and must still refuse"
            );
            assert!(
                matches!(
                    map_function(historical, &after, &[]),
                    Outcome::Ambiguous { .. }
                ),
                "proximity is corroboration only, never a decision"
            );
        }

        #[test]
        fn exact_cfg_twins_map_to_their_canonical_identity() {
            let before = parse(&Assembly::new().with(CFG_TWINS));
            let after = parse(&Assembly::new().with(CFG_TWINS));
            let historical = before
                .functions()
                .into_iter()
                .next()
                .expect("the twin fixture must index");
            let outcome = map_function(historical, &after, &[]);
            let Outcome::Mapped {
                current,
                carriers,
                line_delta,
            } = outcome
            else {
                panic!("exact twins must map, got {outcome:?}");
            };
            assert_eq!(current, historical.identity);
            let (first, rest) = carriers.split();
            assert_eq!(first.identity, current);
            assert_eq!(rest.len(), 1);
            assert_eq!(line_delta, 0);
        }
    }
}

#[cfg(test)]
/// Property contracts for historical identity mapping, grouped by public
/// function.
#[expect(
    clippy::expect_used,
    reason = "property fixtures fail by panicking; the harness reports the message"
)]
mod proptests {
    mod exact_carriers {
        mod split {
            use crate::source::config::Configuration;
            use crate::source::index::{Function, Index};
            use crate::source::mapping::{Outcome, map_function};
            use core::fmt::Write as _;
            use core::iter::once;
            use proptest::prelude::*;

            const HISTORICAL: &str = "fn twin() -> u8 { 0 }\n";
            const MIN_CARRIERS: usize = 1;
            const MAX_CARRIERS: usize = 5;

            /// Parses one fixed source under a unix evaluation set.
            fn parse(source: &str) -> Index {
                let configuration = Configuration::new(&["unix"], &[], &[])
                    .expect("the fixed configuration must validate");
                Index::parse(source, &configuration).expect("the fixed source must index")
            }

            /// The single function carrying one qualified identity.
            fn function(index: &Index) -> &Function {
                index
                    .functions()
                    .into_iter()
                    .next()
                    .expect("the historical source must contain one function")
            }

            proptest! {
                #[test]
                fn preserves_non_empty_source_order_and_cardinality(
                    carrier_count in MIN_CARRIERS..=MAX_CARRIERS,
                ) {
                    let current_source = (0..carrier_count).fold(
                        String::new(),
                        |mut source, value| {
                            writeln!(source, "fn twin() -> u8 {{ {value} }}")
                                .expect("writing to a String cannot fail");
                            source
                        },
                    );
                    let before = parse(HISTORICAL);
                    let after = parse(&current_source);
                    let historical = function(&before);
                    let outcome = map_function(historical, &after, &[]);
                    let Outcome::Mapped { carriers, .. } = outcome else {
                        return Err(TestCaseError::fail(format!(
                            "exact twins must map: {outcome:?}"
                        )));
                    };

                    let (first, rest) = carriers.split();

                    prop_assert_eq!(&first.identity, &historical.identity);
                    let starts: Vec<usize> = once(first)
                        .chain(rest.iter())
                        .map(|carrier| carrier.span.start)
                        .collect();
                    prop_assert_eq!(starts.len(), carrier_count);
                    prop_assert!(starts
                        .windows(2)
                        .all(|pair| matches!(pair, [left, right] if left < right)));
                }
            }
        }
    }

    mod map_function {
        use crate::source::config::Configuration;
        use crate::source::index::{Function, Index};
        use crate::source::mapping::{Outcome, Rename, map_function};
        use proptest::prelude::*;

        const HISTORICAL: &str = "fn twin() -> u8 { 0 }\n";
        const UNIX_CARRIER: &str = "#[cfg(unix)]\nfn twin() -> u8 { 1 }\n";
        const NON_UNIX_CARRIER: &str = "#[cfg(not(unix))]\nfn twin() -> u8 { 2 }\n";
        const API: &str = "mod api { fn run() -> u8 { 1 } }\n";
        const SERVICE: &str = "mod service { fn run() -> u8 { 1 } }\n\
                               fn unrelated() {}\n\
                               struct Handler;\n\
                               impl Handler { fn run(&self) {} }\n";

        /// The captured unix evaluation set used only to index the fixtures.
        fn configuration() -> Configuration {
            Configuration::new(&["unix"], &[], &[]).expect("the fixed configuration must validate")
        }

        /// Parses one fixed source under the captured configuration.
        fn parse(source: &str) -> Index {
            Index::parse(source, &configuration()).expect("the fixed source must index")
        }

        /// The single function carrying one qualified identity.
        fn function<'index>(index: &'index Index, qualified: &str) -> &'index Function {
            index
                .functions()
                .into_iter()
                .find(|candidate| candidate.identity.qualified() == qualified)
                .expect("the fixed identity must exist")
        }

        proptest! {
            #[test]
            fn exact_twin_identity_mapping_is_order_invariant(reverse in any::<bool>()) {
                let current_source = if reverse {
                    format!("{NON_UNIX_CARRIER}{UNIX_CARRIER}")
                } else {
                    format!("{UNIX_CARRIER}{NON_UNIX_CARRIER}")
                };
                let historical = parse(HISTORICAL);
                let current_index = parse(&current_source);
                let twin_function = function(&historical, "twin");

                let outcome = map_function(twin_function, &current_index, &[]);

                let Outcome::Mapped {
                    current: mapped_identity,
                    carriers,
                    ..
                } = outcome
                else {
                    return Err(TestCaseError::fail(format!(
                        "exact twins must map their canonical identity: {outcome:?}"
                    )));
                };
                let (first, rest) = carriers.split();
                prop_assert_eq!(mapped_identity, twin_function.identity.clone());
                prop_assert_eq!(&first.identity, &twin_function.identity);
                prop_assert_eq!(rest.len(), 1);
            }

            #[test]
            fn unrelated_current_functions_preserve_deletion(suffix in "[a-z]{1,8}") {
                let historical = parse(HISTORICAL);
                let twin_function = function(&historical, "twin");
                let current = parse(&format!(
                    "fn unrelated_{suffix}() {{}}\n\
                     struct Handler;\n\
                     impl Handler {{ fn twin(&self) {{}} }}\n"
                ));

                prop_assert_eq!(
                    map_function(twin_function, &current, &[]),
                    Outcome::Deleted {
                        historical: twin_function.identity.clone(),
                    }
                );
            }

            #[test]
            fn owner_name_fallback_ignores_unrelated_candidate_order(reverse in any::<bool>()) {
                let before = parse(API);
                let source = if reverse {
                    "fn unrelated() {}\n\
                     struct Handler;\n\
                     impl Handler { fn run(&self) {} }\n\
                     mod service { fn run() -> u8 { 1 } }\n"
                } else {
                    SERVICE
                };
                let after = parse(source);
                let historical = function(&before, "api::run");
                let current = function(&after, "service::run");

                prop_assert_eq!(
                    map_function(historical, &after, &[]),
                    Outcome::Ambiguous {
                        historical: historical.identity.clone(),
                        candidates: vec![current.identity.clone()],
                    }
                );
            }

            #[test]
            fn the_first_matching_rename_prefix_wins(suffix in "[a-z]{1,8}") {
                let before = parse(API);
                let after = parse(SERVICE);
                let historical = function(&before, "api::run");
                let current = function(&after, "service::run");
                let renames = [
                    Rename {
                        from: vec![format!("other_{suffix}")],
                        to: vec!["ignored".to_owned()],
                    },
                    Rename {
                        from: vec!["api".to_owned()],
                        to: vec!["service".to_owned()],
                    },
                ];

                let renamed = map_function(historical, &after, &renames);

                let Outcome::Mapped { current: mapped, .. } = renamed else {
                    return Err(TestCaseError::fail(format!(
                        "the exact rename must map: {renamed:?}"
                    )));
                };
                prop_assert_eq!(mapped, current.identity.clone());
            }
        }
    }
}
