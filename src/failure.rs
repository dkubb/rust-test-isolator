//! The failure taxonomy and exit-status mapping of ARCHITECTURE
//! Section 11.2.
//!
//! IDEA Section 5.8 requires an embedding caller to distinguish usage,
//! discovery, contract, verification, external-tool, and
//! internal-invariant failures through exit status alone. The broad
//! classes are therefore an enumeration with a total mapping to a
//! fixed numeric table, and that table is compatibility surface from
//! the first schema version onward.
//!
//! Success and failure are one type rather than a bare integer, so an
//! exit status that claims success while naming a failure class is
//! unrepresentable and the numeric code is derived rather than chosen
//! at each call site. The success code is zero and every failure code
//! is non-zero by the same construction.
//!
//! Whether the recorded inputs survived to postflight is a named
//! outcome rather than a boolean, because IDEA Section 5.8 makes it a
//! second precondition for exit zero. A drifted invocation reports a
//! repository failure whatever its tasks concluded: its evidence
//! describes bytes that are no longer the bytes on disk, so no
//! verdict it carries can be trusted.

#![expect(
    clippy::implicit_return,
    reason = "the taxonomy uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from class to aggregate status"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 11.2 names the failure class; the taxonomy keeps the documented spelling"
)]

use crate::model::task::{AggregateVerdict, RunSummary};
use core::fmt;

/// The exit code reserved for clap's usage errors, which the command
/// surface has emitted since the crate was scaffolded.
pub const USAGE_EXIT_CODE: u8 = 2;

/// One broad failure class (ARCHITECTURE Section 11.2).
///
/// The class decides the exit code an embedding caller reads; the
/// JSONL object carries the precise variant.
#[expect(
    clippy::exhaustive_enums,
    reason = "the classes of ARCHITECTURE Section 11.2 are closed per schema version: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FailureClass {
    /// An invalid command-line combination or value.
    Usage,
    /// A missing repository, an invalid `HEAD`, or input-state drift.
    Repository,
    /// An invalid, empty, or unsupported target-selection meaning.
    Selector,
    /// An unowned hunk, unsupported syntax, or an ambiguous function.
    Discovery,
    /// A missing or colliding test scope.
    Contract,
    /// A failing test, an uncovered item, or a disallowed mutant
    /// outcome.
    Verification,
    /// A missing tool, an unsupported version or schema, a spawn
    /// failure, or malformed external output.
    Tooling,
    /// A violated invariant in an already validated plan.
    Internal,
}

impl FailureClass {
    /// The exit code this class carries.
    ///
    /// The table is fixed with the first schema version and is
    /// compatibility surface afterwards. Two is clap's usage code,
    /// which the command surface already emits, and seventy mirrors
    /// the BSD `EX_SOFTWARE` convention for a failure the caller did
    /// not cause.
    #[inline]
    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Usage => USAGE_EXIT_CODE,
            Self::Repository => 3,
            Self::Selector => 4,
            Self::Discovery => 5,
            Self::Contract => 6,
            Self::Verification => 7,
            Self::Tooling => 8,
            Self::Internal => 70,
        }
    }

    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Usage => "usage",
            Self::Repository => "repository",
            Self::Selector => "selector",
            Self::Discovery => "discovery",
            Self::Contract => "contract",
            Self::Verification => "verification",
            Self::Tooling => "tooling",
            Self::Internal => "internal",
        }
    }

    /// Every class, in table order.
    #[inline]
    #[must_use]
    pub const fn every() -> [Self; 8] {
        [
            Self::Usage,
            Self::Repository,
            Self::Selector,
            Self::Discovery,
            Self::Contract,
            Self::Verification,
            Self::Tooling,
            Self::Internal,
        ]
    }
}

impl fmt::Display for FailureClass {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Whether the recorded invocation inputs survived to postflight
/// (IDEA Section 5.1).
#[expect(
    clippy::exhaustive_enums,
    reason = "postflight either finds the recorded inputs or does not: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InputStability {
    /// `HEAD` and the captured checkout still match preflight.
    Stable,
    /// A recorded input changed during the invocation, so the
    /// evidence describes bytes that are no longer on disk.
    Drifted,
}

impl InputStability {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Drifted => "drifted",
        }
    }
}

impl fmt::Display for InputStability {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One invocation's exit status.
///
/// Success carries no class and a failure always carries one, so an
/// exit status that reports zero while naming a failure cannot be
/// spelled and every code is derived from the fixed table.
#[expect(
    clippy::exhaustive_enums,
    reason = "an invocation either succeeds or fails in one class: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExitStatus {
    /// Every required task was satisfied, or no task was selected,
    /// and the recorded inputs stayed stable.
    Success,
    /// The invocation failed in one broad class.
    Failed(FailureClass),
}

impl ExitStatus {
    /// The process exit code.
    #[inline]
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Success => 0,
            Self::Failed(class) => class.exit_code(),
        }
    }

    /// The exit status one aggregate verdict and one postflight
    /// stability outcome determine (IDEA Sections 5.4 and 5.8).
    ///
    /// Exit zero requires that every required task passed or was proven
    /// inapplicable to mutation generation and that the recorded inputs
    /// stayed stable, so drift decides the status whatever the tasks
    /// concluded: evidence about bytes that changed underneath the
    /// invocation supports no claim. An empty selection performed no
    /// function verification and therefore exits zero when the inputs
    /// stayed stable.
    #[inline]
    #[must_use]
    pub const fn of(verdict: AggregateVerdict, stability: InputStability) -> Self {
        match stability {
            InputStability::Drifted => Self::Failed(FailureClass::Repository),
            InputStability::Stable => match verdict {
                AggregateVerdict::Passed
                | AggregateVerdict::EmptySelection
                | AggregateVerdict::NotApplicable => Self::Success,
                AggregateVerdict::Failed => Self::Failed(FailureClass::Verification),
            },
        }
    }

    /// The exit status of a complete canonical run summary.
    ///
    /// A drifted postflight always wins. Otherwise the first actual
    /// failure in canonical plan order supplies the class. A summary
    /// containing only withheld work retains the aggregate verdict's
    /// compatibility mapping.
    #[inline]
    #[must_use]
    pub fn of_summary(summary: &RunSummary, stability: InputStability) -> Self {
        match stability {
            InputStability::Drifted => Self::Failed(FailureClass::Repository),
            InputStability::Stable => summary.first_failure_class().map_or_else(
                || Self::of(summary.verdict(), InputStability::Stable),
                Self::Failed,
            ),
        }
    }
}

impl fmt::Display for ExitStatus {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Success => f.write_str("success"),
            Self::Failed(class) => write!(f, "{class} failure"),
        }
    }
}

/// Failure-taxonomy tests grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::inline_modules,
    reason = "the repository convention colocates unit tests with the code under test"
)]
#[expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]
mod tests {
    /// The stable failure taxonomy rendering contracts.
    mod taxonomy_display {
        use crate::failure::{ExitStatus, FailureClass, InputStability};

        #[test]
        fn every_failure_class_renders_its_stable_name() {
            for class in FailureClass::every() {
                assert_eq!(class.to_string(), class.name());
            }
        }

        #[test]
        fn every_input_stability_renders_its_stable_name() {
            for (stability, name) in [
                (InputStability::Stable, "stable"),
                (InputStability::Drifted, "drifted"),
            ] {
                assert_eq!(stability.name(), name);
                assert_eq!(stability.to_string(), name);
            }
        }

        #[test]
        fn every_exit_status_renders_its_outcome() {
            assert_eq!(ExitStatus::Success.to_string(), "success");
            assert_eq!(
                ExitStatus::Failed(FailureClass::Verification).to_string(),
                "verification failure"
            );
        }
    }

    /// The `FailureClass::exit_code` contract.
    mod failure_class_exit_code {
        use crate::failure::{FailureClass, USAGE_EXIT_CODE};
        use std::collections::BTreeSet;

        #[test]
        fn pins_the_published_table() {
            let table: Vec<(FailureClass, u8)> = FailureClass::every()
                .into_iter()
                .map(|class| (class, class.exit_code()))
                .collect();
            assert_eq!(
                table,
                vec![
                    (FailureClass::Usage, 2),
                    (FailureClass::Repository, 3),
                    (FailureClass::Selector, 4),
                    (FailureClass::Discovery, 5),
                    (FailureClass::Contract, 6),
                    (FailureClass::Verification, 7),
                    (FailureClass::Tooling, 8),
                    (FailureClass::Internal, 70),
                ]
            );
        }

        #[test]
        fn every_class_has_a_distinct_code() {
            let codes: BTreeSet<u8> = FailureClass::every()
                .into_iter()
                .map(FailureClass::exit_code)
                .collect();
            assert_eq!(codes.len(), FailureClass::every().len());
        }

        #[test]
        fn no_class_claims_the_success_code() {
            assert!(
                FailureClass::every()
                    .into_iter()
                    .all(|class| class.exit_code() != 0)
            );
        }

        #[test]
        fn only_the_usage_class_claims_the_usage_code() {
            let claimants: Vec<FailureClass> = FailureClass::every()
                .into_iter()
                .filter(|class| class.exit_code() == USAGE_EXIT_CODE)
                .collect();
            assert_eq!(claimants, vec![FailureClass::Usage]);
        }

        #[test]
        fn every_class_has_a_distinct_name() {
            let names: BTreeSet<&'static str> = FailureClass::every()
                .into_iter()
                .map(FailureClass::name)
                .collect();
            assert_eq!(names.len(), FailureClass::every().len());
        }
    }

    /// The `ExitStatus::of` contract.
    mod exit_status {
        mod of {
            use crate::failure::{ExitStatus, FailureClass, InputStability};
            use crate::model::task::AggregateVerdict;

            #[test]
            fn a_passing_stable_invocation_exits_zero() {
                assert_eq!(
                    ExitStatus::of(AggregateVerdict::Passed, InputStability::Stable).code(),
                    0
                );
            }

            #[test]
            fn a_stable_empty_selection_exits_zero() {
                assert_eq!(
                    ExitStatus::of(AggregateVerdict::EmptySelection, InputStability::Stable),
                    ExitStatus::Success
                );
            }

            #[test]
            fn a_stable_not_applicable_mutation_run_exits_zero() {
                assert_eq!(
                    ExitStatus::of(AggregateVerdict::NotApplicable, InputStability::Stable),
                    ExitStatus::Success
                );
            }

            #[test]
            fn a_failing_stable_invocation_is_a_verification_failure() {
                assert_eq!(
                    ExitStatus::of(AggregateVerdict::Failed, InputStability::Stable),
                    ExitStatus::Failed(FailureClass::Verification)
                );
            }

            #[test]
            fn drift_makes_a_passing_invocation_a_repository_failure() {
                assert_eq!(
                    ExitStatus::of(AggregateVerdict::Passed, InputStability::Drifted),
                    ExitStatus::Failed(FailureClass::Repository)
                );
            }

            #[test]
            fn drift_makes_an_empty_selection_a_repository_failure() {
                assert_eq!(
                    ExitStatus::of(AggregateVerdict::EmptySelection, InputStability::Drifted),
                    ExitStatus::Failed(FailureClass::Repository)
                );
            }

            #[test]
            fn drift_makes_not_applicable_a_repository_failure() {
                assert_eq!(
                    ExitStatus::of(AggregateVerdict::NotApplicable, InputStability::Drifted),
                    ExitStatus::Failed(FailureClass::Repository)
                );
            }

            #[test]
            fn drift_decides_over_a_failing_verdict() {
                assert_eq!(
                    ExitStatus::of(AggregateVerdict::Failed, InputStability::Drifted),
                    ExitStatus::Failed(FailureClass::Repository)
                );
            }

            #[test]
            fn only_success_exits_zero() {
                assert!(
                    FailureClass::every()
                        .into_iter()
                        .all(|class| ExitStatus::Failed(class).code() != 0)
                );
                assert_eq!(ExitStatus::Success.code(), 0);
            }
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::inline_modules,
    reason = "the compact property contract stays beside the failure projection it verifies"
)]
mod proptests {
    mod exit_status {
        #[expect(
            clippy::inline_modules,
            reason = "the single property contract remains nested under its exact function name"
        )]
        mod of {
            use crate::failure::{ExitStatus, FailureClass, InputStability};
            use crate::model::task::AggregateVerdict;
            use proptest::prelude::*;

            const CASE_COUNT: usize = 8;

            proptest! {
                #[test]
                fn maps_every_verdict_and_stability_for_every_generated_rotation(
                    rotate in 0..CASE_COUNT
                ) {
                    let verdicts = [
                        AggregateVerdict::Passed,
                        AggregateVerdict::EmptySelection,
                        AggregateVerdict::NotApplicable,
                        AggregateVerdict::Failed,
                    ];
                    let stabilities = [InputStability::Stable, InputStability::Drifted];
                    let mut cases = verdicts
                        .into_iter()
                        .flat_map(|verdict| {
                            stabilities.into_iter().map(move |stability| (verdict, stability))
                        })
                        .collect::<Vec<_>>();
                    cases.rotate_left(rotate);

                    for (verdict, stability) in cases {
                        let found = ExitStatus::of(verdict, stability);
                        if stability == InputStability::Drifted {
                            prop_assert_eq!(found, ExitStatus::Failed(FailureClass::Repository));
                        } else if verdict == AggregateVerdict::Failed {
                            prop_assert_eq!(found, ExitStatus::Failed(FailureClass::Verification));
                        } else {
                            prop_assert_eq!(found, ExitStatus::Success);
                        }
                    }
                }
            }
        }
    }
}
