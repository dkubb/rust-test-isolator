//! Validated source function identities, test names, prefixes, and suite groupings.

use crate::coverage::strip_raw_segments;
use verin::Predicate;

/// Error returned when a source-level function identity has leading or trailing whitespace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, thiserror::Error)]
#[error("function identity cannot have leading or trailing whitespace")]
pub struct BadFunctionIdentity;

/// Pure predicate admitting trimmed Unicode source-level function identities.
///
/// Interior control characters (such as raw newlines or tabs inside const-generic string literals)
/// are admitted verbatim so distinct declarations never collide on escaped renderings.
#[derive(Clone, Copy, Debug)]
pub struct ValidFunctionIdentity;

#[expect(
    clippy::missing_trait_methods,
    reason = "verin::Predicate supplies default internal helper methods"
)]
impl Predicate<str> for ValidFunctionIdentity {
    type Error = BadFunctionIdentity;

    #[inline]
    fn check(value: &str) -> Result<(), Self::Error> {
        if value.starts_with(char::is_whitespace) || value.ends_with(char::is_whitespace) {
            return Err(BadFunctionIdentity);
        }
        Ok(())
    }
}

/// Non-empty trimmed Unicode source-level qualified function identity.
///
/// No artificial byte or character upper bound is imposed because qualified Rust impl and
/// const-generic type renderings can be arbitrarily long.
#[verin::domain(non_empty, predicate(ValidFunctionIdentity), error_copy)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct FunctionIdentity(String);

/// Error returned when a libtest name contains an invalid Rust identifier segment.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, thiserror::Error)]
#[error("invalid Rust test path")]
pub struct BadTestPath;

/// Pure predicate confirming a `::`-separated Rust identifier path with exact segment spellings.
#[derive(Clone, Copy, Debug)]
pub struct ValidTestPath;

#[expect(
    clippy::missing_trait_methods,
    reason = "verin::Predicate supplies default internal helper methods"
)]
impl Predicate<str> for ValidTestPath {
    type Error = BadTestPath;

    #[inline]
    fn check(value: &str) -> Result<(), Self::Error> {
        if is_valid_test_path(value) {
            Ok(())
        } else {
            Err(BadTestPath)
        }
    }
}

/// Validated libtest terse test path (`::`-separated Rust identifier segments).
///
/// No artificial byte or character upper bound is imposed because libtest test paths mirror
/// arbitrarily nested Rust module hierarchies.
#[verin::domain(non_empty, predicate(ValidTestPath), error_copy)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TestName(String);

impl TestName {
    /// Strip `r#` raw-identifier prefixes from every `::`-separated segment.
    #[inline]
    #[must_use]
    pub fn normalized(&self) -> String {
        strip_raw_segments(self.as_inner())
    }

    /// Return the normalized parent module prefix before the leaf test identifier, if present.
    #[inline]
    #[must_use]
    pub fn normalized_parent(&self) -> Option<String> {
        self.normalized()
            .rsplit_once("::")
            .map(|(parent, _)| parent.to_owned())
    }
}

/// Error returned when a canonical test prefix lacks trailing `::` or contains an invalid segment.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, thiserror::Error)]
pub enum BadPrefixPath {
    /// Prefix contained an empty, raw (`r#`), wildcard (`_`), or malformed Rust identifier segment.
    #[error("invalid Rust test prefix segment")]
    InvalidSegment,
    /// Prefix did not end with the canonical `::` module separator.
    #[error("test prefix must end with `::`")]
    MissingTrailingColons,
}

/// Pure predicate confirming a canonical non-raw `::`-terminated Rust test prefix.
#[derive(Clone, Copy, Debug)]
pub struct ValidPrefixPath;

#[expect(
    clippy::missing_trait_methods,
    reason = "verin::Predicate supplies default internal helper methods"
)]
impl Predicate<str> for ValidPrefixPath {
    type Error = BadPrefixPath;

    #[inline]
    fn check(value: &str) -> Result<(), Self::Error> {
        let Some(body) = value.strip_suffix("::") else {
            return Err(BadPrefixPath::MissingTrailingColons);
        };
        if is_valid_prefix_body(body) {
            Ok(())
        } else {
            Err(BadPrefixPath::InvalidSegment)
        }
    }
}

/// Canonical non-raw Rust test module prefix terminated by `::`.
///
/// No artificial byte or character upper bound is imposed because canonical test prefixes track
/// arbitrarily nested Rust module and impl-owner paths.
#[verin::domain(non_empty, predicate(ValidPrefixPath), error_copy)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TestPrefix(String);

impl TestPrefix {
    /// Construct a canonical test prefix from individually validated non-raw path segments.
    ///
    /// # Errors
    ///
    /// Returns [`TestPrefixError::Empty`] if `segments` is empty, or
    /// [`TestPrefixError::ValidPrefixPath`] if any segment is empty, contains `::`, uses `r#`,
    /// or is not an exact Rust identifier.
    #[inline]
    pub fn from_segments<S>(segments: &[S]) -> Result<Self, TestPrefixError>
    where
        S: AsRef<str>,
    {
        let parts: Vec<&str> = segments.iter().map(AsRef::as_ref).collect();
        if parts.is_empty() {
            return Err(TestPrefixError::Empty);
        }
        if parts.iter().any(|segment| segment.contains("::")) {
            return Err(TestPrefixError::ValidPrefixPath(
                BadPrefixPath::InvalidSegment,
            ));
        }
        Self::try_new(format!("{}::", parts.join("::")))
    }

    /// Return the canonical prefix with its trailing `::` removed.
    #[inline]
    #[must_use]
    pub fn without_trailing_colons(&self) -> &str {
        self.as_inner().trim_end_matches("::")
    }
}

/// External integration-test shorthand prefix without an inserted `tests` or `proptests` segment.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ExternalShorthand(TestPrefix);

impl ExternalShorthand {
    /// Borrow the underlying canonical [`TestPrefix`].
    #[inline]
    #[must_use]
    pub const fn as_test_prefix(&self) -> &TestPrefix {
        &self.0
    }

    /// Construct a validated external shorthand prefix from individual non-raw path segments.
    ///
    /// # Errors
    ///
    /// Returns [`TestPrefixError`] if `segments` is empty or any segment is not a valid non-raw
    /// Rust identifier.
    #[inline]
    pub fn from_segments<S>(segments: &[S]) -> Result<Self, TestPrefixError>
    where
        S: AsRef<str>,
    {
        TestPrefix::from_segments(segments).map(Self)
    }
}

/// Completeness of one Cargo target's unselected source-file inventory.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum InventoryCompleteness {
    /// Every unselected source file in this target indexed cleanly.
    #[default]
    Complete,
    /// Target inventory was unavailable as a whole, disabling all external shorthands.
    IncompleteAll,
    /// At least one unselected module failed to index, disabling all shorthands and blocking
    /// canonical uniqueness proofs inside those modules.
    IncompleteModules {
        /// First failed lexical module path.
        first: Vec<String>,
        /// Any additional failed lexical module paths.
        rest: Vec<Vec<String>>,
    },
}

impl InventoryCompleteness {
    /// Iterate over every failed lexical module path recorded for this target.
    #[inline]
    pub fn failed_modules(&self) -> impl Iterator<Item = &[String]> {
        let (first, rest) = match self {
            Self::Complete | Self::IncompleteAll => (None, &[][..]),
            Self::IncompleteModules { first, rest } => (Some(first.as_slice()), rest.as_slice()),
        };
        first.into_iter().chain(rest.iter().map(Vec::as_slice))
    }

    /// Build a constructive completeness record from a list of failed lexical module paths.
    #[inline]
    #[must_use]
    pub fn from_modules(modules: Vec<Vec<String>>) -> Self {
        let mut iter = modules.into_iter();
        iter.next()
            .map_or(Self::Complete, |first| Self::IncompleteModules {
                first,
                rest: iter.collect(),
            })
    }

    /// Whether external shorthands must be disabled for this target.
    #[inline]
    #[must_use]
    pub const fn is_incomplete(&self) -> bool {
        !matches!(*self, Self::Complete)
    }
}

/// Confirm a canonical prefix body (without trailing `::`) has valid non-raw identifier segments.
fn is_valid_prefix_body(body: &str) -> bool {
    !body.is_empty() && body.split("::").all(is_valid_prefix_segment)
}

/// Confirm one canonical prefix segment is a valid non-raw Rust identifier.
fn is_valid_prefix_segment(segment: &str) -> bool {
    !segment.starts_with("r#") && is_valid_test_segment(segment)
}

/// Confirm a libtest terse name is a valid `::`-separated Rust identifier path.
fn is_valid_test_path(name: &str) -> bool {
    !name.is_empty() && name.split("::").all(is_valid_test_segment)
}

/// Confirm one `::`-delimited segment is an exact Rust identifier (or edition-2015 keyword such as `try`)
/// with no surrounding whitespace, comments, control characters, BOM, or standalone `_`.
fn is_valid_test_segment(segment: &str) -> bool {
    use syn::ext::IdentExt as _;
    use syn::parse::Parser as _;

    if segment.is_empty()
        || matches!(segment, "_" | "self" | "Self" | "super" | "crate")
        || segment.starts_with('\u{feff}')
        || segment
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || segment.contains('/')
    {
        return false;
    }
    syn::Ident::parse_any
        .parse_str(segment)
        .is_ok_and(|ident| ident == segment)
}

#[cfg(test)]
mod tests {
    mod valid_function_identity {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "valid fixture function identities must construct and round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadFunctionIdentity, FunctionIdentity, FunctionIdentityError,
                        ValidFunctionIdentity,
                    };
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    #[test]
                    fn admits_trimmed_unicode_and_const_generic_literals_and_rejects_outer_padding()
                    {
                        for valid in [
                            "alpha",
                            "sub::entry",
                            "caf\u{e9}",
                            "Gr\u{f6}\u{df}e::gr\u{f6}\u{df}e",
                            "parser::Policy<R>::parse",
                            "serde::<[T; N] as ::core::fmt::Display>::fmt",
                            "const_str::Tag<\"\u{e9}\">::value",
                            "Tag<{ \"a\nb\".len() }>::read",
                            "Tag<{ r\"a\\nb\".len() }>::read",
                            "Tag<{ \"a\tb\".len() }>::read",
                            "Tag<{ r\"a\\tb\".len() }>::read",
                        ] {
                            assert_eq!(ValidFunctionIdentity::check(valid), Ok(()), "{valid:?}");
                            let parsed = FunctionIdentity::try_new(valid.to_owned())
                                .expect("valid function identity");
                            assert_eq!(parsed.as_inner(), valid);
                            assert_eq!(to_value(&parsed).expect("serialize"), json!(valid));
                            let decoded: FunctionIdentity =
                                from_value(json!(valid)).expect("deserialize");
                            assert_eq!(decoded, parsed);
                        }
                        let real_nl = FunctionIdentity::try_new(String::from(
                            "Tag<{ \"a\nb\".len() }>::read",
                        ))
                        .expect("real newline");
                        let raw_nl = FunctionIdentity::try_new(String::from(
                            "Tag<{ r\"a\\nb\".len() }>::read",
                        ))
                        .expect("raw escaped newline");
                        assert_ne!(real_nl, raw_nl);

                        assert_eq!(
                            FunctionIdentity::try_new(String::new()),
                            Err(FunctionIdentityError::Empty)
                        );
                        for padded in [
                            " ",
                            " alpha",
                            "alpha ",
                            "\nalpha",
                            "alpha\n",
                            "\talpha",
                            "alpha\t",
                            "\u{a0}alpha",
                        ] {
                            assert_eq!(
                                FunctionIdentity::try_new(padded.to_owned()),
                                Err(FunctionIdentityError::ValidFunctionIdentity(
                                    BadFunctionIdentity
                                )),
                                "{padded:?}"
                            );
                            let _err = from_value::<FunctionIdentity>(json!(padded))
                                .expect_err("padded JSON function identity");
                        }
                    }
                }
            }
        }
    }

    mod external_shorthand {
        mod as_test_prefix {
            #![expect(
                clippy::expect_used,
                reason = "valid external shorthand fixtures must construct cleanly"
            )]
            use super::super::super::{ExternalShorthand, TestPrefix};

            #[test]
            fn borrows_underlying_canonical_test_prefix() {
                let shorthand = ExternalShorthand::from_segments(&["ops", "entry"])
                    .expect("valid external shorthand");
                let expected = TestPrefix::from_segments(&["ops", "entry"]).expect("valid prefix");
                assert_eq!(shorthand.as_test_prefix(), &expected);
            }
        }

        mod from_segments {
            #![expect(
                clippy::expect_used,
                reason = "valid external shorthand fixtures must construct cleanly"
            )]
            use super::super::super::{BadPrefixPath, ExternalShorthand, TestPrefixError};

            #[test]
            fn constructs_validated_shorthand_and_rejects_invalid_segments() {
                let shorthand = ExternalShorthand::from_segments(&["ops", "caf\u{e9}"])
                    .expect("valid shorthand");
                assert_eq!(shorthand.as_test_prefix().as_inner(), "ops::caf\u{e9}::");

                assert_eq!(
                    ExternalShorthand::from_segments::<&str>(&[]),
                    Err(TestPrefixError::Empty)
                );
                assert_eq!(
                    ExternalShorthand::from_segments(&["ops::entry"]),
                    Err(TestPrefixError::ValidPrefixPath(
                        BadPrefixPath::InvalidSegment
                    ))
                );
                assert_eq!(
                    ExternalShorthand::from_segments(&["r#type"]),
                    Err(TestPrefixError::ValidPrefixPath(
                        BadPrefixPath::InvalidSegment
                    ))
                );
            }
        }
    }

    mod inventory_completeness {
        mod failed_modules {
            use super::super::super::InventoryCompleteness;

            #[test]
            fn yields_empty_for_complete_and_all_and_every_recorded_module_otherwise() {
                assert_eq!(InventoryCompleteness::Complete.failed_modules().count(), 0);
                assert_eq!(
                    InventoryCompleteness::IncompleteAll
                        .failed_modules()
                        .count(),
                    0
                );
                let modules =
                    InventoryCompleteness::from_modules(vec![vec![], vec![String::from("ops")]]);
                assert_eq!(
                    modules.failed_modules().collect::<Vec<_>>(),
                    vec![&[][..], &[String::from("ops")][..]]
                );
            }
        }

        mod from_modules {
            use super::super::super::InventoryCompleteness;

            #[test]
            fn maps_empty_to_complete_and_non_empty_to_incomplete_modules() {
                assert_eq!(
                    InventoryCompleteness::from_modules(Vec::new()),
                    InventoryCompleteness::Complete
                );
                assert_eq!(
                    InventoryCompleteness::from_modules(vec![
                        vec![String::from("a")],
                        vec![String::from("b")],
                    ]),
                    InventoryCompleteness::IncompleteModules {
                        first: vec![String::from("a")],
                        rest: vec![vec![String::from("b")]],
                    }
                );
            }
        }

        mod is_incomplete {
            use super::super::super::InventoryCompleteness;

            #[test]
            fn returns_false_only_for_complete() {
                assert!(!InventoryCompleteness::Complete.is_incomplete());
                assert!(InventoryCompleteness::IncompleteAll.is_incomplete());
                assert!(InventoryCompleteness::from_modules(vec![vec![]]).is_incomplete());
            }
        }
    }

    mod test_name {
        mod normalized {
            #![expect(
                clippy::expect_used,
                reason = "valid test path fixtures must construct cleanly"
            )]
            use super::super::super::TestName;

            #[test]
            fn strips_raw_identifier_prefixes_while_preserving_original_spelling() {
                let raw = TestName::try_new(String::from("ops::tests::r#type::r#match::case_1"))
                    .expect("valid raw test name");
                assert_eq!(raw.as_inner(), "ops::tests::r#type::r#match::case_1");
                assert_eq!(raw.normalized(), "ops::tests::type::match::case_1");
            }
        }

        mod normalized_parent {
            #![expect(
                clippy::expect_used,
                reason = "valid test path fixtures must construct cleanly"
            )]
            use super::super::super::TestName;

            #[test]
            fn returns_normalized_parent_prefix_or_none_for_top_level_leaf() {
                let nested = TestName::try_new(String::from("ops::tests::r#type::case"))
                    .expect("nested test name");
                assert_eq!(
                    nested.normalized_parent().as_deref(),
                    Some("ops::tests::type")
                );
                let top = TestName::try_new(String::from("leaf")).expect("top-level leaf");
                assert_eq!(top.normalized_parent(), None);
            }
        }
    }

    mod test_prefix {
        mod from_segments {
            #![expect(
                clippy::expect_used,
                reason = "valid segment lists must build canonical test prefixes"
            )]
            use super::super::super::{BadPrefixPath, TestPrefix, TestPrefixError};

            #[test]
            fn validates_segments_individually_and_joins_with_trailing_colons() {
                let built = TestPrefix::from_segments(&["ops", "tests", "caf\u{e9}"])
                    .expect("valid segments");
                assert_eq!(built.as_inner(), "ops::tests::caf\u{e9}::");
                assert_eq!(
                    TestPrefix::from_segments::<&str>(&[]),
                    Err(TestPrefixError::Empty)
                );
                for invalid in [
                    &["a::b"][..],
                    &["tests", "a::b"][..],
                    &["r#type"][..],
                    &["_"][..],
                    &[""][..],
                    &[" a"][..],
                    &["1bad"][..],
                ] {
                    assert_eq!(
                        TestPrefix::from_segments(invalid),
                        Err(TestPrefixError::ValidPrefixPath(
                            BadPrefixPath::InvalidSegment
                        )),
                        "{invalid:?}"
                    );
                }
            }
        }

        mod without_trailing_colons {
            #![expect(
                clippy::expect_used,
                reason = "valid test prefix fixtures must construct cleanly"
            )]
            use super::super::super::TestPrefix;

            #[test]
            fn strips_terminal_separator_from_canonical_prefix() {
                let prefix = TestPrefix::from_segments(&["ops", "tests", "entry"])
                    .expect("valid test prefix");
                assert_eq!(prefix.without_trailing_colons(), "ops::tests::entry");
            }
        }
    }

    mod valid_prefix_path {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "valid canonical test prefixes must construct and round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadPrefixPath, TestPrefix, TestPrefixError, ValidPrefixPath,
                    };
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    #[test]
                    fn enforces_non_raw_identifier_segments_with_trailing_colons() {
                        for valid in [
                            "tests::",
                            "f::try::",
                            "ops::tests::entry::",
                            "caf\u{e9}::proptests::gr\u{f6}\u{df}e::",
                        ] {
                            assert_eq!(ValidPrefixPath::check(valid), Ok(()), "{valid}");
                            let parsed =
                                TestPrefix::try_new(valid.to_owned()).expect("valid test prefix");
                            assert_eq!(parsed.as_inner(), valid);
                            assert_eq!(to_value(&parsed).expect("serialize"), json!(valid));
                            let decoded: TestPrefix =
                                from_value(json!(valid)).expect("deserialize");
                            assert_eq!(decoded, parsed);
                        }
                        assert_eq!(
                            TestPrefix::try_new(String::new()),
                            Err(TestPrefixError::Empty)
                        );
                        assert_eq!(
                            ValidPrefixPath::check(""),
                            Err(BadPrefixPath::MissingTrailingColons)
                        );
                        for missing_colons in ["tests", "ops::tests::entry", "tests:"] {
                            assert_eq!(
                                TestPrefix::try_new(missing_colons.to_owned()),
                                Err(TestPrefixError::ValidPrefixPath(
                                    BadPrefixPath::MissingTrailingColons
                                )),
                                "{missing_colons:?}"
                            );
                            let _err = from_value::<TestPrefix>(json!(missing_colons))
                                .expect_err("invalid JSON prefix");
                        }
                        for invalid_segment in [
                            "::",
                            "::a::",
                            "a::::b::",
                            "_::",
                            "tests::_::",
                            "tests::r#type::",
                            " a::",
                            "a ::b::",
                            "a /*c*/::",
                            "\u{feff}a::",
                            "tests::1bad::",
                        ] {
                            assert_eq!(
                                TestPrefix::try_new(invalid_segment.to_owned()),
                                Err(TestPrefixError::ValidPrefixPath(
                                    BadPrefixPath::InvalidSegment
                                )),
                                "{invalid_segment:?}"
                            );
                            let _err = from_value::<TestPrefix>(json!(invalid_segment))
                                .expect_err("invalid JSON prefix segment");
                        }
                    }
                }
            }
        }
    }

    mod valid_test_path {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "valid test path fixtures must construct and round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadTestPath, TestName, TestNameError, ValidTestPath,
                    };
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    #[test]
                    fn enforces_exact_rust_identifier_path_segments() {
                        for valid in [
                            "leaf",
                            "f::try",
                            "tests::f::q\u{0301}",
                            "tests::r#type::case_1",
                            "caf\u{e9}::tests::gr\u{f6}\u{df}e::case",
                        ] {
                            assert_eq!(ValidTestPath::check(valid), Ok(()), "{valid}");
                            let parsed =
                                TestName::try_new(valid.to_owned()).expect("valid test name");
                            assert_eq!(parsed.as_inner(), valid);
                            assert_eq!(to_value(&parsed).expect("serialize"), json!(valid));
                            let decoded: TestName = from_value(json!(valid)).expect("deserialize");
                            assert_eq!(decoded, parsed);
                        }
                        assert_eq!(TestName::try_new(String::new()), Err(TestNameError::Empty));
                        assert_eq!(ValidTestPath::check(""), Err(BadTestPath));
                        for invalid in [
                            "::",
                            "::a",
                            "a::",
                            "a::::b",
                            "_",
                            "self",
                            "Self",
                            "super",
                            "crate",
                            "tests::_::case",
                            "tests::self::case",
                            "tests::super::case",
                            "tests::crate::case",
                            "tests::Self::case",
                            " a",
                            "a ",
                            "a:: b",
                            "a\n::b",
                            "a\0b",
                            "a/b",
                            "a /* c */::b",
                            "a::b // x",
                            "\u{feff}a::b",
                            "a\u{200e}",
                            "1bad",
                            "tests::f::bad name",
                            "tests::r#self::case",
                            "tests::r#super::case",
                            "tests::r#crate::case",
                            "tests::r#Self::case",
                        ] {
                            assert_eq!(
                                TestName::try_new(invalid.to_owned()),
                                Err(TestNameError::ValidTestPath(BadTestPath)),
                                "{invalid:?}"
                            );
                            let _err = from_value::<TestName>(json!(invalid))
                                .expect_err("invalid JSON test name");
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod valid_function_identity {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "generated valid function identities must round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadFunctionIdentity, FunctionIdentity, FunctionIdentityError,
                        ValidFunctionIdentity,
                    };
                    use proptest::prelude::*;
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    proptest! {
                        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                        #[test]
                        fn round_trips_trimmed_identities_and_rejects_outer_whitespace(
                            module in prop_oneof![
                                "[a-z][a-z0-9_]{0,6}",
                                Just(String::from("caf\u{e9}")),
                                Just(String::from("Gr\u{f6}\u{df}e")),
                            ],
                            member in "[a-z][a-z0-9_]{0,6}",
                            pad in prop_oneof![Just(' '), Just('\n'), Just('\r'), Just('\t')],
                        ) {
                            let valid = format!("{module}::{member}");
                            prop_assert_eq!(ValidFunctionIdentity::check(&valid), Ok(()));
                            let parsed = FunctionIdentity::try_new(valid.clone()).expect("valid id");
                            prop_assert_eq!(parsed.as_inner(), &valid);
                            prop_assert_eq!(to_value(&parsed).expect("serialize"), json!(valid));
                            let decoded: FunctionIdentity = from_value(json!(valid)).expect("deserialize");
                            prop_assert_eq!(decoded, parsed);

                            let with_nl = FunctionIdentity::try_new(format!("{module}<\"a\nb\">::{member}"))
                                .expect("interior newline admitted");
                            let with_escaped_nl = FunctionIdentity::try_new(format!("{module}<r\"a\\nb\">::{member}"))
                                .expect("raw escaped newline admitted");
                            prop_assert_ne!(with_nl, with_escaped_nl);

                            let leading = format!("{pad}{valid}");
                            prop_assert_eq!(
                                FunctionIdentity::try_new(leading.clone()),
                                Err(FunctionIdentityError::ValidFunctionIdentity(
                                    BadFunctionIdentity
                                ))
                            );
                            prop_assert!(from_value::<FunctionIdentity>(json!(leading)).is_err());
                            let trailing = format!("{valid}{pad}");
                            prop_assert_eq!(
                                FunctionIdentity::try_new(trailing.clone()),
                                Err(FunctionIdentityError::ValidFunctionIdentity(
                                    BadFunctionIdentity
                                ))
                            );
                            prop_assert!(from_value::<FunctionIdentity>(json!(trailing)).is_err());
                            prop_assert!(from_value::<FunctionIdentity>(json!("")).is_err());
                        }
                    }
                }
            }
        }
    }

    mod external_shorthand {
        mod as_test_prefix {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must construct external shorthands"
            )]
            use super::super::super::{ExternalShorthand, TestPrefix};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn matches_test_prefix_built_from_the_same_segments(
                    segments in vec("seg_[a-z]{1,5}", 1..4),
                ) {
                    let shorthand = ExternalShorthand::from_segments(&segments).expect("valid shorthand");
                    let prefix = TestPrefix::from_segments(&segments).expect("valid prefix");
                    prop_assert_eq!(shorthand.as_test_prefix(), &prefix);
                }
            }
        }

        mod from_segments {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must construct shorthands cleanly"
            )]
            use super::super::super::{BadPrefixPath, ExternalShorthand, TestPrefixError};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn constructs_valid_shorthands_and_rejects_empty_or_invalid_segments(
                    segments in vec("seg_[a-z]{1,5}", 1..4),
                ) {
                    let shorthand = ExternalShorthand::from_segments(&segments).expect("valid shorthand");
                    let expected = format!("{}::", segments.join("::"));
                    prop_assert_eq!(shorthand.as_test_prefix().as_inner(), &expected);

                    prop_assert_eq!(
                        ExternalShorthand::from_segments::<&str>(&[]),
                        Err(TestPrefixError::Empty)
                    );
                    let first = segments.first().expect("non-empty segments");
                    prop_assert_eq!(
                        ExternalShorthand::from_segments(&[format!("{first}::extra")]),
                        Err(TestPrefixError::ValidPrefixPath(BadPrefixPath::InvalidSegment))
                    );
                }
            }
        }
    }

    mod inventory_completeness {
        mod failed_modules {
            use super::super::super::InventoryCompleteness;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn yields_exact_sequence_recorded_by_from_modules(
                    modules in vec(vec("[a-z]{1,6}", 0..3), 0..4),
                ) {
                    let state = InventoryCompleteness::from_modules(modules.clone());
                    let observed: Vec<Vec<String>> = state
                        .failed_modules()
                        .map(<[String]>::to_vec)
                        .collect();
                    prop_assert_eq!(observed, modules);
                }
            }
        }

        mod from_modules {
            use super::super::super::InventoryCompleteness;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn builds_incomplete_modules_for_every_non_empty_list(
                    first in vec("[a-z]{1,6}", 0..3),
                    rest in vec(vec("[a-z]{1,6}", 0..3), 0..3),
                ) {
                    let mut all = vec![first.clone()];
                    all.extend(rest.iter().cloned());
                    prop_assert_eq!(
                        InventoryCompleteness::from_modules(all),
                        InventoryCompleteness::IncompleteModules { first, rest }
                    );
                }
            }
        }

        mod is_incomplete {
            use super::super::super::InventoryCompleteness;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn agrees_with_non_empty_module_failures(
                    modules in vec(vec("[a-z]{1,6}", 0..3), 0..4),
                ) {
                    let state = InventoryCompleteness::from_modules(modules.clone());
                    prop_assert_eq!(state.is_incomplete(), !modules.is_empty());
                }
            }
        }
    }

    mod test_name {
        mod normalized {
            #![expect(
                clippy::expect_used,
                reason = "generated raw non-reserved identifiers are valid Rust paths"
            )]
            use super::super::super::TestName;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn removes_every_raw_prefix_from_valid_segments(
                    segments in vec("seg_[a-z]{1,5}", 1..4),
                ) {
                    let raw_joined = segments
                        .iter()
                        .map(|seg| format!("r#{seg}"))
                        .collect::<Vec<_>>()
                        .join("::");
                    let name = TestName::try_new(raw_joined).expect("valid raw test name");
                    prop_assert_eq!(name.normalized(), segments.join("::"));
                }
            }
        }

        mod normalized_parent {
            #![expect(
                clippy::expect_used,
                reason = "generated identifiers form valid Rust test paths"
            )]
            use super::super::super::TestName;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn returns_parent_path_before_leaf_segment(
                    parents in vec("mod_[a-z]{1,5}", 1..4),
                    leaf in "case_[a-z]{1,5}",
                ) {
                    let raw = format!(
                        "{}::r#{leaf}",
                        parents
                            .iter()
                            .map(|seg| format!("r#{seg}"))
                            .collect::<Vec<_>>()
                            .join("::")
                    );
                    let name = TestName::try_new(raw).expect("valid test name");
                    prop_assert_eq!(name.normalized_parent(), Some(parents.join("::")));
                }
            }
        }
    }

    mod test_prefix {
        mod from_segments {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must build canonical test prefixes"
            )]
            use super::super::super::{BadPrefixPath, TestPrefix, TestPrefixError};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn joins_valid_segments_and_rejects_empty_embedded_colons_or_raw_segments(
                    segments in vec("seg_[a-z]{1,5}", 1..4),
                ) {
                    let built = TestPrefix::from_segments(&segments).expect("valid segments");
                    prop_assert_eq!(built.as_inner(), &format!("{}::", segments.join("::")));
                    prop_assert_eq!(
                        TestPrefix::from_segments::<&str>(&[]),
                        Err(TestPrefixError::Empty)
                    );
                    let first = segments.first().expect("non-empty segments");
                    let embedded = format!("{first}::extra");
                    prop_assert_eq!(
                        TestPrefix::from_segments(&[embedded.as_str()]),
                        Err(TestPrefixError::ValidPrefixPath(BadPrefixPath::InvalidSegment))
                    );
                    let raw = format!("r#{first}");
                    prop_assert_eq!(
                        TestPrefix::from_segments(&[raw.as_str()]),
                        Err(TestPrefixError::ValidPrefixPath(BadPrefixPath::InvalidSegment))
                    );
                }
            }
        }

        mod without_trailing_colons {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must build canonical test prefixes"
            )]
            use super::super::super::TestPrefix;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn recovers_exact_joined_segments_without_trailing_separator(
                    segments in vec("seg_[a-z]{1,5}", 1..4),
                ) {
                    let prefix = TestPrefix::from_segments(&segments).expect("valid prefix");
                    prop_assert_eq!(prefix.without_trailing_colons(), segments.join("::"));
                }
            }
        }
    }

    mod valid_prefix_path {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "generated canonical test prefixes must round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadPrefixPath, TestPrefix, TestPrefixError, ValidPrefixPath,
                    };
                    use proptest::collection::vec;
                    use proptest::prelude::*;
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    proptest! {
                        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                        #[test]
                        fn round_trips_valid_prefixes_and_rejects_missing_colons_bare_or_raw(
                            segments in vec("id_[a-z]{1,5}", 1..4),
                        ) {
                            let body = segments.join("::");
                            let valid = format!("{body}::");
                            prop_assert_eq!(ValidPrefixPath::check(&valid), Ok(()));
                            let parsed = TestPrefix::try_new(valid.clone()).expect("valid prefix");
                            prop_assert_eq!(parsed.as_inner(), &valid);
                            prop_assert_eq!(to_value(&parsed).expect("serialize"), json!(valid));
                            let decoded: TestPrefix = from_value(json!(valid)).expect("deserialize");
                            prop_assert_eq!(decoded, parsed);

                            prop_assert_eq!(
                                TestPrefix::try_new(body.clone()),
                                Err(TestPrefixError::ValidPrefixPath(
                                    BadPrefixPath::MissingTrailingColons
                                ))
                            );
                            prop_assert!(from_value::<TestPrefix>(json!(body)).is_err());
                            prop_assert_eq!(
                                ValidPrefixPath::check("::"),
                                Err(BadPrefixPath::InvalidSegment)
                            );
                            prop_assert!(from_value::<TestPrefix>(json!("::")).is_err());
                            prop_assert!(from_value::<TestPrefix>(json!("")).is_err());
                            let raw_prefix = format!("r#{valid}");
                            prop_assert_eq!(
                                TestPrefix::try_new(raw_prefix.clone()),
                                Err(TestPrefixError::ValidPrefixPath(BadPrefixPath::InvalidSegment))
                            );
                            prop_assert!(from_value::<TestPrefix>(json!(raw_prefix)).is_err());
                        }
                    }
                }
            }
        }
    }

    mod valid_test_path {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "generated valid test names must round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadTestPath, TestName, TestNameError, ValidTestPath,
                    };
                    use proptest::collection::vec;
                    use proptest::prelude::*;
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    proptest! {
                        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                        #[test]
                        fn round_trips_valid_paths_and_rejects_comments_spaces_or_bom(
                            segments in vec("id_[a-z]{1,5}", 1..4),
                            bad_wrapper in prop_oneof![
                                Just(" "),
                                Just("\n"),
                                Just("\u{feff}"),
                                Just("/*c*/"),
                            ],
                        ) {
                            let valid = segments.join("::");
                            prop_assert_eq!(ValidTestPath::check(&valid), Ok(()));
                            let parsed = TestName::try_new(valid.clone()).expect("valid test name");
                            prop_assert_eq!(parsed.as_inner(), &valid);
                            prop_assert_eq!(to_value(&parsed).expect("serialize"), json!(valid));
                            let decoded: TestName = from_value(json!(valid)).expect("deserialize");
                            prop_assert_eq!(decoded, parsed);

                            prop_assert_eq!(ValidTestPath::check(""), Err(BadTestPath));
                            prop_assert!(from_value::<TestName>(json!("")).is_err());
                            for invalid in [
                                format!("{bad_wrapper}{valid}"),
                                format!("{valid}::"),
                                format!("{valid}\0x"),
                                format!("{valid}/x"),
                                format!("{valid}\u{200e}"),
                                format!("{valid}::1bad"),
                            ] {
                                prop_assert_eq!(
                                    TestName::try_new(invalid.clone()),
                                    Err(TestNameError::ValidTestPath(BadTestPath))
                                );
                                prop_assert!(from_value::<TestName>(json!(invalid)).is_err());
                            }
                            for reserved in ["_", "self", "Self", "super", "crate"] {
                                let reserved_path = format!("{valid}::{reserved}");
                                prop_assert_eq!(
                                    TestName::try_new(reserved_path.clone()),
                                    Err(TestNameError::ValidTestPath(BadTestPath))
                                );
                                prop_assert!(from_value::<TestName>(json!(reserved_path)).is_err());
                            }
                        }
                    }
                }
            }
        }
    }
}
