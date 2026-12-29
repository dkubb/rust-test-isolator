//! Validated Cargo workspace target identities and external test target sets.

use verin::Predicate;

/// Error returned when a Cargo package name violates Cargo's Unicode XID naming rules.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, thiserror::Error)]
pub enum BadPackageName {
    /// Package name contained a character outside Unicode `XID_Continue`, `-`, or `_`.
    #[error("package name contains an invalid character")]
    InvalidChar,
    /// Package name did not start with a Unicode `XID_Start` character or `_`.
    #[error("package name must start with a letter or underscore")]
    InvalidStart,
}

/// Closed set of external Cargo `[[test]]` target names recognized by RTI.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ExternalTestTarget {
    /// External property test target (`tests/property.rs` or `tests/property/main.rs`).
    #[verin(wire = "property")]
    Property,
    /// External unit test target (`tests/unit.rs` or `tests/unit/main.rs`).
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

/// Optional external `[[test]]` unit and property targets declared by a library package.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared across workspace, driver, and coverage modules"
)]
pub(crate) struct ExternalTestTargets {
    /// Whether an active `[[test]]` target named `"property"` exists.
    property: bool,
    /// Whether an active `[[test]]` target named `"unit"` exists.
    unit: bool,
}

impl ExternalTestTargets {
    /// Whether at least one external `[[test]]` target (`unit` or `property`) is active.
    #[inline]
    #[must_use]
    pub(crate) const fn has_any(self) -> bool {
        self.unit || self.property
    }

    /// Record one active external `[[test]]` target (`Unit` or `Property`).
    #[inline]
    pub(crate) const fn insert(&mut self, target: ExternalTestTarget) {
        match target {
            ExternalTestTarget::Property => self.property = true,
            ExternalTestTarget::Unit => self.unit = true,
        }
    }

    /// Active external `[[test]]` target for property suites, if present.
    #[inline]
    #[must_use]
    pub(crate) const fn property(self) -> Option<ExternalTestTarget> {
        if self.property {
            Some(ExternalTestTarget::Property)
        } else {
            None
        }
    }

    /// Active external `[[test]]` target for unit suites, if present.
    #[inline]
    #[must_use]
    pub(crate) const fn unit(self) -> Option<ExternalTestTarget> {
        if self.unit {
            Some(ExternalTestTarget::Unit)
        } else {
            None
        }
    }
}

/// Validated Cargo package name following Cargo's manifest naming rules (ASCII and Unicode XID).
///
/// No artificial byte or character upper bound is imposed because RTI must accept any valid
/// Cargo manifest package name emitted by `cargo metadata`.
#[verin::domain(non_empty, predicate(ValidPackageName), error_copy)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PackageName(String);

/// Pure predicate enforcing Cargo's package name rules (Unicode `XID_Start`/`_` first char,
/// Unicode `XID_Continue`/`-` continuation chars).
#[derive(Clone, Copy, Debug)]
pub struct ValidPackageName;

#[expect(
    clippy::missing_trait_methods,
    reason = "verin::Predicate supplies default internal helper methods"
)]
impl Predicate<str> for ValidPackageName {
    type Error = BadPackageName;

    #[inline]
    fn check(value: &str) -> Result<(), Self::Error> {
        use syn::ext::IdentExt as _;
        use syn::parse::Parser as _;

        let Some(first) = value.chars().next() else {
            return Err(BadPackageName::InvalidStart);
        };
        let mut first_buf: [u8; 4] = [0; 4];
        let first_str = first.encode_utf8(&mut first_buf);
        if syn::Ident::parse_any.parse_str(first_str).is_err() {
            return Err(BadPackageName::InvalidStart);
        }
        if value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '#' || ch == '/')
        {
            return Err(BadPackageName::InvalidChar);
        }
        let normalized = value.replace('-', "_");
        if syn::Ident::parse_any
            .parse_str(&normalized)
            .is_ok_and(|ident| ident == normalized.as_str())
        {
            Ok(())
        } else {
            Err(BadPackageName::InvalidChar)
        }
    }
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

    mod external_test_targets {
        mod has_any {
            use super::super::super::{ExternalTestTarget, ExternalTestTargets};

            #[test]
            fn reflects_presence_of_unit_or_property_target() {
                assert!(!ExternalTestTargets::default().has_any());
                let mut unit = ExternalTestTargets::default();
                unit.insert(ExternalTestTarget::Unit);
                assert!(unit.has_any());
                let mut prop = ExternalTestTargets::default();
                prop.insert(ExternalTestTarget::Property);
                assert!(prop.has_any());
                unit.insert(ExternalTestTarget::Property);
                assert!(unit.has_any());
            }
        }

        mod insert {
            use super::super::super::{ExternalTestTarget, ExternalTestTargets};

            #[test]
            fn enables_inserted_targets_idempotently() {
                let mut targets = ExternalTestTargets::default();
                assert_eq!(targets.unit(), None);
                assert_eq!(targets.property(), None);
                targets.insert(ExternalTestTarget::Unit);
                assert_eq!(targets.unit(), Some(ExternalTestTarget::Unit));
                assert_eq!(targets.property(), None);
                targets.insert(ExternalTestTarget::Property);
                assert_eq!(targets.unit(), Some(ExternalTestTarget::Unit));
                assert_eq!(targets.property(), Some(ExternalTestTarget::Property));
                targets.insert(ExternalTestTarget::Unit);
                assert_eq!(targets.unit(), Some(ExternalTestTarget::Unit));
            }
        }

        mod property {
            use super::super::super::{ExternalTestTarget, ExternalTestTargets};

            #[test]
            fn returns_only_property_variant_when_enabled() {
                let mut unit_only = ExternalTestTargets::default();
                unit_only.insert(ExternalTestTarget::Unit);
                assert_eq!(unit_only.property(), None);
                let mut prop_only = ExternalTestTargets::default();
                prop_only.insert(ExternalTestTarget::Property);
                assert_eq!(prop_only.property(), Some(ExternalTestTarget::Property));
            }
        }

        mod unit {
            use super::super::super::{ExternalTestTarget, ExternalTestTargets};

            #[test]
            fn returns_only_unit_variant_when_enabled() {
                let mut prop_only = ExternalTestTargets::default();
                prop_only.insert(ExternalTestTarget::Property);
                assert_eq!(prop_only.unit(), None);
                let mut unit_only = ExternalTestTargets::default();
                unit_only.insert(ExternalTestTarget::Unit);
                assert_eq!(unit_only.unit(), Some(ExternalTestTarget::Unit));
            }
        }
    }

    mod valid_package_name {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "valid package name fixtures must construct and round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadPackageName, PackageName, PackageNameError, ValidPackageName,
                    };
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    #[test]
                    fn enforces_cargo_unicode_xid_package_naming_rules() {
                        for valid in [
                            "rust-test-isolator",
                            "caf\u{e9}",
                            "_",
                            "fn",
                            "a-",
                            "q\u{0301}",
                            "\u{03b1}\u{03b2}\u{03b3}",
                            "pkg_1-2",
                        ] {
                            let pkg = PackageName::try_new(valid.to_owned())
                                .expect("valid Cargo package name");
                            assert_eq!(pkg.as_inner(), valid);
                            assert_eq!(to_value(&pkg).expect("serialize"), json!(valid));
                            let decoded: PackageName =
                                from_value(json!(valid)).expect("deserialize");
                            assert_eq!(decoded, pkg);
                        }
                        assert_eq!(
                            ValidPackageName::check(""),
                            Err(BadPackageName::InvalidStart)
                        );
                        assert_eq!(
                            PackageName::try_new(String::new()),
                            Err(PackageNameError::Empty)
                        );
                        let _empty_json = from_value::<PackageName>(json!(""))
                            .expect_err("empty JSON package name");
                        for bad_start in ["-foo", "1abc", "1 foo", "+foo", "\u{0301}a"] {
                            assert_eq!(
                                PackageName::try_new(bad_start.to_owned()),
                                Err(PackageNameError::ValidPackageName(
                                    BadPackageName::InvalidStart
                                )),
                                "{bad_start:?}"
                            );
                            let _err = from_value::<PackageName>(json!(bad_start))
                                .expect_err("invalid start JSON package name");
                        }
                        for bad_char in [
                            "a.b",
                            "a+b",
                            "a b",
                            "a\nb",
                            "a\tb",
                            "a\0b",
                            "a/b",
                            "r#foo",
                            "foo\u{200e}",
                            "foo\u{200f}",
                        ] {
                            assert_eq!(
                                PackageName::try_new(bad_char.to_owned()),
                                Err(PackageNameError::ValidPackageName(
                                    BadPackageName::InvalidChar
                                )),
                                "{bad_char:?}"
                            );
                            let _err = from_value::<PackageName>(json!(bad_char))
                                .expect_err("invalid char JSON package name");
                        }
                    }
                }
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

    mod external_test_targets {
        mod has_any {
            use super::super::super::{ExternalTestTarget, ExternalTestTargets};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn matches_non_empty_inserted_set(targets in vec(any::<ExternalTestTarget>(), 0..4)) {
                    let mut set = ExternalTestTargets::default();
                    for target in &targets {
                        set.insert(*target);
                    }
                    prop_assert_eq!(set.has_any(), !targets.is_empty());
                }
            }
        }

        mod insert {
            use super::super::super::{ExternalTestTarget, ExternalTestTargets};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 16, ..ProptestConfig::default() })]
                #[test]
                fn sets_inserted_variant_idempotently(
                    target in any::<ExternalTestTarget>(),
                ) {
                    let mut once = ExternalTestTargets::default();
                    once.insert(target);
                    let mut twice = once;
                    twice.insert(target);
                    prop_assert_eq!(once, twice);
                    let expected_unit = (target == ExternalTestTarget::Unit).then_some(ExternalTestTarget::Unit);
                    let expected_prop = (target == ExternalTestTarget::Property).then_some(ExternalTestTarget::Property);
                    prop_assert_eq!(once.unit(), expected_unit);
                    prop_assert_eq!(once.property(), expected_prop);
                }
            }
        }

        mod property {
            use super::super::super::{ExternalTestTarget, ExternalTestTargets};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn returns_some_iff_property_was_inserted(targets in vec(any::<ExternalTestTarget>(), 0..4)) {
                    let mut set = ExternalTestTargets::default();
                    for target in &targets {
                        set.insert(*target);
                    }
                    let expected = targets
                        .contains(&ExternalTestTarget::Property)
                        .then_some(ExternalTestTarget::Property);
                    prop_assert_eq!(set.property(), expected);
                }
            }
        }

        mod unit {
            use super::super::super::{ExternalTestTarget, ExternalTestTargets};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn returns_some_iff_unit_was_inserted(targets in vec(any::<ExternalTestTarget>(), 0..4)) {
                    let mut set = ExternalTestTargets::default();
                    for target in &targets {
                        set.insert(*target);
                    }
                    let expected = targets
                        .contains(&ExternalTestTarget::Unit)
                        .then_some(ExternalTestTarget::Unit);
                    prop_assert_eq!(set.unit(), expected);
                }
            }
        }
    }

    mod valid_package_name {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "generated valid package names must construct and round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadPackageName, PackageName, PackageNameError, ValidPackageName,
                    };
                    use proptest::prelude::*;
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    proptest! {
                        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                        #[test]
                        fn round_trips_valid_names_and_rejects_empty_bad_start_and_bad_chars(
                            raw in "[a-zA-Z_][a-zA-Z0-9_-]{0,12}",
                            suffix in "[a-z]{1,6}",
                        ) {
                            let pkg = PackageName::try_new(raw.clone()).expect("valid package");
                            prop_assert_eq!(pkg.as_inner(), &raw);
                            prop_assert_eq!(to_value(&pkg).expect("serialize"), json!(raw));
                            let decoded: PackageName = from_value(json!(raw)).expect("deserialize");
                            prop_assert_eq!(decoded, pkg);

                            let unicode = format!("caf\u{e9}-{suffix}");
                            let uni_pkg = PackageName::try_new(unicode.clone()).expect("Unicode pkg");
                            prop_assert_eq!(uni_pkg.as_inner(), &unicode);

                            prop_assert_eq!(
                                ValidPackageName::check(""),
                                Err(BadPackageName::InvalidStart)
                            );
                            prop_assert!(from_value::<PackageName>(json!("")).is_err());
                            for bad_start in [format!("-{suffix}"), format!("1 {suffix}")] {
                                prop_assert_eq!(
                                    PackageName::try_new(bad_start.clone()),
                                    Err(PackageNameError::ValidPackageName(
                                        BadPackageName::InvalidStart
                                    ))
                                );
                                prop_assert!(from_value::<PackageName>(json!(bad_start)).is_err());
                            }
                            for bad_char in [
                                format!("{raw} {suffix}"),
                                format!("{raw}\0{suffix}"),
                                format!("r#{suffix}"),
                                format!("{raw}/{suffix}"),
                                format!("{raw}.{suffix}"),
                                format!("{raw}\u{200e}"),
                                format!("{raw}\u{200f}"),
                            ] {
                                prop_assert_eq!(
                                    PackageName::try_new(bad_char.clone()),
                                    Err(PackageNameError::ValidPackageName(
                                        BadPackageName::InvalidChar
                                    ))
                                );
                                prop_assert!(from_value::<PackageName>(json!(bad_char)).is_err());
                            }
                        }
                    }
                }
            }
        }
    }
}
