//! Validated source function identities, test names, prefixes, and suite groupings.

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
}
