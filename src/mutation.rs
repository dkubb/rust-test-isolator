//! Mutation identities and their source locations.

use crate::workspace::{SourcePath, TargetKind};

/// Mutation generator campaign supported by RTI.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::module_name_repetitions,
    reason = "MutationCampaign is the established public type name"
)]
pub enum MutationCampaign {
    /// Verus executable mutation campaign.
    #[verin(wire = "exec")]
    Exec,
    /// Ordinary Rust mutation campaign.
    #[verin(wire = "rust")]
    Rust,
}

/// Non-empty ASCII alphanumeric-or-hyphen mutation identifier accepted by the runner.
#[verin::domain(non_empty, each_char(ascii_alphanumeric | '-'))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MutantId(String);

/// One substitution advertised by the pinned mutation runner.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[expect(
    clippy::exhaustive_structs,
    reason = "the mutation protocol exposes every field to callers"
)]
pub struct Candidate {
    /// Generator that owns the substitution.
    pub campaign: MutationCampaign,
    /// Exclusive byte offset in the original source.
    pub end: usize,
    /// Workspace-relative source path.
    pub file: SourcePath,
    /// Owning function when supplied by the generator.
    pub function: Option<String>,
    /// Identifier accepted by the runner for this inventory.
    pub id: MutantId,
    /// Bytes the runner expects to replace.
    pub original: String,
    /// Cargo workspace package containing the source.
    pub package: String,
    /// Text inserted by the substitution.
    pub replacement: String,
    /// Inclusive byte offset in the original source.
    pub start: usize,
}

/// A selected candidate and its independently attributable test scopes.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[expect(
    clippy::exhaustive_structs,
    reason = "callers assemble the selected candidate, target and two suite scopes"
)]
pub struct Challenge {
    /// The exact substitution selected for execution.
    pub candidate: Candidate,
    /// Resolved allowed prefixes for external property `[[test]]` matching.
    #[serde(default)]
    pub external_property_prefixes: Vec<String>,
    /// Optional external `[[test]]` target supplying black-box property tests.
    #[serde(default)]
    pub external_property_target: Option<String>,
    /// Resolved allowed prefixes for external unit `[[test]]` matching.
    #[serde(default)]
    pub external_unit_prefixes: Vec<String>,
    /// Optional external `[[test]]` target supplying black-box unit tests.
    #[serde(default)]
    pub external_unit_target: Option<String>,
    /// Fully qualified property test module prefixes.
    pub property_prefixes: Vec<String>,
    /// Cargo target kind supplied by selection.
    pub target_kind: TargetKind,
    /// Compiled Cargo target owning the changed code.
    pub target_name: String,
    /// Fully qualified unit test module prefixes.
    pub unit_prefixes: Vec<String>,
    /// Whether the owning Cargo package enables Verus verification.
    #[serde(default)]
    pub verus_verified: bool,
}

impl Candidate {
    /// Build the verified byte substitution described by this candidate.
    ///
    /// # Errors
    ///
    /// Returns an error for a byte interval whose width differs from the original token, an empty interval, or an unchanged replacement.
    #[inline]
    pub fn substitution(&self) -> Result<crate::SourceSubstitution, String> {
        let Ok(span) = crate::EditSpan::try_new(self.start, self.end) else {
            return Err(format!(
                "invalid byte span {}..{} for {}",
                self.start, self.end, self.id
            ));
        };
        crate::SourceSubstitution::try_new(
            span,
            self.original.as_bytes().to_vec(),
            self.replacement.as_bytes().to_vec(),
        )
        .map_err(|error| match error {
            crate::SourceSubstitutionError::Unchanged => {
                format!("mutation {} leaves source unchanged", self.id)
            }
            crate::SourceSubstitutionError::WidthMismatch => {
                format!(
                    "invalid byte span {}..{} for {}",
                    self.start, self.end, self.id
                )
            }
        })
    }

    /// Confirm that this substitution can be passed to the in-place runner.
    ///
    /// # Errors
    ///
    /// Returns an error for a byte interval whose width differs from the original token, an empty interval, or an unchanged replacement.
    #[inline]
    pub fn validate(&self) -> Result<crate::EditSpan, String> {
        self.substitution().map(|substitution| *substitution.span())
    }
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "fixture IDs and campaigns are valid test literals"
    )]
    use super::{Candidate, MutantId, MutationCampaign, SourcePath};

    pub(super) fn validate(id: &str, campaign: &str) -> Result<(), String> {
        let Ok(parsed_id) = MutantId::try_new(id.to_owned()) else {
            return Err(format!("invalid ID {id}"));
        };
        let Ok(parsed_campaign) = MutationCampaign::parse(campaign) else {
            return Err(format!("unsupported {campaign} campaign"));
        };
        candidate_typed(parsed_id, parsed_campaign, 0, 1, "0", "1")
            .validate()
            .map(|_| ())
    }

    pub(super) fn validate_range(
        id: &str,
        campaign: MutationCampaign,
        start: usize,
        end: usize,
    ) -> Result<(), String> {
        candidate(id, campaign, start, end, "0", "1")
            .validate()
            .map(|_| ())
    }

    pub(super) fn candidate(
        id: &str,
        campaign: MutationCampaign,
        start: usize,
        end: usize,
        original: &str,
        replacement: &str,
    ) -> Candidate {
        candidate_typed(
            MutantId::try_new(id.to_owned()).expect("valid fixture mutant ID"),
            campaign,
            start,
            end,
            original,
            replacement,
        )
    }

    fn candidate_typed(
        id: MutantId,
        campaign: MutationCampaign,
        start: usize,
        end: usize,
        original: &str,
        replacement: &str,
    ) -> Candidate {
        Candidate {
            campaign,
            end,
            file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid fixture source path"),
            function: None,
            id,
            original: original.to_owned(),
            package: "sample".into(),
            replacement: replacement.to_owned(),
            start,
        }
    }
}

#[cfg(test)]
mod tests {
    mod candidate {
        mod substitution {
            #![expect(
                clippy::expect_used,
                reason = "valid fixture substitutions must succeed"
            )]
            use super::super::super::MutationCampaign;
            use super::super::super::test_support::candidate;

            #[test]
            fn builds_validated_substitution_and_maps_span_and_unchanged_errors() {
                let valid = candidate("S-1", MutationCampaign::Rust, 2, 4, "ab", "cd");
                let sub = valid.substitution().expect("valid substitution");
                assert_eq!(sub.span().range(), 2..4);
                assert_eq!(sub.original(), b"ab");
                assert_eq!(sub.replacement(), b"cd");

                assert_eq!(
                    candidate("S-1", MutationCampaign::Rust, 2, 4, "ab", "ab")
                        .substitution()
                        .err(),
                    Some("mutation S-1 leaves source unchanged".to_owned())
                );
                assert_eq!(
                    candidate("S-1", MutationCampaign::Rust, 2, 3, "ab", "cd")
                        .substitution()
                        .err(),
                    Some("invalid byte span 2..3 for S-1".to_owned())
                );
                assert_eq!(
                    candidate("S-1", MutationCampaign::Rust, 4, 4, "", "cd")
                        .substitution()
                        .err(),
                    Some("invalid byte span 4..4 for S-1".to_owned())
                );
            }
        }

        mod validate {
            use super::super::super::MutationCampaign;

            #[test]
            fn admits_multibyte_substitutions_at_the_advertised_bounds() {
                use super::super::super::test_support::candidate;
                use crate::{FunctionSpan, contains_edit};

                let item = candidate("edge", MutationCampaign::Rust, 3, 5, "\u{e9}", "e");
                let span = item.validate().ok();
                for (start, end, included) in [
                    (3, 5, true),
                    (2, 5, true),
                    (3, 6, true),
                    (3, 4, false),
                    (4, 5, false),
                ] {
                    let actual = FunctionSpan::new(start, end)
                        .zip(span)
                        .is_some_and(|(function, edit)| contains_edit(function, edit));
                    assert_eq!(actual, included);
                }
                assert_eq!(
                    candidate("edge", MutationCampaign::Rust, 3, 5, "\u{e9}", "\u{e9}")
                        .validate()
                        .err(),
                    Some("mutation edge leaves source unchanged".to_owned())
                );
                assert_eq!(
                    candidate("edge", MutationCampaign::Rust, 3, 4, "\u{e9}", "e")
                        .validate()
                        .err(),
                    Some("invalid byte span 3..4 for edge".to_owned())
                );
            }

            #[test]
            fn requires_nonempty_ranges_of_the_original_width() {
                use super::super::super::test_support::validate_range;
                assert_eq!(validate_range("D-2", MutationCampaign::Rust, 0, 1), Ok(()));
                assert_eq!(
                    validate_range("D-2", MutationCampaign::Rust, usize::MAX - 1, usize::MAX),
                    Ok(())
                );
                for (start, end) in [
                    (0, 0),
                    (usize::MAX, usize::MAX),
                    (1, 0),
                    (usize::MAX, 0),
                    (0, usize::MAX),
                ] {
                    assert_eq!(
                        validate_range("D-2", MutationCampaign::Rust, start, end),
                        Err(format!("invalid byte span {start}..{end} for D-2"))
                    );
                }
            }

            #[test]
            fn rejects_unusable_ids_and_campaigns() {
                use super::super::super::test_support::validate;
                for campaign in ["exec", "rust"] {
                    for id in ["VM-76", "-", "x", "3"] {
                        assert_eq!(validate(id, campaign), Ok(()));
                    }
                    for id in ["", " ", "/", "..", "\u{f1}"] {
                        assert_eq!(validate(id, campaign), Err(format!("invalid ID {id}")));
                    }
                }
                for campaign in ["", "manual", "Exec"] {
                    assert_eq!(
                        validate("VM-76", campaign),
                        Err(format!("unsupported {campaign} campaign"))
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod candidate {
        mod substitution {
            #![expect(
                clippy::expect_used,
                reason = "generated valid substitutions must succeed"
            )]
            use super::super::super::test_support::candidate;
            use super::super::super::{MutantId, MutationCampaign};
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 16, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn preserves_span_and_rejects_unchanged_or_mismatched_spans(
                    id in any::<MutantId>(),
                    campaign in any::<MutationCampaign>(),
                    original in "[a-z]{1,8}",
                    offset in 0..=u16::MAX,
                ) {
                    let start = usize::from(offset);
                    let Some(end) = start.checked_add(original.len()) else {
                        return Err(TestCaseError::fail("range overflow"));
                    };
                    let changed = format!("{original}!");
                    let ok = candidate(id.as_inner(), campaign, start, end, &original, &changed)
                        .substitution()
                        .expect("valid substitution");
                    prop_assert_eq!(ok.span().range(), start..end);
                    prop_assert_eq!(ok.original(), original.as_bytes());
                    prop_assert_eq!(ok.replacement(), changed.as_bytes());

                    let unchanged = candidate(id.as_inner(), campaign, start, end, &original, &original);
                    prop_assert_eq!(
                        unchanged.substitution().err(),
                        Some(format!("mutation {id} leaves source unchanged"))
                    );
                    let empty_span = candidate(id.as_inner(), campaign, start, start, &original, &changed);
                    prop_assert_eq!(
                        empty_span.substitution().err(),
                        Some(format!("invalid byte span {start}..{start} for {id}"))
                    );
                    let short_end = end.checked_sub(1).unwrap_or(start);
                    let bad_width = candidate(id.as_inner(), campaign, start, short_end, &original, &changed);
                    prop_assert_eq!(
                        bad_width.substitution().err(),
                        Some(format!("invalid byte span {start}..{short_end} for {id}"))
                    );
                }
            }
        }

        mod validate {
            use super::super::super::{MutantId, MutationCampaign};
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;
            proptest! {
                #![proptest_config(ProptestConfig { cases: 12, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn accepts_only_ranges_covering_the_original_bytes(start in any::<usize>(), end in any::<usize>()) {
                    for (left, right) in [(start, end), (end, start), (start, start), (0, usize::MAX),(0,1),(usize::MAX-1,usize::MAX)] {
                        let result = super::super::super::test_support::validate_range("M-1", MutationCampaign::Exec, left, right);
                        let expected = if left.checked_add(1)==Some(right) { Ok(()) } else { Err(format!("invalid byte span {left}..{right} for M-1")) };
                        prop_assert_eq!(result, expected);
                    }
                }
                #[test]
                fn a_substitution_must_change_the_original_utf8_bytes(id in any::<MutantId>(), campaign in any::<MutationCampaign>(), original in ".{1,12}", offset in 0..=u16::MAX) {
                    use super::super::super::test_support::candidate;
                    use crate::{FunctionSpan,contains_edit};
                    let start=usize::from(offset);
                    let Some(end)=start.checked_add(original.len()) else {return Err(TestCaseError::fail("fixture range overflow"));};
                    let same=candidate(id.as_inner(),campaign,start,end,&original,&original);
                    prop_assert_eq!(same.validate().err(),Some(format!("mutation {id} leaves source unchanged")));
                    let changed=candidate(id.as_inner(),campaign,start,end,&original,"");
                    let span=changed.validate().ok();
                    let matched=FunctionSpan::new(start,end).zip(span).is_some_and(|(owner,edit)|contains_edit(owner,edit));
                    prop_assert!(matched);
                }
                #[test]
                fn matches_the_runner_protocol(id in prop_oneof!["[-a-zA-Z0-9]{0,12}", ".{0,8}"], supported in prop_oneof![Just("rust"),Just("exec")], other in "[A-Z]{1,8}") {
                    for text in ["", "-", "a", "!", id.as_str()] {
                        let valid = !text.is_empty() && text.chars().all(|character| character.is_ascii_alphanumeric() || character == '-');
                        for campaign in [supported, other.as_str()] {
                            let result = super::super::super::test_support::validate(text, campaign);
                            let expected = if !valid { Err(format!("invalid ID {text}")) } else if campaign == other.as_str() { Err(format!("unsupported {campaign} campaign")) } else { Ok(()) };
                            prop_assert_eq!(result, expected);
                        }
                    }
                }
            }
        }
    }
}
