//! Validated source function identities, test names, prefixes, and suite groupings.

use crate::coverage::strip_raw_segments;
use core::iter::once;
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

/// Cohesive unit, property, and external shorthand prefixes derived from one owner contract.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ClientPrefixes {
    /// External integration-test shorthand prefix without `tests` or `proptests`.
    external_shorthand: ExternalShorthand,
    /// Canonical property-test prefix (`<module>::proptests::<contract>::`).
    property: TestPrefix,
    /// Canonical unit-test prefix (`<module>::tests::<contract>::`).
    unit: TestPrefix,
}

impl ClientPrefixes {
    /// Return the external shorthand prefix for this client contract.
    #[inline]
    #[must_use]
    pub const fn external_shorthand(&self) -> &ExternalShorthand {
        &self.external_shorthand
    }

    /// Construct cohesive unit, property, and external shorthand prefixes from one module path
    /// and non-empty owner contract.
    ///
    /// Snapshots every `AsRef<str>` segment once before validation so interior mutability cannot
    /// cause the three derived prefixes to disagree.
    ///
    /// # Errors
    ///
    /// Returns [`TestPrefixError::Empty`] if `contract` is empty, or
    /// [`TestPrefixError::ValidPrefixPath`] if any module or contract segment is not a valid
    /// non-raw Rust identifier.
    #[inline]
    pub fn from_contract<M, C>(module: &[M], contract: &[C]) -> Result<Self, TestPrefixError>
    where
        M: AsRef<str>,
        C: AsRef<str>,
    {
        let module_parts: Vec<&str> = module.iter().map(AsRef::as_ref).collect();
        let contract_parts: Vec<&str> = contract.iter().map(AsRef::as_ref).collect();
        if contract_parts.is_empty() {
            return Err(TestPrefixError::Empty);
        }
        let ext_parts: Vec<&str> = module_parts
            .iter()
            .chain(&contract_parts)
            .copied()
            .collect();
        let unit_parts: Vec<&str> = module_parts
            .iter()
            .copied()
            .chain(once("tests"))
            .chain(contract_parts.iter().copied())
            .collect();
        let prop_parts: Vec<&str> = module_parts
            .iter()
            .copied()
            .chain(once("proptests"))
            .chain(contract_parts.iter().copied())
            .collect();

        let external_shorthand = ExternalShorthand::from_segments(&ext_parts)?;
        #[expect(
            clippy::return_and_then,
            reason = "external_shorthand already validated every module and contract segment; avoid unreachable `?` branches"
        )]
        TestPrefix::from_segments(&unit_parts).and_then(|unit| {
            TestPrefix::from_segments(&prop_parts).map(|property| Self {
                external_shorthand,
                property,
                unit,
            })
        })
    }

    /// Return the canonical property-test prefix for this client contract.
    #[inline]
    #[must_use]
    pub const fn property(&self) -> &TestPrefix {
        &self.property
    }

    /// Return the canonical unit-test prefix for this client contract.
    #[inline]
    #[must_use]
    pub const fn unit(&self) -> &TestPrefix {
        &self.unit
    }
}

/// Attributable test suites for one indexed function owner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OwnerSuites {
    /// Private helper covered indirectly through zero or more public clients in its module.
    Private(Vec<ClientPrefixes>),
    /// Public owner with its optional direct client prefix triple (`None` for proc-macro shims).
    Public(Option<ClientPrefixes>),
}

impl OwnerSuites {
    /// Borrow the slice of client prefix triples attributable to this owner.
    #[inline]
    #[must_use]
    pub const fn clients(&self) -> &[ClientPrefixes] {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "matching borrowed enum yields slice references directly"
        )]
        match self {
            Self::Private(clients) => clients.as_slice(),
            Self::Public(client) => client.as_slice(),
        }
    }

    /// Whether this owner is directly public (`true`) rather than a private helper (`false`).
    #[inline]
    #[must_use]
    pub const fn is_public(&self) -> bool {
        matches!(*self, Self::Public(_))
    }

    /// Collect the canonical property-test prefixes attributable to this owner.
    #[inline]
    #[must_use]
    pub fn property_prefixes(&self) -> Vec<TestPrefix> {
        self.clients()
            .iter()
            .map(|client| client.property().clone())
            .collect()
    }

    /// Collect the canonical unit-test prefixes attributable to this owner.
    #[inline]
    #[must_use]
    pub fn unit_prefixes(&self) -> Vec<TestPrefix> {
        self.clients()
            .iter()
            .map(|client| client.unit().clone())
            .collect()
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

    mod client_prefixes {
        mod external_shorthand {
            #![expect(
                clippy::expect_used,
                reason = "valid contract segments must build cohesive client prefixes"
            )]
            use super::super::super::{ClientPrefixes, ExternalShorthand};

            #[test]
            fn returns_shorthand_matching_module_and_contract_segments() {
                let prefixes = ClientPrefixes::from_contract(&["ops"], &["alpha"])
                    .expect("valid client prefixes");
                let expected =
                    ExternalShorthand::from_segments(&["ops", "alpha"]).expect("valid shorthand");
                assert_eq!(prefixes.external_shorthand(), &expected);
            }
        }

        mod from_contract {
            #![expect(
                clippy::expect_used,
                reason = "valid contract segments must build cohesive client prefixes"
            )]
            use super::super::super::{BadPrefixPath, ClientPrefixes, TestPrefixError};
            use core::cell::Cell;

            struct FlippingSegment(Cell<bool>);

            impl AsRef<str> for FlippingSegment {
                fn as_ref(&self) -> &str {
                    if self.0.replace(true) {
                        "mutated"
                    } else {
                        "alpha"
                    }
                }
            }

            #[test]
            fn builds_cohesive_prefixes_snapshots_segments_once_and_rejects_empty_or_invalid() {
                let nested = ClientPrefixes::from_contract(&["ops", "sub"], &["ty", "entry"])
                    .expect("nested client prefixes");
                assert_eq!(nested.unit().as_inner(), "ops::sub::tests::ty::entry::");
                assert_eq!(
                    nested.property().as_inner(),
                    "ops::sub::proptests::ty::entry::"
                );
                assert_eq!(
                    nested.external_shorthand().as_test_prefix().as_inner(),
                    "ops::sub::ty::entry::"
                );

                let root = ClientPrefixes::from_contract::<&str, _>(&[], &["entry"])
                    .expect("crate-root client prefixes");
                assert_eq!(root.unit().as_inner(), "tests::entry::");
                assert_eq!(root.property().as_inner(), "proptests::entry::");
                assert_eq!(
                    root.external_shorthand().as_test_prefix().as_inner(),
                    "entry::"
                );

                let module = [FlippingSegment(Cell::new(false))];
                let contract = [FlippingSegment(Cell::new(false))];
                let snapshotted =
                    ClientPrefixes::from_contract(&module, &contract).expect("snapshotted");
                assert_eq!(snapshotted.unit().as_inner(), "alpha::tests::alpha::");
                assert_eq!(
                    snapshotted.property().as_inner(),
                    "alpha::proptests::alpha::"
                );
                assert_eq!(
                    snapshotted.external_shorthand().as_test_prefix().as_inner(),
                    "alpha::alpha::"
                );

                assert_eq!(
                    ClientPrefixes::from_contract::<_, &str>(&["ops"], &[]),
                    Err(TestPrefixError::Empty)
                );
                assert_eq!(
                    ClientPrefixes::from_contract::<&str, &str>(&[], &[]),
                    Err(TestPrefixError::Empty)
                );
                assert_eq!(
                    ClientPrefixes::from_contract(&["r#type"], &["entry"]),
                    Err(TestPrefixError::ValidPrefixPath(
                        BadPrefixPath::InvalidSegment
                    ))
                );
                assert_eq!(
                    ClientPrefixes::from_contract(&["ops"], &["a::b"]),
                    Err(TestPrefixError::ValidPrefixPath(
                        BadPrefixPath::InvalidSegment
                    ))
                );
            }
        }

        mod property {
            #![expect(
                clippy::expect_used,
                reason = "valid contract segments must build cohesive client prefixes"
            )]
            use super::super::super::{ClientPrefixes, TestPrefix};

            #[test]
            fn returns_proptests_prefix_for_contract() {
                let prefixes = ClientPrefixes::from_contract(&["ops"], &["alpha"])
                    .expect("valid client prefixes");
                let expected = TestPrefix::from_segments(&["ops", "proptests", "alpha"])
                    .expect("valid prefix");
                assert_eq!(prefixes.property(), &expected);
            }
        }

        mod unit {
            #![expect(
                clippy::expect_used,
                reason = "valid contract segments must build cohesive client prefixes"
            )]
            use super::super::super::{ClientPrefixes, TestPrefix};

            #[test]
            fn returns_tests_prefix_for_contract() {
                let prefixes = ClientPrefixes::from_contract(&["ops"], &["alpha"])
                    .expect("valid client prefixes");
                let expected =
                    TestPrefix::from_segments(&["ops", "tests", "alpha"]).expect("valid prefix");
                assert_eq!(prefixes.unit(), &expected);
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

    mod owner_suites {
        mod clients {
            #![expect(
                clippy::expect_used,
                reason = "valid client prefix fixtures must construct cleanly"
            )]
            use super::super::super::{ClientPrefixes, OwnerSuites};
            use core::slice::from_ref;

            #[test]
            fn returns_public_optional_slice_and_private_client_slice() {
                let first = ClientPrefixes::from_contract(&["ops"], &["alpha"]).expect("first");
                let second = ClientPrefixes::from_contract(&["ops"], &["beta"]).expect("second");

                assert_eq!(OwnerSuites::Public(None).clients(), &[]);
                assert_eq!(
                    OwnerSuites::Public(Some(first.clone())).clients(),
                    from_ref(&first)
                );
                assert_eq!(
                    OwnerSuites::Private(vec![first.clone(), second.clone()]).clients(),
                    &[first, second]
                );
            }
        }

        mod is_public {
            #![expect(
                clippy::expect_used,
                reason = "valid client prefix fixtures must construct cleanly"
            )]
            use super::super::super::{ClientPrefixes, OwnerSuites};

            #[test]
            fn distinguishes_public_owners_from_private_helpers() {
                let client = ClientPrefixes::from_contract(&["ops"], &["alpha"]).expect("client");
                assert!(OwnerSuites::Public(None).is_public());
                assert!(OwnerSuites::Public(Some(client.clone())).is_public());
                assert!(!OwnerSuites::Private(Vec::new()).is_public());
                assert!(!OwnerSuites::Private(vec![client]).is_public());
            }
        }

        mod property_prefixes {
            #![expect(
                clippy::expect_used,
                reason = "valid client prefix fixtures must construct cleanly"
            )]
            use super::super::super::{ClientPrefixes, OwnerSuites};

            #[test]
            fn collects_every_client_property_prefix_in_order() {
                let first = ClientPrefixes::from_contract(&["ops"], &["alpha"]).expect("first");
                let second = ClientPrefixes::from_contract(&["ops"], &["beta"]).expect("second");
                let suites = OwnerSuites::Private(vec![first.clone(), second.clone()]);
                assert_eq!(
                    suites.property_prefixes(),
                    vec![first.property().clone(), second.property().clone()]
                );
                assert_eq!(OwnerSuites::Public(None).property_prefixes(), Vec::new());
            }
        }

        mod unit_prefixes {
            #![expect(
                clippy::expect_used,
                reason = "valid client prefix fixtures must construct cleanly"
            )]
            use super::super::super::{ClientPrefixes, OwnerSuites};

            #[test]
            fn collects_every_client_unit_prefix_in_order() {
                let first = ClientPrefixes::from_contract(&["ops"], &["alpha"]).expect("first");
                let second = ClientPrefixes::from_contract(&["ops"], &["beta"]).expect("second");
                let suites = OwnerSuites::Private(vec![first.clone(), second.clone()]);
                assert_eq!(
                    suites.unit_prefixes(),
                    vec![first.unit().clone(), second.unit().clone()]
                );
                assert_eq!(OwnerSuites::Public(None).unit_prefixes(), Vec::new());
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

    mod client_prefixes {
        mod external_shorthand {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must build cohesive client prefixes"
            )]
            use super::super::super::{ClientPrefixes, ExternalShorthand};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn equals_module_followed_by_contract_shorthand(
                    module in vec("mod_[a-z]{1,5}", 0..3),
                    contract in vec("fn_[a-z]{1,5}", 1..3),
                ) {
                    let prefixes =
                        ClientPrefixes::from_contract(&module, &contract).expect("valid prefixes");
                    let mut all = module;
                    all.extend(contract);
                    let expected = ExternalShorthand::from_segments(&all).expect("valid shorthand");
                    prop_assert_eq!(prefixes.external_shorthand(), &expected);
                }
            }
        }

        mod from_contract {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must build cohesive client prefixes"
            )]
            use super::super::super::{BadPrefixPath, ClientPrefixes, TestPrefixError};
            use core::iter::once;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn derives_all_three_prefixes_from_one_contract_and_rejects_empty_or_invalid(
                    module in vec("mod_[a-z]{1,5}", 0..3),
                    contract in vec("fn_[a-z]{1,5}", 1..3),
                ) {
                    let prefixes =
                        ClientPrefixes::from_contract(&module, &contract).expect("valid prefixes");
                    let expected_unit: Vec<&str> = module
                        .iter()
                        .map(String::as_str)
                        .chain(once("tests"))
                        .chain(contract.iter().map(String::as_str))
                        .collect();
                    let expected_prop: Vec<&str> = module
                        .iter()
                        .map(String::as_str)
                        .chain(once("proptests"))
                        .chain(contract.iter().map(String::as_str))
                        .collect();
                    let expected_ext: Vec<&str> = module
                        .iter()
                        .map(String::as_str)
                        .chain(contract.iter().map(String::as_str))
                        .collect();
                    prop_assert_eq!(
                        prefixes.unit().as_inner(),
                        &format!("{}::", expected_unit.join("::"))
                    );
                    prop_assert_eq!(
                        prefixes.property().as_inner(),
                        &format!("{}::", expected_prop.join("::"))
                    );
                    prop_assert_eq!(
                        prefixes.external_shorthand().as_test_prefix().as_inner(),
                        &format!("{}::", expected_ext.join("::"))
                    );

                    prop_assert_eq!(
                        ClientPrefixes::from_contract::<_, &str>(&module, &[]),
                        Err(TestPrefixError::Empty)
                    );
                    prop_assert_eq!(
                        ClientPrefixes::from_contract(&module, &["r#type"]),
                        Err(TestPrefixError::ValidPrefixPath(BadPrefixPath::InvalidSegment))
                    );
                }
            }
        }

        mod property {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must build cohesive client prefixes"
            )]
            use super::super::super::{ClientPrefixes, TestPrefix};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn inserts_proptests_between_module_and_contract(
                    module in vec("mod_[a-z]{1,5}", 0..3),
                    contract in vec("fn_[a-z]{1,5}", 1..3),
                ) {
                    let prefixes =
                        ClientPrefixes::from_contract(&module, &contract).expect("valid prefixes");
                    let mut segments = module;
                    segments.push(String::from("proptests"));
                    segments.extend(contract);
                    let expected = TestPrefix::from_segments(&segments).expect("valid prefix");
                    prop_assert_eq!(prefixes.property(), &expected);
                }
            }
        }

        mod unit {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must build cohesive client prefixes"
            )]
            use super::super::super::{ClientPrefixes, TestPrefix};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn inserts_tests_between_module_and_contract(
                    module in vec("mod_[a-z]{1,5}", 0..3),
                    contract in vec("fn_[a-z]{1,5}", 1..3),
                ) {
                    let prefixes =
                        ClientPrefixes::from_contract(&module, &contract).expect("valid prefixes");
                    let mut segments = module;
                    segments.push(String::from("tests"));
                    segments.extend(contract);
                    let expected = TestPrefix::from_segments(&segments).expect("valid prefix");
                    prop_assert_eq!(prefixes.unit(), &expected);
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

    mod owner_suites {
        mod clients {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must build client prefixes"
            )]
            use super::super::super::{ClientPrefixes, OwnerSuites};
            use core::slice::from_ref;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn exposes_all_private_clients_and_optional_public_client(
                    names in vec("fn_[a-z]{1,5}", 1..4),
                ) {
                    let clients: Vec<ClientPrefixes> = names
                        .iter()
                        .map(|name| ClientPrefixes::from_contract(&["ops"], &[name.as_str()]).expect("client"))
                        .collect();
                    let private = OwnerSuites::Private(clients.clone());
                    prop_assert_eq!(private.clients(), clients.as_slice());

                    let first = clients.first().expect("non-empty").clone();
                    let public = OwnerSuites::Public(Some(first.clone()));
                    prop_assert_eq!(public.clients(), from_ref(&first));
                    prop_assert_eq!(OwnerSuites::Public(None).clients(), &[]);
                }
            }
        }

        mod is_public {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must build client prefixes"
            )]
            use super::super::super::{ClientPrefixes, OwnerSuites};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn returns_true_for_public_and_false_for_private(name in "fn_[a-z]{1,5}") {
                    let client =
                        ClientPrefixes::from_contract(&["ops"], &[name.as_str()]).expect("client");
                    prop_assert!(OwnerSuites::Public(Some(client.clone())).is_public());
                    prop_assert!(OwnerSuites::Public(None).is_public());
                    prop_assert!(!OwnerSuites::Private(vec![client]).is_public());
                }
            }
        }

        mod property_prefixes {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must build client prefixes"
            )]
            use super::super::super::{ClientPrefixes, OwnerSuites};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn projects_property_prefix_for_each_client(names in vec("fn_[a-z]{1,5}", 0..4)) {
                    let clients: Vec<ClientPrefixes> = names
                        .iter()
                        .map(|name| ClientPrefixes::from_contract(&["ops"], &[name.as_str()]).expect("client"))
                        .collect();
                    let expected: Vec<_> = clients
                        .iter()
                        .map(|client| client.property().clone())
                        .collect();
                    let suites = OwnerSuites::Private(clients);
                    prop_assert_eq!(suites.property_prefixes(), expected);
                }
            }
        }

        mod unit_prefixes {
            #![expect(
                clippy::expect_used,
                reason = "generated valid segments must build client prefixes"
            )]
            use super::super::super::{ClientPrefixes, OwnerSuites};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn projects_unit_prefix_for_each_client(names in vec("fn_[a-z]{1,5}", 0..4)) {
                    let clients: Vec<ClientPrefixes> = names
                        .iter()
                        .map(|name| ClientPrefixes::from_contract(&["ops"], &[name.as_str()]).expect("client"))
                        .collect();
                    let expected: Vec<_> = clients
                        .iter()
                        .map(|client| client.unit().clone())
                        .collect();
                    let suites = OwnerSuites::Private(clients);
                    prop_assert_eq!(suites.unit_prefixes(), expected);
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
