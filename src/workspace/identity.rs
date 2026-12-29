//! Validated Cargo workspace target identities and external test target sets.

use super::TargetKind;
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

/// Error returned when a Cargo target name is blank or contains control or line-separator characters.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, thiserror::Error)]
#[error("target name must be non-blank and cannot contain control or line-separator characters")]
pub struct BadTargetName;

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

/// Canonical Cargo target identity `(package, kind, name)`.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "target key fields stay in (package, kind, name) order for derived Ord and new"
)]
pub struct TargetKey {
    /// Cargo package owning the target.
    package: PackageName,
    /// Cargo target kind.
    kind: TargetKind,
    /// Cargo target name.
    name: TargetName,
}

impl TargetKey {
    /// Cargo target kind.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> &TargetKind {
        &self.kind
    }

    /// Cargo target name.
    #[inline]
    #[must_use]
    pub const fn name(&self) -> &TargetName {
        &self.name
    }

    /// Construct a canonical Cargo target identity from validated components.
    #[inline]
    #[must_use]
    pub const fn new(package: PackageName, kind: TargetKind, name: TargetName) -> Self {
        Self {
            package,
            kind,
            name,
        }
    }

    /// Cargo package owning the target.
    #[inline]
    #[must_use]
    pub const fn package(&self) -> &PackageName {
        &self.package
    }
}

/// Non-empty single-line Unicode Cargo target name.
///
/// No artificial byte or character upper bound is imposed because Cargo target names may be any
/// valid single-line UTF-8 target identifier reported by `cargo metadata`.
#[verin::domain(non_empty, predicate(ValidTargetName), error_copy)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TargetName(String);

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

/// Pure predicate enforcing non-control single-line Unicode Cargo target names.
#[derive(Clone, Copy, Debug)]
pub struct ValidTargetName;

#[expect(
    clippy::missing_trait_methods,
    reason = "verin::Predicate supplies default internal helper methods"
)]
impl Predicate<str> for ValidTargetName {
    type Error = BadTargetName;

    #[inline]
    fn check(value: &str) -> Result<(), Self::Error> {
        if value.trim().is_empty()
            || value
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
        {
            Err(BadTargetName)
        } else {
            Ok(())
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

    mod target_key {
        mod kind {
            #![expect(
                clippy::expect_used,
                reason = "valid fixture target key components must construct cleanly"
            )]
            use super::super::super::{PackageName, TargetKey, TargetKind, TargetName};

            #[test]
            fn returns_owning_target_kind() {
                let key = TargetKey::new(
                    PackageName::try_new("alpha".to_owned()).expect("pkg"),
                    TargetKind::ProcMacro,
                    TargetName::try_new("alpha_macros".to_owned()).expect("name"),
                );
                assert_eq!(*key.kind(), TargetKind::ProcMacro);
            }
        }

        mod name {
            #![expect(
                clippy::expect_used,
                reason = "valid fixture target key components must construct cleanly"
            )]
            use super::super::super::{PackageName, TargetKey, TargetKind, TargetName};

            #[test]
            fn returns_owning_target_name() {
                let name = TargetName::try_new("caf\u{e9}-bin".to_owned()).expect("name");
                let key = TargetKey::new(
                    PackageName::try_new("caf\u{e9}".to_owned()).expect("pkg"),
                    TargetKind::Bin,
                    name.clone(),
                );
                assert_eq!(key.name(), &name);
            }
        }

        mod new {
            #![expect(
                clippy::expect_used,
                reason = "valid fixture target key components must construct cleanly"
            )]
            use super::super::super::{PackageName, TargetKey, TargetKind, TargetName};

            #[test]
            fn preserves_package_kind_then_name_ordering() {
                let pkg_a = PackageName::try_new("alpha".to_owned()).expect("pkg_a");
                let pkg_b = PackageName::try_new("beta".to_owned()).expect("pkg_b");
                let name_a = TargetName::try_new("aaa".to_owned()).expect("name_a");
                let name_z = TargetName::try_new("zzz".to_owned()).expect("name_z");

                // Package beats kind and name even when kind/name sort in the opposite direction.
                let pkg_a_lib_z = TargetKey::new(pkg_a.clone(), TargetKind::Lib, name_z.clone());
                let pkg_b_bin_a = TargetKey::new(pkg_b, TargetKind::Bin, name_a.clone());
                assert!(pkg_a_lib_z < pkg_b_bin_a);

                // Kind (`Bin < Lib`) beats name even when bin's name sorts after lib's name.
                let bin_z = TargetKey::new(pkg_a.clone(), TargetKind::Bin, name_z);
                let lib_a = TargetKey::new(pkg_a, TargetKind::Lib, name_a);
                assert!(bin_z < lib_a);
            }
        }

        mod package {
            #![expect(
                clippy::expect_used,
                reason = "valid fixture target key components must construct cleanly"
            )]
            use super::super::super::{PackageName, TargetKey, TargetKind, TargetName};

            #[test]
            fn returns_owning_package_name() {
                let pkg = PackageName::try_new("caf\u{e9}".to_owned()).expect("pkg");
                let key = TargetKey::new(
                    pkg.clone(),
                    TargetKind::Lib,
                    TargetName::try_new("caf\u{e9}".to_owned()).expect("name"),
                );
                assert_eq!(key.package(), &pkg);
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

    mod valid_target_name {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "valid target fixtures must construct and round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadTargetName, TargetName, TargetNameError, ValidTargetName,
                    };
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    #[test]
                    fn admits_single_line_unicode_targets_and_rejects_controls() {
                        for valid in [
                            "rti",
                            "rust_test_isolator",
                            "my-bin",
                            "tool.v2",
                            "1bin",
                            "_bin",
                            "caf\u{e9}",
                            "\u{03b1}\u{03b2}\u{03b3}",
                        ] {
                            assert_eq!(ValidTargetName::check(valid), Ok(()), "{valid}");
                            let parsed =
                                TargetName::try_new(valid.to_owned()).expect("valid target name");
                            assert_eq!(parsed.as_inner(), valid);
                            assert_eq!(to_value(&parsed).expect("serialize"), json!(valid));
                            let decoded: TargetName =
                                from_value(json!(valid)).expect("deserialize");
                            assert_eq!(decoded, parsed);
                        }
                        assert_eq!(
                            TargetName::try_new(String::new()),
                            Err(TargetNameError::Empty)
                        );
                        for invalid in [
                            " ",
                            "  ",
                            "line\nbreak",
                            "tab\there",
                            "null\0byte",
                            "cr\rreturn",
                            "del\x7fchar",
                            "line\u{2028}sep",
                            "para\u{2029}sep",
                        ] {
                            assert_eq!(ValidTargetName::check(invalid), Err(BadTargetName));
                            assert_eq!(
                                TargetName::try_new(invalid.to_owned()),
                                Err(TargetNameError::ValidTargetName(BadTargetName)),
                                "{invalid:?}"
                            );
                            let _err = from_value::<TargetName>(json!(invalid))
                                .expect_err("invalid JSON target name");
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

    mod target_key {
        mod kind {
            #![expect(
                clippy::expect_used,
                reason = "generated valid target key components must construct cleanly"
            )]
            use super::super::super::{PackageName, TargetKey, TargetKind, TargetName};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn projects_supplied_kind(
                    pkg in "p_[a-z]{1,6}",
                    name in "t_[a-z]{1,6}",
                    kind in any::<TargetKind>(),
                ) {
                    let key = TargetKey::new(
                        PackageName::try_new(pkg).expect("pkg"),
                        kind,
                        TargetName::try_new(name).expect("name"),
                    );
                    prop_assert_eq!(*key.kind(), kind);
                }
            }
        }

        mod name {
            #![expect(
                clippy::expect_used,
                reason = "generated valid target key components must construct cleanly"
            )]
            use super::super::super::{PackageName, TargetKey, TargetKind, TargetName};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn projects_supplied_target_name(
                    pkg in "p_[a-z]{1,6}",
                    raw_name in "t_[a-z]{1,6}",
                    kind in any::<TargetKind>(),
                ) {
                    let name = TargetName::try_new(raw_name).expect("name");
                    let key = TargetKey::new(
                        PackageName::try_new(pkg).expect("pkg"),
                        kind,
                        name.clone(),
                    );
                    prop_assert_eq!(key.name(), &name);
                }
            }
        }

        mod new {
            #![expect(
                clippy::expect_used,
                reason = "generated valid target key components must construct cleanly"
            )]
            use super::super::super::{PackageName, TargetKey, TargetKind, TargetName};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn preserves_lexicographic_priority(
                    pkg_a in "a_[a-z]{1,5}",
                    pkg_b in "b_[a-z]{1,5}",
                    name_low in "a_[a-z]{1,5}",
                    name_high in "z_[a-z]{1,5}",
                ) {
                    let first_pkg = PackageName::try_new(pkg_a).expect("pkg_a");
                    let second_pkg = PackageName::try_new(pkg_b).expect("pkg_b");
                    let low = TargetName::try_new(name_low).expect("name_low");
                    let high = TargetName::try_new(name_high).expect("name_high");

                    let left = TargetKey::new(first_pkg.clone(), TargetKind::Lib, high.clone());
                    let right = TargetKey::new(second_pkg, TargetKind::Bin, low.clone());
                    prop_assert!(left < right);

                    let bin_high = TargetKey::new(first_pkg.clone(), TargetKind::Bin, high);
                    let lib_low = TargetKey::new(first_pkg, TargetKind::Lib, low);
                    prop_assert!(bin_high < lib_low);
                }
            }
        }

        mod package {
            #![expect(
                clippy::expect_used,
                reason = "generated valid target key components must construct cleanly"
            )]
            use super::super::super::{PackageName, TargetKey, TargetKind, TargetName};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn projects_supplied_package_name(
                    raw_pkg in "p_[a-z]{1,6}",
                    name in "t_[a-z]{1,6}",
                    kind in any::<TargetKind>(),
                ) {
                    let pkg = PackageName::try_new(raw_pkg).expect("pkg");
                    let key = TargetKey::new(
                        pkg.clone(),
                        kind,
                        TargetName::try_new(name).expect("name"),
                    );
                    prop_assert_eq!(key.package(), &pkg);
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

    mod valid_target_name {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "generated valid target names must round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadTargetName, TargetName, TargetNameError, ValidTargetName,
                    };
                    use proptest::prelude::*;
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    proptest! {
                        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                        #[test]
                        fn round_trips_valid_targets_and_rejects_control_characters(
                            stem in prop_oneof![
                                "[A-Za-z0-9._-]{1,12}",
                                Just(String::from("caf\u{e9}-bin")),
                                Just(String::from("\u{03b1}_lib")),
                            ],
                            ctrl in prop_oneof![Just('\n'), Just('\r'), Just('\t'), Just('\0')],
                        ) {
                            prop_assert_eq!(ValidTargetName::check(&stem), Ok(()));
                            let parsed = TargetName::try_new(stem.clone()).expect("valid target");
                            prop_assert_eq!(parsed.as_inner(), &stem);
                            prop_assert_eq!(to_value(&parsed).expect("serialize"), json!(stem));
                            let decoded: TargetName = from_value(json!(stem)).expect("deserialize");
                            prop_assert_eq!(decoded, parsed);

                            for bad in [
                                String::from("  "),
                                format!("{stem}{ctrl}tail"),
                                format!("{stem}\u{2028}tail"),
                                format!("{stem}\u{2029}tail"),
                            ] {
                                prop_assert_eq!(ValidTargetName::check(&bad), Err(BadTargetName));
                                prop_assert_eq!(
                                    TargetName::try_new(bad.clone()),
                                    Err(TargetNameError::ValidTargetName(BadTargetName))
                                );
                                prop_assert!(from_value::<TargetName>(json!(bad)).is_err());
                            }
                        }
                    }
                }
            }
        }
    }
}
