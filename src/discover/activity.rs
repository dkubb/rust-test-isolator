//! Configuration activity with predicate evidence (ARCHITECTURE
//! Section 7.2).
//!
//! The ratified Kleene evaluator answers the three-valued question and
//! the index records which attribute decided a non-active answer. This
//! module joins the two into the model's [`CfgActivity`], whose
//! inactive and undecidable cases carry the predicate that explains
//! them: IDEA Section 3 refuses both rather than passing them
//! vacuously, so a refusal that could not say which gate caused it
//! would be an unusable diagnosis.
//!
//! Evidence is the exact source text of the deciding attribute, read
//! back from the parsed bytes, so it is a checked projection of the
//! source rather than a re-rendering of the syntax tree. A non-active
//! outcome that carries no readable evidence fails closed rather than
//! inventing a predicate.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible evidence reading is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 4.2 names the model type; the bridge keeps the documented spelling"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]

use crate::failure::FailureClass;
use crate::model::function::{CfgActivity, MAX_PREDICATE_BYTES, PredicateEvidence};
use crate::source::config::Activity;
use core::error;
use core::fmt;
use core::ops::Range;

/// One failure while explaining a configuration outcome.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the evidence refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A non-active outcome named no deciding attribute.
    MissingEvidence {
        /// The function the outcome describes.
        qualified: String,
        /// The rendered outcome.
        outcome: &'static str,
    },
    /// The deciding attribute's span does not address readable source.
    UnreadableEvidence {
        /// The function the outcome describes.
        qualified: String,
        /// The unreadable span.
        span: Range<usize>,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        FailureClass::Discovery
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingEvidence { qualified, outcome } => write!(
                f,
                "{qualified} is {outcome} but names no deciding configuration gate"
            ),
            Self::UnreadableEvidence { qualified, span } => write!(
                f,
                "the configuration gate of {qualified} at {}..{} is not readable source",
                span.start, span.end
            ),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// The model activity one evaluated outcome and its deciding gate
/// describe.
///
/// # Errors
///
/// Returns an error when a non-active outcome names no deciding gate
/// or that gate's span does not address readable source.
#[inline]
pub fn cfg_activity(
    activity: Activity,
    evidence: Option<&Range<usize>>,
    source: &str,
    qualified: &str,
) -> Result<CfgActivity, Error> {
    match activity {
        Activity::Active => Ok(CfgActivity::Active),
        Activity::Inactive => Ok(CfgActivity::Inactive {
            predicate: predicate(evidence, source, qualified, "inactive")?,
        }),
        Activity::Unknown => Ok(CfgActivity::Unsupported {
            predicate: predicate(evidence, source, qualified, "undecidable")?,
        }),
    }
}

/// The recorded predicate of one deciding gate.
fn predicate(
    evidence: Option<&Range<usize>>,
    source: &str,
    qualified: &str,
    outcome: &'static str,
) -> Result<PredicateEvidence, Error> {
    let span = evidence.ok_or_else(|| Error::MissingEvidence {
        qualified: qualified.to_owned(),
        outcome,
    })?;
    let unreadable = || Error::UnreadableEvidence {
        qualified: qualified.to_owned(),
        span: span.clone(),
    };
    let text = source.get(span.clone()).ok_or_else(unreadable)?;
    // A predicate longer than the model's evidence bound is kept as
    // its longest character-aligned prefix: the bound is a rendering
    // limit, not a reason to lose the refusal.
    let bounded = if text.len() <= MAX_PREDICATE_BYTES {
        text
    } else {
        let end = text
            .char_indices()
            .map(|(offset, _character)| offset)
            .take_while(|offset| *offset <= MAX_PREDICATE_BYTES)
            .last()
            .unwrap_or_default();
        text.get(..end).unwrap_or_default()
    };
    PredicateEvidence::new(bounded).map_err(|_error| unreadable())
}

#[cfg(test)]
/// Activity-evidence tests: the model outcome each evaluated gate
/// produces and the refusals that keep an unexplained outcome from
/// existing, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::panic,
    reason = "let-else destructuring in tests refuses with a panic by design"
)]
mod tests {
    mod cfg_activity {
        use super::super::cfg_activity;
        use crate::failure::FailureClass;
        use crate::model::function::CfgActivity;
        use crate::source::config::Activity;
        use core::ops::Range;

        /// The source every test reads evidence from.
        const SOURCE: &str = "#[cfg(windows)]\nfn when_windows() {}\n";

        /// The span of the gate in [`SOURCE`].
        const GATE: Range<usize> = 0..15;

        #[test]
        fn reports_an_active_outcome_without_evidence() {
            let activity = cfg_activity(Activity::Active, None, SOURCE, "when_windows")
                .expect("an active outcome must explain itself");
            assert_eq!(activity, CfgActivity::Active);
        }

        #[test]
        fn carries_the_deciding_predicate_of_an_inactive_outcome() {
            let activity = cfg_activity(Activity::Inactive, Some(&GATE), SOURCE, "when_windows")
                .expect("an inactive outcome must carry evidence");
            let CfgActivity::Inactive { predicate } = activity else {
                panic!("the outcome must be inactive");
            };
            assert_eq!(predicate.text(), "#[cfg(windows)]");
        }

        #[test]
        fn carries_the_deciding_predicate_of_an_undecidable_outcome() {
            let activity = cfg_activity(Activity::Unknown, Some(&GATE), SOURCE, "when_windows")
                .expect("an undecidable outcome must carry evidence");
            let CfgActivity::Unsupported { predicate } = activity else {
                panic!("the outcome must be undecidable");
            };
            assert_eq!(predicate.text(), "#[cfg(windows)]");
        }

        #[test]
        fn refuses_a_non_active_outcome_with_no_deciding_gate() {
            let error = cfg_activity(Activity::Inactive, None, SOURCE, "when_windows")
                .expect_err("an unexplained outcome must fail closed");
            assert_eq!(error.class(), FailureClass::Discovery);
            assert!(
                error.to_string().contains("no deciding configuration gate"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_undecidable_outcome_with_no_deciding_gate() {
            cfg_activity(Activity::Unknown, None, SOURCE, "when_windows")
                .expect_err("an unexplained undecidable outcome must fail closed");
        }

        #[test]
        fn refuses_a_gate_span_outside_the_source() {
            let error = cfg_activity(Activity::Inactive, Some(&(0..999)), SOURCE, "when_windows")
                .expect_err("an unreadable span must fail closed");
            assert!(
                error.to_string().contains("not readable source"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_empty_gate_span() {
            cfg_activity(Activity::Inactive, Some(&(0..0)), SOURCE, "when_windows")
                .expect_err("empty predicate evidence must fail closed");
        }
    }

    mod evidence_bound {
        use super::super::cfg_activity;
        use crate::model::function::{CfgActivity, MAX_PREDICATE_BYTES};
        use crate::source::config::Activity;

        #[test]
        fn truncates_an_oversized_predicate_at_a_character_boundary() {
            let oversized = "\u{fc}".repeat(MAX_PREDICATE_BYTES);
            let activity = cfg_activity(
                Activity::Inactive,
                Some(&(0..oversized.len())),
                &oversized,
                "oversized",
            )
            .expect("an oversized predicate must still explain the refusal");
            let CfgActivity::Inactive { predicate } = activity else {
                panic!("the outcome must be inactive");
            };
            assert!(
                predicate.text().len() <= MAX_PREDICATE_BYTES,
                "the evidence bound must hold"
            );
            assert!(
                oversized.starts_with(predicate.text()),
                "the prefix must stay character-aligned"
            );
        }
    }
}
