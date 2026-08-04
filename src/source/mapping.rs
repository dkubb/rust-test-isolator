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
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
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

/// The explicit outcome of mapping one historical function.
#[expect(
    clippy::exhaustive_enums,
    reason = "the outcome set is closed by ARCHITECTURE Section 7.4: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Exactly one current function carries the expected identity.
    Mapped {
        /// The current function's identity.
        current: Identity,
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
/// matching rename prefix substituted. An exact unique match maps; an
/// exact duplicate match (for example exclusive configuration twins
/// that cannot be told apart) is ambiguous; otherwise every current
/// function sharing the owner and name is reported as a candidate,
/// even a single line-adjacent one, because a move the identity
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
    if let [only] = exact.as_slice() {
        return Outcome::Mapped {
            current: only.identity.clone(),
            line_delta: historical.line.abs_diff(only.line),
        };
    }
    if !exact.is_empty() {
        return Outcome::Ambiguous {
            historical: historical.identity.clone(),
            candidates: exact
                .into_iter()
                .map(|candidate| candidate.identity.clone())
                .collect(),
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

    mod map_function {
        use super::super::{Outcome, Rename, map_function};
        use super::{Assembly, function, parse};
        use fixture_harness::source::{
            API_MODULE, CFG_UNKNOWN_TWINS, FREE_FUNCTION, GENERIC_FUNCTION, LINE_COMMENT,
            SERVICE_MODULE,
        };

        #[test]
        fn maps_an_identical_identity_with_zero_line_delta() {
            let assembly = Assembly::new().with(FREE_FUNCTION);
            let before = parse(&assembly);
            let after = parse(&assembly);
            let outcome = map_function(function(&before, "double"), &after, &[]);
            assert_eq!(
                outcome,
                Outcome::Mapped {
                    current: function(&after, "double").identity.clone(),
                    line_delta: 0
                }
            );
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
        fn maps_across_a_git_reported_module_rename() {
            let before = parse(&Assembly::new().with(API_MODULE));
            let after = parse(&Assembly::new().with(SERVICE_MODULE));
            let renames = [Rename {
                from: vec!["api".to_owned()],
                to: vec!["service".to_owned()],
            }];
            let outcome = map_function(function(&before, "api::run"), &after, &renames);
            assert_eq!(
                outcome,
                Outcome::Mapped {
                    current: function(&after, "service::run").identity.clone(),
                    line_delta: 0
                }
            );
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
            assert_eq!(
                outcome,
                Outcome::Mapped {
                    current: function(&after, "service::run").identity.clone(),
                    line_delta: 0
                }
            );
        }

        #[test]
        fn a_deleted_function_returns_the_explicit_deleted_outcome() {
            let before = parse(&Assembly::new().with(FREE_FUNCTION).with(GENERIC_FUNCTION));
            let after = parse(&Assembly::new().with(GENERIC_FUNCTION));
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
        fn duplicate_current_identities_are_ambiguous() {
            let before = parse(&Assembly::new().with(CFG_UNKNOWN_TWINS));
            let after = parse(&Assembly::new().with(CFG_UNKNOWN_TWINS));
            let historical = before
                .functions()
                .into_iter()
                .next()
                .expect("the twin fixture must index");
            let outcome = map_function(historical, &after, &[]);
            let Outcome::Ambiguous { candidates, .. } = outcome else {
                panic!("duplicate identities must refuse, got {outcome:?}");
            };
            assert_eq!(candidates.len(), 2);
        }
    }
}
