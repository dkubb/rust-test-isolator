//! Validated Cargo workspace target identities and external test target sets.

/// Closed set of external Cargo `[[test]]` target names recognized by RTI.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ExternalTestTarget {
    /// External black-box property integration test target (`tests/property.rs` or `tests/property/main.rs`).
    #[verin(wire = "property")]
    Property,
    /// External black-box unit integration test target (`tests/unit.rs` or `tests/unit/main.rs`).
    #[verin(wire = "unit")]
    Unit,
}

impl ExternalTestTarget {
    /// Return the exact Cargo `[[test]]` target name passed to `cargo test --test`.
    #[inline]
    #[must_use]
    pub const fn cargo_test_name(self) -> &'static str {
        self.as_str()
    }
}

/// External integration test targets (`tests/unit.rs` or `tests/property.rs`) declared by a package.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared across driver, coverage, and mutation harness modules"
)]
pub(crate) struct ExternalTestTargets {
    /// Active `[[test]]` target named `"property"` (for example `tests/property.rs`).
    pub property: Option<String>,
    /// Active `[[test]]` target named `"unit"` (for example `tests/unit.rs`).
    pub unit: Option<String>,
}

#[cfg(test)]
mod tests {
    mod external_test_target {
        mod cargo_test_name {
            #![expect(
                clippy::expect_used,
                reason = "closed-set external test target names must serialize and parse cleanly"
            )]
            use super::super::super::ExternalTestTarget;
            use serde_json::{from_value, json, to_value};

            #[test]
            fn parses_and_round_trips_unit_and_property_wire_names() {
                assert_eq!(ExternalTestTarget::Unit.cargo_test_name(), "unit");
                assert_eq!(ExternalTestTarget::Unit.as_str(), "unit");
                assert_eq!(ExternalTestTarget::Property.cargo_test_name(), "property");
                assert_eq!(ExternalTestTarget::Property.as_str(), "property");

                assert_eq!(
                    ExternalTestTarget::parse("unit"),
                    Ok(ExternalTestTarget::Unit)
                );
                assert_eq!(
                    ExternalTestTarget::parse("property"),
                    Ok(ExternalTestTarget::Property)
                );
                for invalid in ["", "tests", "proptests", "UNIT", "Property", "integration"] {
                    let _parse_err =
                        ExternalTestTarget::parse(invalid).expect_err("unknown target must fail");
                    let _invalid_json = from_value::<ExternalTestTarget>(json!(invalid))
                        .expect_err("invalid external test target JSON must fail");
                }

                for (variant, wire) in [
                    (ExternalTestTarget::Unit, "unit"),
                    (ExternalTestTarget::Property, "property"),
                ] {
                    assert_eq!(to_value(variant).expect("serialize"), json!(wire));
                    let decoded: ExternalTestTarget = from_value(json!(wire)).expect("deserialize");
                    assert_eq!(decoded, variant);
                }
                let _json_err = from_value::<ExternalTestTarget>(json!("other"))
                    .expect_err("unknown external test target must fail JSON decoding");
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod external_test_target {
        mod cargo_test_name {
            #![expect(
                clippy::expect_used,
                reason = "generated closed-set variants must round-trip cleanly"
            )]
            use super::super::super::ExternalTestTarget;
            use proptest::prelude::*;
            use serde_json::{from_value, json, to_value};

            proptest! {
                #![proptest_config(ProptestConfig { cases: 16, ..ProptestConfig::default() })]
                #[test]
                fn round_trips_generated_variants_and_rejects_other_names(
                    target in any::<ExternalTestTarget>(),
                    other in "other_[a-z_]{1,10}",
                ) {
                    let wire = target.cargo_test_name();
                    prop_assert_eq!(wire, target.as_str());
                    prop_assert_eq!(ExternalTestTarget::parse(wire), Ok(target));
                    prop_assert_eq!(to_value(target).expect("serialize"), json!(wire));
                    let decoded: ExternalTestTarget = from_value(json!(wire)).expect("deserialize");
                    prop_assert_eq!(decoded, target);
                    prop_assert!(ExternalTestTarget::parse(&other).is_err());
                    prop_assert!(from_value::<ExternalTestTarget>(json!(other)).is_err());
                }
            }
        }
    }
}
