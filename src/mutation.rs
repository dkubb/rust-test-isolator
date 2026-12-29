//! Mutation identities and their source locations.

extern crate alloc;

use crate::selection::TestPrefix;
use crate::workspace::{ExternalTestTarget, PackageName, SourcePath, TargetKind, TargetName};
use crate::{EditSpan, SourceSubstitution, SourceSubstitutionError};
use alloc::collections::BTreeSet;
use alloc::sync::Arc;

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

/// Wire representation of one substitution advertised by the pinned mutation runner.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct RawCandidate {
    /// Generator that owns the substitution.
    campaign: MutationCampaign,
    /// Exclusive byte offset in the original source.
    end: usize,
    /// Workspace-relative source path.
    file: SourcePath,
    /// Owning function when supplied by the generator.
    function: Option<String>,
    /// Identifier accepted by the runner for this inventory.
    id: MutantId,
    /// Bytes the runner expects to replace.
    original: String,
    /// Cargo workspace package containing the source.
    package: PackageName,
    /// Text inserted by the substitution.
    replacement: String,
    /// Inclusive byte offset in the original source.
    start: usize,
}

/// One validated substitution advertised by the pinned mutation runner.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(try_from = "RawCandidate", into = "RawCandidate")]
pub struct Candidate {
    /// Generator that owns the substitution.
    pub campaign: MutationCampaign,
    /// Workspace-relative source path.
    pub file: SourcePath,
    /// Owning function when supplied by the generator.
    pub function: Option<String>,
    /// Identifier accepted by the runner for this inventory.
    pub id: MutantId,
    /// Cargo workspace package containing the source.
    pub package: PackageName,
    /// Validated non-empty, non-trivial byte substitution at the candidate's edit span.
    pub substitution: Arc<SourceSubstitution>,
}

/// Failure validating a mutation candidate's byte span or substitution.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CandidateError {
    /// Byte interval is empty, inverted, or disagrees with the original bytes' length.
    #[error("invalid byte span {start}..{end} for {id}")]
    InvalidByteSpan {
        /// Exclusive byte offset advertised by the candidate.
        end: usize,
        /// Candidate mutation identifier.
        id: MutantId,
        /// Inclusive byte offset advertised by the candidate.
        start: usize,
    },
    /// Replacement bytes are identical to the original bytes.
    #[error("mutation {id} leaves source unchanged")]
    Unchanged {
        /// Candidate mutation identifier.
        id: MutantId,
    },
}

/// Resolved allowed prefixes for an external `[[test]]` target.
///
/// The owning [`Challenge`] slot (`external_unit` or `external_property`) fixes the
/// [`ExternalTestTarget`] so target-slot inversion is unrepresentable. An empty prefix
/// set is valid and directs execution to fall back to the challenge's default suite prefixes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExternalSuiteScope {
    /// Canonical deduplicated allowed prefixes for external `[[test]]` matching.
    prefixes: BTreeSet<TestPrefix>,
}

/// Failure decoding a wire [`Challenge`] record.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ChallengeError {
    /// External target field named the opposite suite class.
    #[error("external {expected} target slot cannot hold {actual}")]
    MismatchedExternalTarget {
        /// External test target supplied on the wire.
        actual: ExternalTestTarget,
        /// External test target required by the slot.
        expected: ExternalTestTarget,
    },
}

/// Wire representation of [`Challenge`] preserving the flat JSON contract.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct RawChallenge {
    /// The exact substitution selected for execution.
    candidate: Candidate,
    /// Resolved allowed prefixes for external property `[[test]]` matching.
    #[serde(default)]
    external_property_prefixes: Vec<TestPrefix>,
    /// Optional external `[[test]]` target supplying black-box property tests.
    #[serde(default)]
    external_property_target: Option<ExternalTestTarget>,
    /// Resolved allowed prefixes for external unit `[[test]]` matching.
    #[serde(default)]
    external_unit_prefixes: Vec<TestPrefix>,
    /// Optional external `[[test]]` target supplying black-box unit tests.
    #[serde(default)]
    external_unit_target: Option<ExternalTestTarget>,
    /// Fully qualified property test module prefixes.
    property_prefixes: Vec<TestPrefix>,
    /// Cargo target kind supplied by selection.
    target_kind: TargetKind,
    /// Compiled Cargo target owning the changed code.
    target_name: TargetName,
    /// Fully qualified unit test module prefixes.
    unit_prefixes: Vec<TestPrefix>,
    /// Whether the owning Cargo package enables Verus verification.
    #[serde(default)]
    verus_verified: bool,
}

/// A selected candidate and its independently attributable test scopes.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(try_from = "RawChallenge", into = "RawChallenge")]
pub struct Challenge {
    /// The exact substitution selected for execution.
    pub candidate: Candidate,
    /// Active external `[[test]]` property suite scope when the package defines `tests/property`.
    pub external_property: Option<ExternalSuiteScope>,
    /// Active external `[[test]]` unit suite scope when the package defines `tests/unit`.
    pub external_unit: Option<ExternalSuiteScope>,
    /// Fully qualified property test module prefixes.
    pub property_prefixes: Vec<TestPrefix>,
    /// Cargo target kind supplied by selection.
    pub target_kind: TargetKind,
    /// Compiled Cargo target owning the changed code.
    pub target_name: TargetName,
    /// Fully qualified unit test module prefixes.
    pub unit_prefixes: Vec<TestPrefix>,
    /// Whether the owning Cargo package enables Verus verification.
    pub verus_verified: bool,
}

impl ExternalSuiteScope {
    /// Construct an external suite scope from its canonical deduplicated allowed prefixes.
    #[must_use]
    #[inline]
    pub const fn new(prefixes: BTreeSet<TestPrefix>) -> Self {
        Self { prefixes }
    }

    /// Canonical deduplicated allowed prefixes for matching tests in this external target.
    #[must_use]
    #[inline]
    pub const fn prefixes(&self) -> &BTreeSet<TestPrefix> {
        &self.prefixes
    }
}

impl TryFrom<RawCandidate> for Candidate {
    type Error = CandidateError;

    #[inline]
    fn try_from(raw: RawCandidate) -> Result<Self, Self::Error> {
        build_substitution(&raw.id, raw.start, raw.end, raw.original, raw.replacement).map(
            |substitution| Self {
                campaign: raw.campaign,
                file: raw.file,
                function: raw.function,
                id: raw.id,
                package: raw.package,
                substitution: Arc::new(substitution),
            },
        )
    }
}

impl From<Candidate> for RawCandidate {
    fn from(candidate: Candidate) -> Self {
        let span = candidate.substitution.span();
        Self {
            campaign: candidate.campaign,
            end: *span.end(),
            file: candidate.file,
            function: candidate.function,
            id: candidate.id,
            original: candidate.substitution.original().clone(),
            package: candidate.package,
            replacement: candidate.substitution.replacement().clone(),
            start: *span.start(),
        }
    }
}

impl TryFrom<RawChallenge> for Challenge {
    type Error = ChallengeError;

    #[inline]
    fn try_from(raw: RawChallenge) -> Result<Self, Self::Error> {
        let external_unit = match decode_external_scope(
            ExternalTestTarget::Unit,
            raw.external_unit_target,
            raw.external_unit_prefixes,
        ) {
            Ok(scope) => scope,
            Err(error) => return Err(error),
        };
        let external_property = match decode_external_scope(
            ExternalTestTarget::Property,
            raw.external_property_target,
            raw.external_property_prefixes,
        ) {
            Ok(scope) => scope,
            Err(error) => return Err(error),
        };
        Ok(Self {
            candidate: raw.candidate,
            external_property,
            external_unit,
            property_prefixes: raw.property_prefixes,
            target_kind: raw.target_kind,
            target_name: raw.target_name,
            unit_prefixes: raw.unit_prefixes,
            verus_verified: raw.verus_verified,
        })
    }
}

impl From<Challenge> for RawChallenge {
    fn from(challenge: Challenge) -> Self {
        let (external_unit_target, external_unit_prefixes) = challenge.external_unit.map_or_else(
            || (None, Vec::new()),
            |scope| {
                (
                    Some(ExternalTestTarget::Unit),
                    scope.prefixes().iter().cloned().collect(),
                )
            },
        );
        let (external_property_target, external_property_prefixes) =
            challenge.external_property.map_or_else(
                || (None, Vec::new()),
                |scope| {
                    (
                        Some(ExternalTestTarget::Property),
                        scope.prefixes().iter().cloned().collect(),
                    )
                },
            );
        Self {
            candidate: challenge.candidate,
            external_property_prefixes,
            external_property_target,
            external_unit_prefixes,
            external_unit_target,
            property_prefixes: challenge.property_prefixes,
            target_kind: challenge.target_kind,
            target_name: challenge.target_name,
            unit_prefixes: challenge.unit_prefixes,
            verus_verified: challenge.verus_verified,
        }
    }
}

/// Validate a flat wire external target and prefix list against its owning suite slot.
///
/// Legacy `campaign.json` payloads emitted non-empty `external_*_prefixes` even when the
/// corresponding `external_*_target` was `null`; those inactive prefixes normalize to `None`.
fn decode_external_scope(
    expected: ExternalTestTarget,
    target: Option<ExternalTestTarget>,
    prefixes: Vec<TestPrefix>,
) -> Result<Option<ExternalSuiteScope>, ChallengeError> {
    match target {
        Some(actual) if actual == expected => Ok(Some(ExternalSuiteScope::new(
            prefixes.into_iter().collect(),
        ))),
        Some(actual) => Err(ChallengeError::MismatchedExternalTarget { actual, expected }),
        None => Ok(None),
    }
}

/// Validate a byte interval and UTF-8 substitution for one mutant identifier.
pub(crate) fn build_substitution(
    id: &MutantId,
    start: usize,
    end: usize,
    original: String,
    replacement: String,
) -> Result<SourceSubstitution, CandidateError> {
    let Ok(span) = EditSpan::try_new(start, end) else {
        return Err(CandidateError::InvalidByteSpan {
            end,
            id: id.clone(),
            start,
        });
    };
    SourceSubstitution::new(span, original, replacement).map_err(|error| match error {
        SourceSubstitutionError::Unchanged => CandidateError::Unchanged { id: id.clone() },
        SourceSubstitutionError::WidthMismatch => CandidateError::InvalidByteSpan {
            end,
            id: id.clone(),
            start,
        },
    })
}

#[cfg(test)]
mod test_support {
    use super::{Candidate, RawCandidate};
    use serde_json::{Value, json};

    pub(super) fn raw_candidate_json(
        id: &str,
        campaign: &str,
        start: usize,
        end: usize,
        original: &str,
        replacement: &str,
    ) -> Value {
        json!({
            "campaign": campaign,
            "end": end,
            "file": "src/lib.rs",
            "function": Value::Null,
            "id": id,
            "original": original,
            "package": "sample",
            "replacement": replacement,
            "start": start,
        })
    }

    pub(super) fn decode(
        id: &str,
        campaign: &str,
        start: usize,
        end: usize,
        original: &str,
        replacement: &str,
    ) -> Result<Candidate, serde_json::Error> {
        serde_json::from_value(raw_candidate_json(
            id,
            campaign,
            start,
            end,
            original,
            replacement,
        ))
    }

    pub(super) fn raw_candidate(
        id: &str,
        campaign: &str,
        start: usize,
        end: usize,
        original: &str,
        replacement: &str,
    ) -> Result<RawCandidate, serde_json::Error> {
        serde_json::from_value(raw_candidate_json(
            id,
            campaign,
            start,
            end,
            original,
            replacement,
        ))
    }
}

#[cfg(test)]
mod tests {
    mod build_substitution {
        #![expect(
            clippy::expect_used,
            reason = "fixed valid identifiers construct build_substitution test fixtures"
        )]
        use super::super::{CandidateError, MutantId, build_substitution};

        #[test]
        fn accepts_valid_multibyte_utf8_substitution() {
            let id = MutantId::try_new(String::from("M-1")).expect("valid id");

            let sub = build_substitution(&id, 3, 5, String::from("\u{e9}"), String::from("e"))
                .expect("valid multibyte substitution");

            assert_eq!(sub.span().range(), 3..5);
            assert_eq!(sub.original(), "\u{e9}");
            assert_eq!(sub.replacement(), "e");
        }

        #[test]
        fn rejects_empty_span() {
            let id = MutantId::try_new(String::from("M-1")).expect("valid id");

            let err = build_substitution(&id, 4, 4, String::new(), String::from("x"))
                .expect_err("empty span must fail");

            assert_eq!(
                err,
                CandidateError::InvalidByteSpan {
                    end: 4,
                    id,
                    start: 4,
                }
            );
        }

        #[test]
        fn rejects_inverted_span() {
            let id = MutantId::try_new(String::from("M-1")).expect("valid id");

            let err = build_substitution(&id, 5, 3, String::from("ab"), String::from("cd"))
                .expect_err("inverted span must fail");

            assert_eq!(
                err,
                CandidateError::InvalidByteSpan {
                    end: 3,
                    id,
                    start: 5,
                }
            );
        }

        #[test]
        fn rejects_width_mismatch_span() {
            let id = MutantId::try_new(String::from("M-1")).expect("valid id");

            let err = build_substitution(&id, 3, 4, String::from("\u{e9}"), String::from("e"))
                .expect_err("width mismatch must fail");

            assert_eq!(
                err,
                CandidateError::InvalidByteSpan {
                    end: 4,
                    id,
                    start: 3,
                }
            );
        }

        #[test]
        fn rejects_identical_replacement() {
            let id = MutantId::try_new(String::from("M-1")).expect("valid id");

            let err = build_substitution(&id, 3, 5, String::from("\u{e9}"), String::from("\u{e9}"))
                .expect_err("identical replacement must fail");

            assert_eq!(err, CandidateError::Unchanged { id });
        }
    }

    mod candidate {
        mod try_from {
            mod raw_candidate {
                #![expect(
                    clippy::expect_used,
                    reason = "valid fixture candidates must decode cleanly"
                )]
                use super::super::super::super::test_support::{decode, raw_candidate};
                use super::super::super::super::{
                    Candidate, CandidateError, MutantId, MutationCampaign,
                };
                use crate::{FunctionSpan, contains_edit};

                #[test]
                fn decodes_multibyte_candidate_at_advertised_bounds() {
                    let raw = raw_candidate("edge", "rust", 3, 5, "\u{e9}", "e")
                        .expect("valid raw candidate");

                    let item = Candidate::try_from(raw).expect("valid candidate");

                    assert_eq!(item.campaign, MutationCampaign::Rust);
                    assert_eq!(item.id.as_inner(), "edge");
                    assert_eq!(item.file.as_inner(), "src/lib.rs");
                    assert_eq!(item.package.as_inner(), "sample");
                    assert_eq!(item.function, None);
                    assert_eq!(item.substitution.span().range(), 3..5);
                    assert_eq!(item.substitution.original(), "\u{e9}");
                    assert_eq!(item.substitution.replacement(), "e");
                    let span = *item.substitution.span();
                    for (start, end, included) in [
                        (3, 5, true),
                        (2, 5, true),
                        (3, 6, true),
                        (3, 4, false),
                        (4, 5, false),
                    ] {
                        let actual = FunctionSpan::new(start, end)
                            .is_some_and(|function| contains_edit(function, span));
                        assert_eq!(actual, included);
                    }
                }

                #[test]
                fn rejects_unchanged_substitution() {
                    let raw = raw_candidate("edge", "rust", 3, 5, "\u{e9}", "\u{e9}")
                        .expect("valid raw candidate");
                    let expected_id = MutantId::try_new(String::from("edge")).expect("valid id");

                    let err = Candidate::try_from(raw).expect_err("unchanged substitution");

                    assert_eq!(err, CandidateError::Unchanged { id: expected_id });
                    assert_eq!(err.to_string(), "mutation edge leaves source unchanged");
                }

                #[test]
                fn rejects_mismatched_multibyte_width() {
                    let raw = raw_candidate("edge", "rust", 3, 4, "\u{e9}", "e")
                        .expect("valid raw candidate");
                    let expected_id = MutantId::try_new(String::from("edge")).expect("valid id");

                    let err = Candidate::try_from(raw).expect_err("mismatched multibyte width");

                    assert_eq!(
                        err,
                        CandidateError::InvalidByteSpan {
                            end: 4,
                            id: expected_id,
                            start: 3,
                        }
                    );
                    assert_eq!(err.to_string(), "invalid byte span 3..4 for edge");
                }

                #[test]
                fn admits_zero_based_span() {
                    let lower = raw_candidate("D-2", "rust", 0, 1, "0", "1").expect("lower raw");

                    let candidate = Candidate::try_from(lower).expect("valid zero-based span");

                    assert_eq!(candidate.substitution.span().range(), 0..1);
                }

                #[test]
                fn admits_upper_boundary_span() {
                    let upper = raw_candidate("D-2", "rust", usize::MAX - 1, usize::MAX, "0", "1")
                        .expect("upper raw");

                    let candidate = Candidate::try_from(upper).expect("valid max-bound span");

                    assert_eq!(
                        candidate.substitution.span().range(),
                        (usize::MAX - 1)..usize::MAX
                    );
                }

                #[test]
                fn rejects_empty_inverted_and_oversized_spans() {
                    let expected_id = MutantId::try_new(String::from("D-2")).expect("valid id");
                    for (start, end) in [
                        (0, 0),
                        (usize::MAX, usize::MAX),
                        (1, 0),
                        (usize::MAX, 0),
                        (0, usize::MAX),
                    ] {
                        let raw = raw_candidate("D-2", "rust", start, end, "0", "1")
                            .expect("valid raw candidate");
                        let err = Candidate::try_from(raw).expect_err("invalid byte span");
                        assert_eq!(
                            err,
                            CandidateError::InvalidByteSpan {
                                end,
                                id: expected_id.clone(),
                                start,
                            }
                        );
                    }
                }

                #[test]
                fn rejects_unusable_wire_ids_with_field_error() {
                    for campaign in ["exec", "rust"] {
                        for id in ["VM-76", "-", "x", "3"] {
                            let parsed =
                                decode(id, campaign, 0, 1, "0", "1").expect("valid candidate");
                            assert_eq!(parsed.id.as_inner(), id);
                        }
                        for (bad_id, fragment) in [
                            ("", "must not be empty"),
                            (" ", "invalid character"),
                            ("/", "invalid character"),
                            ("..", "invalid character"),
                            ("\u{f1}", "invalid character"),
                        ] {
                            let err =
                                decode(bad_id, campaign, 0, 1, "0", "1").expect_err("invalid id");
                            assert!(err.to_string().contains(fragment), "id {bad_id:?}: {err}");
                        }
                    }
                }

                #[test]
                fn rejects_unsupported_wire_campaigns_with_expected_variants() {
                    for (campaign, expected) in [
                        ("", r#"unrecognized closed-set wire value """#),
                        ("Exec", r#"unrecognized closed-set wire value "Exec""#),
                        ("manual", "string byte length exceeds ingress cap"),
                    ] {
                        let err =
                            decode("VM-76", campaign, 0, 1, "0", "1").expect_err("bad campaign");
                        assert_eq!(err.to_string(), expected);
                    }
                }
            }
        }
    }

    mod raw_candidate {
        mod from {
            mod candidate {
                #![expect(
                    clippy::expect_used,
                    reason = "valid fixture candidates must serialize cleanly"
                )]
                use super::super::super::super::test_support::raw_candidate_json;
                use super::super::super::super::{Candidate, RawCandidate};

                #[test]
                fn encodes_exact_nine_field_wire_json() {
                    let wire = raw_candidate_json("edge", "rust", 3, 5, "\u{e9}", "e");
                    let candidate: Candidate =
                        serde_json::from_value(wire.clone()).expect("valid candidate");

                    let raw = RawCandidate::from(candidate);
                    let encoded = serde_json::to_value(&raw).expect("serialize raw candidate");

                    assert_eq!(encoded, wire);
                }
            }
        }
    }

    mod external_suite_scope {
        mod new {
            #![expect(clippy::expect_used, reason = "fixture prefixes are valid literals")]
            use super::super::super::ExternalSuiteScope;
            use super::super::super::alloc::collections::BTreeSet;
            use crate::selection::TestPrefix;

            #[test]
            fn constructs_empty_scope_for_default_fallback() {
                let scope = ExternalSuiteScope::new(BTreeSet::new());

                assert_eq!(scope.prefixes(), &BTreeSet::new());
            }

            #[test]
            fn preserves_canonical_sorted_prefix_set() {
                let first =
                    TestPrefix::try_new(String::from("ops::is_pos::")).expect("valid prefix");
                let second = TestPrefix::try_new(String::from("ops::tests::is_pos::"))
                    .expect("valid prefix");
                let prefixes = BTreeSet::from([second.clone(), first.clone()]);

                let scope = ExternalSuiteScope::new(prefixes.clone());

                assert_eq!(scope.prefixes(), &prefixes);
                assert_eq!(
                    scope.prefixes().iter().collect::<Vec<_>>(),
                    [&first, &second]
                );
            }
        }

        mod prefixes {
            #![expect(clippy::expect_used, reason = "fixture prefixes are valid literals")]
            use super::super::super::ExternalSuiteScope;
            use super::super::super::alloc::collections::BTreeSet;
            use crate::selection::TestPrefix;

            #[test]
            fn exposes_deduplicated_prefixes_in_canonical_order() {
                let alpha = TestPrefix::try_new(String::from("a::b::")).expect("valid prefix");
                let gamma = TestPrefix::try_new(String::from("c::")).expect("valid prefix");
                let scope = ExternalSuiteScope::new(BTreeSet::from([gamma.clone(), alpha.clone()]));

                let observed: Vec<&TestPrefix> = scope.prefixes().iter().collect();

                assert_eq!(observed, [&alpha, &gamma]);
            }
        }
    }

    mod challenge {
        mod try_from {
            mod raw_challenge {
                #![expect(
                    clippy::expect_used,
                    reason = "fixture challenge payloads must construct and decode cleanly"
                )]
                use super::super::super::super::alloc::collections::BTreeSet;
                use super::super::super::super::test_support::raw_candidate_json;
                use super::super::super::super::{
                    Challenge, ChallengeError, ExternalSuiteScope, RawChallenge,
                };
                use crate::selection::TestPrefix;
                use crate::workspace::ExternalTestTarget;
                use serde_json::{Value, json};

                fn legacy_flat_challenge(extra: &[(&str, Value)]) -> Value {
                    let mut map = serde_json::Map::new();
                    let _c = map.insert(
                        String::from("candidate"),
                        raw_candidate_json("M-1", "rust", 0, 1, "0", "1"),
                    );
                    let _p =
                        map.insert(String::from("property_prefixes"), json!(["proptests::f::"]));
                    let _k = map.insert(String::from("target_kind"), json!("lib"));
                    let _n = map.insert(String::from("target_name"), json!("sample"));
                    let _u = map.insert(String::from("unit_prefixes"), json!(["tests::f::"]));
                    for entry in extra {
                        let _prev = map.insert(entry.0.to_owned(), entry.1.clone());
                    }
                    Value::Object(map)
                }

                #[test]
                fn decodes_legacy_flat_json_without_external_fields() {
                    let raw: RawChallenge =
                        serde_json::from_value(legacy_flat_challenge(&[])).expect("valid raw");

                    let challenge = Challenge::try_from(raw).expect("valid challenge");

                    assert_eq!(challenge.external_unit, None);
                    assert_eq!(challenge.external_property, None);
                    assert!(!challenge.verus_verified);
                }

                #[test]
                fn decodes_and_deduplicates_flat_external_unit_and_property_scopes() {
                    let raw: RawChallenge = serde_json::from_value(legacy_flat_challenge(&[
                        ("external_unit_target", json!("unit")),
                        (
                            "external_unit_prefixes",
                            json!(["ops::tests::f::", "ops::f::", "ops::f::"]),
                        ),
                        ("external_property_target", json!("property")),
                        ("external_property_prefixes", json!(["ops::proptests::f::"])),
                    ]))
                    .expect("valid raw");

                    let challenge = Challenge::try_from(raw).expect("valid challenge");

                    let expected_unit = ExternalSuiteScope::new(BTreeSet::from([
                        TestPrefix::try_new(String::from("ops::f::")).expect("prefix"),
                        TestPrefix::try_new(String::from("ops::tests::f::")).expect("prefix"),
                    ]));
                    let expected_prop =
                        ExternalSuiteScope::new(BTreeSet::from([TestPrefix::try_new(
                            String::from("ops::proptests::f::"),
                        )
                        .expect("prefix")]));
                    assert_eq!(challenge.external_unit, Some(expected_unit));
                    assert_eq!(challenge.external_property, Some(expected_prop));
                }

                #[test]
                fn rejects_property_target_in_unit_slot() {
                    let unit_slot: RawChallenge =
                        serde_json::from_value(legacy_flat_challenge(&[(
                            "external_unit_target",
                            json!("property"),
                        )]))
                        .expect("raw unit mismatch");

                    let result = Challenge::try_from(unit_slot);

                    assert_eq!(
                        result,
                        Err(ChallengeError::MismatchedExternalTarget {
                            actual: ExternalTestTarget::Property,
                            expected: ExternalTestTarget::Unit,
                        })
                    );
                }

                #[test]
                fn rejects_unit_target_in_property_slot() {
                    let prop_slot: RawChallenge =
                        serde_json::from_value(legacy_flat_challenge(&[(
                            "external_property_target",
                            json!("unit"),
                        )]))
                        .expect("raw property mismatch");

                    let result = Challenge::try_from(prop_slot);

                    assert_eq!(
                        result,
                        Err(ChallengeError::MismatchedExternalTarget {
                            actual: ExternalTestTarget::Unit,
                            expected: ExternalTestTarget::Property,
                        })
                    );
                }

                #[test]
                fn normalizes_legacy_null_targets_with_inactive_prefixes_to_none() {
                    let legacy: RawChallenge = serde_json::from_value(legacy_flat_challenge(&[
                        ("external_unit_target", json!(null)),
                        ("external_unit_prefixes", json!(["tests::f::", "f::"])),
                        ("external_property_target", json!(null)),
                        (
                            "external_property_prefixes",
                            json!(["proptests::f::", "f::"]),
                        ),
                    ]))
                    .expect("legacy base-revision campaign.json challenge");

                    let challenge = Challenge::try_from(legacy).expect("legacy challenge decodes");

                    assert_eq!(challenge.external_unit, None);
                    assert_eq!(challenge.external_property, None);
                }

                #[test]
                fn rejects_unknown_wire_field() {
                    let unknown = legacy_flat_challenge(&[("external_unit", json!(null))]);

                    let unknown_err =
                        serde_json::from_value::<Challenge>(unknown).expect_err("unknown field");

                    assert!(
                        unknown_err
                            .to_string()
                            .contains("unknown field `external_unit`"),
                        "{unknown_err}"
                    );
                }

                #[test]
                fn rejects_invalid_external_prefix() {
                    let bad_prefix = legacy_flat_challenge(&[
                        ("external_unit_target", json!("unit")),
                        ("external_unit_prefixes", json!(["missing_trailing_colons"])),
                    ]);

                    let prefix_err =
                        serde_json::from_value::<Challenge>(bad_prefix).expect_err("bad prefix");

                    assert!(
                        prefix_err.to_string().contains("::"),
                        "unexpected prefix error: {prefix_err}"
                    );
                }

                #[test]
                fn rejects_reserved_rust_segment_in_external_prefix() {
                    let reserved = legacy_flat_challenge(&[
                        ("external_unit_target", json!("unit")),
                        ("external_unit_prefixes", json!(["self::"])),
                    ]);

                    let err = serde_json::from_value::<Challenge>(reserved)
                        .expect_err("reserved segment prefix must fail");

                    assert!(
                        err.to_string().contains("invalid Rust test prefix segment"),
                        "unexpected reserved-segment error: {err}"
                    );
                }
            }
        }
    }

    mod raw_challenge {
        mod from {
            mod challenge {
                #![expect(
                    clippy::expect_used,
                    reason = "valid fixture challenges must encode cleanly"
                )]
                use super::super::super::super::test_support::raw_candidate_json;
                use super::super::super::super::{Challenge, RawChallenge};
                use serde_json::json;

                #[test]
                fn preserves_flat_wire_json_fields() {
                    let wire = json!({
                        "candidate": raw_candidate_json("M-1", "rust", 0, 1, "0", "1"),
                        "external_property_prefixes": ["ops::proptests::f::"],
                        "external_property_target": "property",
                        "external_unit_prefixes": ["ops::f::", "ops::tests::f::"],
                        "external_unit_target": "unit",
                        "property_prefixes": ["proptests::f::"],
                        "target_kind": "lib",
                        "target_name": "sample",
                        "unit_prefixes": ["tests::f::"],
                        "verus_verified": false,
                    });
                    let challenge: Challenge =
                        serde_json::from_value(wire.clone()).expect("valid challenge");

                    let encoded =
                        serde_json::to_value(RawChallenge::from(challenge)).expect("encode");

                    assert_eq!(encoded, wire);
                }

                #[test]
                fn encodes_none_external_scopes_as_null_targets_and_empty_prefixes() {
                    let wire = json!({
                        "candidate": raw_candidate_json("M-1", "rust", 0, 1, "0", "1"),
                        "external_property_prefixes": [],
                        "external_property_target": null,
                        "external_unit_prefixes": [],
                        "external_unit_target": null,
                        "property_prefixes": ["proptests::f::"],
                        "target_kind": "lib",
                        "target_name": "sample",
                        "unit_prefixes": ["tests::f::"],
                        "verus_verified": false,
                    });
                    let challenge: Challenge =
                        serde_json::from_value(wire.clone()).expect("valid legacy challenge");

                    let encoded =
                        serde_json::to_value(RawChallenge::from(challenge)).expect("encode");

                    assert_eq!(encoded, wire);
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod build_substitution {
        use super::super::{CandidateError, MutantId, build_substitution};
        use proptest::prelude::*;
        use proptest::test_runner::FileFailurePersistence;

        proptest! {
            #![proptest_config(ProptestConfig { cases: 32, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
            #[test]
            fn accepts_valid_multibyte_utf8_substitutions(
                id in any::<MutantId>(),
                offset in 0..=u16::MAX,
                original in "[a-z\u{e9}\u{03b1}\u{2014}]{1,8}",
            ) {
                let start = usize::from(offset);
                let Some(end) = start.checked_add(original.len()) else {
                    return Err(TestCaseError::fail("bounded span"));
                };
                let replacement = format!("{original}!");

                let Ok(sub) = build_substitution(&id, start, end, original.clone(), replacement.clone()) else {
                    return Err(TestCaseError::fail("valid substitution must succeed"));
                };

                prop_assert_eq!(sub.span().range(), start..end);
                prop_assert_eq!(sub.original(), &original);
                prop_assert_eq!(sub.replacement(), &replacement);
            }

            #[test]
            fn rejects_empty_inverted_or_mismatched_spans(
                id in any::<MutantId>(),
                raw_start in any::<u8>(),
                raw_end in any::<u8>(),
                original in "[a-z\u{e9}]{0,6}",
            ) {
                let start = usize::from(raw_start);
                let end = usize::from(raw_end);
                prop_assume!(end.checked_sub(start) != Some(original.len()) || start >= end);
                let replacement = format!("{original}!");

                let result = build_substitution(&id, start, end, original, replacement);

                prop_assert_eq!(
                    result,
                    Err(CandidateError::InvalidByteSpan { end, id, start })
                );
            }

            #[test]
            fn rejects_identical_replacements(
                id in any::<MutantId>(),
                offset in 0..=u16::MAX,
                original in "[a-z\u{e9}\u{03b1}]{1,8}",
            ) {
                let start = usize::from(offset);
                let Some(end) = start.checked_add(original.len()) else {
                    return Err(TestCaseError::fail("bounded span"));
                };

                let result = build_substitution(&id, start, end, original.clone(), original);

                prop_assert_eq!(result, Err(CandidateError::Unchanged { id }));
            }
        }
    }

    mod candidate {
        mod try_from {
            mod raw_candidate {
                use super::super::super::super::test_support::{decode, raw_candidate};
                use super::super::super::super::{
                    Candidate, CandidateError, MutantId, MutationCampaign,
                };
                use crate::{FunctionSpan, contains_edit};
                use proptest::prelude::*;
                use proptest::test_runner::FileFailurePersistence;

                proptest! {
                    #![proptest_config(ProptestConfig { cases: 12, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                    #[test]
                    fn accepts_only_ranges_covering_the_original_bytes(
                        start in any::<usize>(),
                        end in any::<usize>(),
                    ) {
                        let Ok(expected_id) = MutantId::try_new(String::from("M-1")) else {
                            return Err(TestCaseError::fail("valid fixture id"));
                        };
                        for (left, right) in [
                            (start, end),
                            (end, start),
                            (start, start),
                            (0, usize::MAX),
                            (0, 1),
                            (usize::MAX - 1, usize::MAX),
                        ] {
                            let Ok(raw) = raw_candidate("M-1", "exec", left, right, "0", "1") else {
                                return Err(TestCaseError::fail("valid raw fixture"));
                            };
                            let result = Candidate::try_from(raw);
                            if left.checked_add(1) == Some(right) {
                                let Ok(parsed) = result else {
                                    return Err(TestCaseError::fail("matching width must decode"));
                                };
                                prop_assert_eq!(parsed.substitution.span().range(), left..right);
                            } else {
                                prop_assert_eq!(
                                    result.err(),
                                    Some(CandidateError::InvalidByteSpan {
                                        end: right,
                                        id: expected_id.clone(),
                                        start: left,
                                    })
                                );
                            }
                        }
                    }

                    #[test]
                    fn rejects_unchanged_and_accepts_non_trivial_utf8_substitutions(
                        id in any::<MutantId>(),
                        campaign in any::<MutationCampaign>(),
                        original in ".{1,12}",
                        offset in 0..=u16::MAX,
                    ) {
                        let start = usize::from(offset);
                        let Some(end) = start.checked_add(original.len()) else {
                            return Err(TestCaseError::fail("fixture range overflow"));
                        };
                        let campaign_wire = campaign.as_str();
                        let Ok(same_raw) =
                            raw_candidate(id.as_inner(), campaign_wire, start, end, &original, &original)
                        else {
                            return Err(TestCaseError::fail("valid raw fixture"));
                        };
                        prop_assert_eq!(
                            Candidate::try_from(same_raw).err(),
                            Some(CandidateError::Unchanged { id: id.clone() })
                        );
                        let Ok(changed_raw) =
                            raw_candidate(id.as_inner(), campaign_wire, start, end, &original, "")
                        else {
                            return Err(TestCaseError::fail("valid raw fixture"));
                        };
                        let Ok(parsed) = Candidate::try_from(changed_raw) else {
                            return Err(TestCaseError::fail("changed candidate must decode"));
                        };
                        let span = *parsed.substitution.span();
                        let matched = FunctionSpan::new(start, end)
                            .is_some_and(|owner| contains_edit(owner, span));
                        prop_assert!(matched);
                    }

                    #[test]
                    fn matches_the_runner_protocol(
                        id in prop_oneof!["[-a-zA-Z0-9]{0,12}", ".{0,8}"],
                        supported in prop_oneof![Just("rust"), Just("exec")],
                        other in "[A-Z]{1,8}",
                    ) {
                        for text in ["", "-", "a", "!", id.as_str()] {
                            let valid_id = !text.is_empty()
                                && text
                                    .chars()
                                    .all(|character| character.is_ascii_alphanumeric() || character == '-');
                            for campaign in [supported, other.as_str()] {
                                let valid_campaign = campaign != other.as_str();
                                let result = decode(text, campaign, 0, 1, "0", "1");
                                match (valid_campaign, valid_id, result) {
                                    (true, true, Ok(candidate)) => {
                                        prop_assert_eq!(candidate.id.as_inner(), text);
                                        prop_assert_eq!(candidate.campaign.as_str(), campaign);
                                    }
                                    (false, _, Err(err)) => {
                                        let expected = if campaign.len() > 4 {
                                            String::from("string byte length exceeds ingress cap")
                                        } else {
                                            format!("unrecognized closed-set wire value {campaign:?}")
                                        };
                                        prop_assert_eq!(err.to_string(), expected);
                                    }
                                    (true, false, Err(err)) => {
                                        let msg = err.to_string();
                                        prop_assert!(
                                            msg.contains("empty") || msg.contains("invalid character"),
                                            "unexpected id error: {msg}"
                                        );
                                    }
                                    (valid_c, valid_i, unexpected) => {
                                        return Err(TestCaseError::fail(format!(
                                            "mismatched protocol decode ({valid_c}, {valid_i}): {unexpected:?}"
                                        )));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    mod raw_candidate {
        mod from {
            mod candidate {
                use super::super::super::super::test_support::raw_candidate_json;
                use super::super::super::super::{
                    Candidate, MutantId, MutationCampaign, RawCandidate,
                };
                use proptest::prelude::*;
                use proptest::test_runner::FileFailurePersistence;

                proptest! {
                    #![proptest_config(ProptestConfig { cases: 12, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                    #[test]
                    fn round_trips_nine_field_wire_json(
                        id in any::<MutantId>(),
                        campaign in any::<MutationCampaign>(),
                        original in ".{1,12}",
                        offset in 0..=u16::MAX,
                    ) {
                        let start = usize::from(offset);
                        let Some(end) = start.checked_add(original.len()) else {
                            return Err(TestCaseError::fail("fixture range overflow"));
                        };
                        let raw_json = raw_candidate_json(
                            id.as_inner(),
                            campaign.as_str(),
                            start,
                            end,
                            &original,
                            "",
                        );
                        let Ok(candidate) = serde_json::from_value::<Candidate>(raw_json.clone()) else {
                            return Err(TestCaseError::fail("valid candidate must decode"));
                        };
                        let raw = RawCandidate::from(candidate);
                        let Ok(encoded) = serde_json::to_value(&raw) else {
                            return Err(TestCaseError::fail("raw candidate must encode"));
                        };
                        prop_assert_eq!(encoded, raw_json);
                    }
                }
            }
        }
    }

    mod external_suite_scope {
        mod new {
            use super::super::super::ExternalSuiteScope;
            use super::super::super::alloc::collections::BTreeSet;
            use crate::selection::TestPrefix;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 16, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn stores_exact_canonical_prefix_set(
                    segments in prop::collection::vec("seg_[a-z0-9_]{0,5}", 0..6),
                ) {
                    let prefixes: BTreeSet<TestPrefix> = segments
                        .iter()
                        .filter_map(|seg| TestPrefix::try_new(format!("{seg}::")).ok())
                        .collect();
                    let scope = ExternalSuiteScope::new(prefixes.clone());
                    prop_assert_eq!(scope.prefixes(), &prefixes);
                }
            }
        }

        mod prefixes {
            use super::super::super::ExternalSuiteScope;
            use super::super::super::alloc::collections::BTreeSet;
            use crate::selection::TestPrefix;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 16, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                #[test]
                fn exposes_deduplicated_sorted_prefixes(
                    segments in prop::collection::vec("seg_[a-z0-9_]{0,5}", 0..6),
                ) {
                    let prefixes: BTreeSet<TestPrefix> = segments
                        .iter()
                        .filter_map(|seg| TestPrefix::try_new(format!("{seg}::")).ok())
                        .collect();
                    let scope = ExternalSuiteScope::new(prefixes.clone());
                    prop_assert_eq!(scope.prefixes(), &prefixes);
                }
            }
        }
    }

    mod challenge {
        mod try_from {
            mod raw_challenge {
                use super::super::super::super::alloc::collections::BTreeSet;
                use super::super::super::super::test_support::raw_candidate_json;
                use super::super::super::super::{
                    Challenge, ChallengeError, ExternalSuiteScope, RawChallenge,
                };
                use crate::selection::TestPrefix;
                use crate::workspace::ExternalTestTarget;
                use proptest::prelude::*;
                use proptest::test_runner::FileFailurePersistence;
                use serde_json::json;

                proptest! {
                    #![proptest_config(ProptestConfig { cases: 16, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                    #[test]
                    fn enforces_target_slot_invariants_across_generated_prefixes(
                        has_unit in any::<bool>(),
                        has_prop in any::<bool>(),
                        unit_segs in prop::collection::vec("seg_[a-z0-9_]{0,5}", 0..4),
                        prop_segs in prop::collection::vec("seg_[a-z0-9_]{0,5}", 0..4),
                    ) {
                        let unit_prefixes: Vec<String> =
                            unit_segs.iter().map(|seg| format!("{seg}::")).collect();
                        let prop_prefixes: Vec<String> =
                            prop_segs.iter().map(|seg| format!("{seg}::")).collect();
                        let wire = json!({
                            "candidate": raw_candidate_json("M-1", "rust", 0, 1, "0", "1"),
                            "external_property_prefixes": prop_prefixes,
                            "external_property_target": has_prop.then_some("property"),
                            "external_unit_prefixes": unit_prefixes,
                            "external_unit_target": has_unit.then_some("unit"),
                            "property_prefixes": ["proptests::f::"],
                            "target_kind": "lib",
                            "target_name": "sample",
                            "unit_prefixes": ["tests::f::"],
                            "verus_verified": false,
                        });
                        let Ok(raw) = serde_json::from_value::<RawChallenge>(wire) else {
                            return Err(TestCaseError::fail("valid raw challenge fixture"));
                        };
                        let Ok(decoded) = Challenge::try_from(raw) else {
                            return Err(TestCaseError::fail("valid challenge must decode"));
                        };
                        let expected_unit = has_unit.then(|| {
                            ExternalSuiteScope::new(
                                unit_prefixes
                                    .iter()
                                    .filter_map(|text| TestPrefix::try_new(text.clone()).ok())
                                    .collect::<BTreeSet<_>>(),
                            )
                        });
                        let expected_prop = has_prop.then(|| {
                            ExternalSuiteScope::new(
                                prop_prefixes
                                    .iter()
                                    .filter_map(|text| TestPrefix::try_new(text.clone()).ok())
                                    .collect::<BTreeSet<_>>(),
                            )
                        });
                        prop_assert_eq!(decoded.external_unit, expected_unit);
                        prop_assert_eq!(decoded.external_property, expected_prop);
                    }

                    #[test]
                    fn rejects_property_target_in_unit_slot_for_any_prefix_list(
                        segs in prop::collection::vec("seg_[a-z0-9_]{0,5}", 0..3),
                    ) {
                        let prefixes: Vec<String> =
                            segs.iter().map(|seg| format!("{seg}::")).collect();
                        let wire = json!({
                            "candidate": raw_candidate_json("M-1", "rust", 0, 1, "0", "1"),
                            "external_property_prefixes": [],
                            "external_property_target": null,
                            "external_unit_prefixes": prefixes,
                            "external_unit_target": "property",
                            "property_prefixes": ["proptests::f::"],
                            "target_kind": "lib",
                            "target_name": "sample",
                            "unit_prefixes": ["tests::f::"],
                            "verus_verified": false,
                        });
                        let Ok(raw) = serde_json::from_value::<RawChallenge>(wire) else {
                            return Err(TestCaseError::fail("valid raw fixture"));
                        };
                        prop_assert_eq!(
                            Challenge::try_from(raw),
                            Err(ChallengeError::MismatchedExternalTarget {
                                actual: ExternalTestTarget::Property,
                                expected: ExternalTestTarget::Unit,
                            })
                        );
                    }

                    #[test]
                    fn rejects_unit_target_in_property_slot_for_any_prefix_list(
                        segs in prop::collection::vec("seg_[a-z0-9_]{0,5}", 0..3),
                    ) {
                        let prefixes: Vec<String> =
                            segs.iter().map(|seg| format!("{seg}::")).collect();
                        let wire = json!({
                            "candidate": raw_candidate_json("M-1", "rust", 0, 1, "0", "1"),
                            "external_property_prefixes": prefixes,
                            "external_property_target": "unit",
                            "external_unit_prefixes": [],
                            "external_unit_target": null,
                            "property_prefixes": ["proptests::f::"],
                            "target_kind": "lib",
                            "target_name": "sample",
                            "unit_prefixes": ["tests::f::"],
                            "verus_verified": false,
                        });
                        let Ok(raw) = serde_json::from_value::<RawChallenge>(wire) else {
                            return Err(TestCaseError::fail("valid raw fixture"));
                        };
                        prop_assert_eq!(
                            Challenge::try_from(raw),
                            Err(ChallengeError::MismatchedExternalTarget {
                                actual: ExternalTestTarget::Unit,
                                expected: ExternalTestTarget::Property,
                            })
                        );
                    }
                }
            }
        }
    }

    mod raw_challenge {
        mod from {
            mod challenge {
                use super::super::super::super::alloc::collections::BTreeSet;
                use super::super::super::super::test_support::raw_candidate_json;
                use super::super::super::super::{Challenge, RawChallenge};
                use proptest::prelude::*;
                use proptest::test_runner::FileFailurePersistence;
                use serde_json::json;

                proptest! {
                    #![proptest_config(ProptestConfig { cases: 16, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]
                    #[test]
                    fn round_trips_canonical_flat_wire_json(
                        has_unit in any::<bool>(),
                        has_prop in any::<bool>(),
                        unit_segs in prop::collection::vec("seg_[a-z0-9_]{0,5}", 0..4),
                        prop_segs in prop::collection::vec("seg_[a-z0-9_]{0,5}", 0..4),
                    ) {
                        let unit_sorted: Vec<String> = if has_unit {
                            unit_segs
                                .iter()
                                .map(|seg| format!("{seg}::"))
                                .collect::<BTreeSet<_>>()
                                .into_iter()
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let prop_sorted: Vec<String> = if has_prop {
                            prop_segs
                                .iter()
                                .map(|seg| format!("{seg}::"))
                                .collect::<BTreeSet<_>>()
                                .into_iter()
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let wire = json!({
                            "candidate": raw_candidate_json("M-1", "rust", 0, 1, "0", "1"),
                            "external_property_prefixes": prop_sorted,
                            "external_property_target": has_prop.then_some("property"),
                            "external_unit_prefixes": unit_sorted,
                            "external_unit_target": has_unit.then_some("unit"),
                            "property_prefixes": ["proptests::f::"],
                            "target_kind": "lib",
                            "target_name": "sample",
                            "unit_prefixes": ["tests::f::"],
                            "verus_verified": false,
                        });
                        let Ok(challenge) = serde_json::from_value::<Challenge>(wire.clone()) else {
                            return Err(TestCaseError::fail("canonical flat wire must decode"));
                        };
                        let Ok(encoded) = serde_json::to_value(RawChallenge::from(challenge)) else {
                            return Err(TestCaseError::fail("raw challenge must encode"));
                        };
                        prop_assert_eq!(encoded, wire);
                    }
                }
            }
        }
    }
}
