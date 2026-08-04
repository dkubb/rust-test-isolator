//! Configuration activity for `cfg` and `cfg_attr` predicates
//! (ARCHITECTURE Section 7.2).
//!
//! The evaluation set combines the pinned compiler's built-in target
//! configuration with the owning package's Cargo-resolved feature
//! set. Atoms outside the built-in universe are unknown, and unknown
//! never degrades into an active assumption: a definite answer is
//! returned only when Kleene three-valued combination proves the
//! result does not depend on any unknown atom. Predicate shapes
//! outside the supported matrix refuse with a typed error rather than
//! evaluating partially.

#![expect(
    clippy::implicit_return,
    reason = "the evaluator uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible evaluation is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the evaluation pipeline from universe to attribute outcome"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]

use core::error;
use core::fmt;
use syn::punctuated::Punctuated;
use syn::{Attribute, Expr, Lit, Meta, Token};

/// The built-in name-only configuration universe of the Rust
/// reference. A name outside this universe is a custom or
/// build-script configuration and evaluates as unknown.
pub const BUILTIN_NAMES: [&str; 8] = [
    "debug_assertions",
    "doc",
    "doctest",
    "miri",
    "proc_macro",
    "test",
    "unix",
    "windows",
];

/// The built-in key-value configuration universe of the Rust
/// reference. A key outside this universe evaluates as unknown.
pub const BUILTIN_KEYS: [&str; 11] = [
    "panic",
    "target_abi",
    "target_arch",
    "target_endian",
    "target_env",
    "target_family",
    "target_feature",
    "target_has_atomic",
    "target_os",
    "target_pointer_width",
    "target_vendor",
];

/// The Cargo feature key. Feature atoms are always decidable because
/// the resolved feature set is complete.
pub const FEATURE_KEY: &str = "feature";

/// One three-valued configuration outcome of ARCHITECTURE
/// Section 7.2.
#[expect(
    clippy::exhaustive_enums,
    reason = "the outcome set is closed by ARCHITECTURE Section 7.2: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// Every gate is proven true; the item is compiled.
    Active,
    /// Some gate is proven false; the item is not compiled.
    Inactive,
    /// The outcome depends on at least one atom the evaluator cannot
    /// decide; discovery must refuse.
    Unknown,
}

impl Activity {
    /// Kleene negation: unknown stays unknown.
    #[inline]
    #[must_use]
    pub const fn negate(self) -> Self {
        match self {
            Self::Active => Self::Inactive,
            Self::Inactive => Self::Active,
            Self::Unknown => Self::Unknown,
        }
    }

    /// Kleene conjunction: a proven-false operand decides the result
    /// even beside an unknown one.
    #[inline]
    #[must_use]
    pub const fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Inactive, _) | (_, Self::Inactive) => Self::Inactive,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::Active, Self::Active) => Self::Active,
        }
    }

    /// Kleene disjunction: a proven-true operand decides the result
    /// even beside an unknown one.
    #[inline]
    #[must_use]
    pub const fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Active, _) | (_, Self::Active) => Self::Active,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::Inactive, Self::Inactive) => Self::Inactive,
        }
    }
}

/// One failure while validating a configuration or evaluating a
/// predicate.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the evaluation failure set is closed by this module's contract: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A configuration input names an atom outside the built-in
    /// universe; the evaluation set is validated fail-closed.
    Universe {
        /// The rejected configuration name or key.
        name: String,
    },
    /// A predicate shape is outside the supported matrix, so it
    /// cannot be evaluated completely.
    Predicate {
        /// The rendered reason the shape is unsupported.
        detail: String,
    },
    /// An attribute's argument tokens did not parse as a predicate.
    Syntax {
        /// The parser's rendered message.
        message: String,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Universe { name } => {
                write!(
                    f,
                    "configuration name \"{name}\" is outside the built-in universe"
                )
            }
            Self::Predicate { detail } => {
                write!(f, "unsupported configuration predicate: {detail}")
            }
            Self::Syntax { message } => {
                write!(f, "malformed configuration attribute: {message}")
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// The validated evaluation set: built-in target configuration plus
/// the owning package's resolved features (ARCHITECTURE Section 7.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configuration {
    /// The built-in name-only atoms that are set.
    set_names: Vec<String>,
    /// The built-in key-value pairs that are set; a key may repeat.
    set_pairs: Vec<(String, String)>,
    /// The complete Cargo-resolved enabled feature set.
    features: Vec<String>,
}

impl Configuration {
    /// Validates and builds an evaluation set.
    ///
    /// # Errors
    ///
    /// Returns an error when a name or key is outside the built-in
    /// universe: the evaluation set itself is fail-closed, so a
    /// custom configuration can never enter it and later masquerade
    /// as decidable.
    #[inline]
    pub fn new(
        set_names: &[&str],
        set_pairs: &[(&str, &str)],
        features: &[&str],
    ) -> Result<Self, Error> {
        for name in set_names {
            if !BUILTIN_NAMES.contains(name) {
                return Err(Error::Universe {
                    name: (*name).to_owned(),
                });
            }
        }
        for (key, _) in set_pairs {
            if !BUILTIN_KEYS.contains(key) {
                return Err(Error::Universe {
                    name: (*key).to_owned(),
                });
            }
        }
        Ok(Self {
            set_names: set_names.iter().map(|name| (*name).to_owned()).collect(),
            set_pairs: set_pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            features: features.iter().map(|name| (*name).to_owned()).collect(),
        })
    }

    /// The activity of one name-only atom.
    #[inline]
    #[must_use]
    pub fn name_activity(&self, name: &str) -> Activity {
        if BUILTIN_NAMES.contains(&name) {
            if self.set_names.iter().any(|set| set == name) {
                Activity::Active
            } else {
                Activity::Inactive
            }
        } else {
            Activity::Unknown
        }
    }

    /// The activity of one key-value atom. Feature atoms are always
    /// decidable because the resolved feature set is complete;
    /// undeclared features can never be enabled.
    #[inline]
    #[must_use]
    pub fn pair_activity(&self, key: &str, value: &str) -> Activity {
        if key == FEATURE_KEY {
            if self.features.iter().any(|feature| feature == value) {
                Activity::Active
            } else {
                Activity::Inactive
            }
        } else if BUILTIN_KEYS.contains(&key) {
            if self
                .set_pairs
                .iter()
                .any(|(set_key, set_value)| set_key == key && set_value == value)
            {
                Activity::Active
            } else {
                Activity::Inactive
            }
        } else {
            Activity::Unknown
        }
    }
}

/// The combined activity of every `cfg` and `cfg_attr` gate on one
/// item's attribute list. Attributes that are neither impose no
/// constraint.
///
/// # Errors
///
/// Returns an error when a gate's tokens do not parse or its
/// predicate shape is outside the supported matrix.
#[inline]
pub fn attributes_activity(
    attributes: &[Attribute],
    configuration: &Configuration,
) -> Result<Activity, Error> {
    let mut combined = Activity::Active;
    for attribute in attributes {
        combined = combined.and(attribute_activity(attribute, configuration)?);
    }
    Ok(combined)
}

/// The activity constraint one attribute imposes.
///
/// A `cfg` gate is its predicate's activity. A `cfg_attr` gate with a
/// proven-false predicate imposes nothing; with a proven-true
/// predicate it imposes whatever `cfg` gates it would attach; with an
/// unknown predicate the attribute set itself is unknowable and the
/// result is unknown.
///
/// In applied-attribute position only a `cfg` list is evaluated. Any
/// other applied `cfg` or `cfg_attr` shape (rustc expands a nested
/// `cfg_attr` recursively) is a gate this evaluator does not
/// evaluate, so it refuses fail-closed; the remaining applied
/// attributes cannot gate compilation and impose nothing.
///
/// # Errors
///
/// Returns an error when the gate's tokens do not parse or its
/// predicate shape is outside the supported matrix.
#[inline]
pub fn attribute_activity(
    attribute: &Attribute,
    configuration: &Configuration,
) -> Result<Activity, Error> {
    if attribute.path().is_ident("cfg") {
        let predicate: Meta = attribute.parse_args().map_err(|source| Error::Syntax {
            message: source.to_string(),
        })?;
        evaluate(&predicate, configuration)
    } else if attribute.path().is_ident("cfg_attr") {
        let arguments = attribute
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .map_err(|source| Error::Syntax {
                message: source.to_string(),
            })?;
        let mut parts = arguments.iter();
        let predicate = parts.next().ok_or_else(|| Error::Predicate {
            detail: "cfg_attr requires a predicate and at least one attribute".to_owned(),
        })?;
        let applied: Vec<&Meta> = parts.collect();
        if applied.is_empty() {
            return Err(Error::Predicate {
                detail: "cfg_attr requires a predicate and at least one attribute".to_owned(),
            });
        }
        match evaluate(predicate, configuration)? {
            Activity::Inactive => Ok(Activity::Active),
            Activity::Unknown => Ok(Activity::Unknown),
            Activity::Active => {
                let mut combined = Activity::Active;
                for meta in applied {
                    match meta {
                        Meta::List(list) if list.path.is_ident("cfg") => {
                            let inner: Meta =
                                list.parse_args().map_err(|source| Error::Syntax {
                                    message: source.to_string(),
                                })?;
                            combined = combined.and(evaluate(&inner, configuration)?);
                        }
                        Meta::Path(_) | Meta::List(_) | Meta::NameValue(_) => {
                            if meta.path().is_ident("cfg") || meta.path().is_ident("cfg_attr") {
                                return Err(Error::Predicate {
                                    detail: "cfg_attr applies a configuration gate this \
                                             evaluator does not evaluate"
                                        .to_owned(),
                                });
                            }
                        }
                    }
                }
                Ok(combined)
            }
        }
    } else {
        Ok(Activity::Active)
    }
}

/// Evaluates one predicate tree with Kleene three-valued logic.
///
/// # Errors
///
/// Returns an error for predicate shapes outside the supported
/// matrix: multi-segment paths, non-string values, and list heads
/// other than `all`, `any`, and `not`.
#[inline]
pub fn evaluate(predicate: &Meta, configuration: &Configuration) -> Result<Activity, Error> {
    match predicate {
        Meta::Path(path) => {
            let name = path.get_ident().ok_or_else(|| Error::Predicate {
                detail: "a configuration name must be a single identifier".to_owned(),
            })?;
            Ok(configuration.name_activity(&name.to_string()))
        }
        Meta::NameValue(pair) => {
            let key = pair.path.get_ident().ok_or_else(|| Error::Predicate {
                detail: "a configuration key must be a single identifier".to_owned(),
            })?;
            let Expr::Lit(literal) = &pair.value else {
                return Err(Error::Predicate {
                    detail: "a configuration value must be a string literal".to_owned(),
                });
            };
            let Lit::Str(value) = &literal.lit else {
                return Err(Error::Predicate {
                    detail: "a configuration value must be a string literal".to_owned(),
                });
            };
            Ok(configuration.pair_activity(&key.to_string(), &value.value()))
        }
        Meta::List(list) => {
            if !list.path.is_ident("all")
                && !list.path.is_ident("any")
                && !list.path.is_ident("not")
            {
                return Err(Error::Predicate {
                    detail: format!(
                        "unsupported predicate head \"{}\"",
                        list.path
                            .get_ident()
                            .map_or_else(|| "<path>".to_owned(), ToString::to_string)
                    ),
                });
            }
            let operands = list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .map_err(|source| Error::Syntax {
                    message: source.to_string(),
                })?;
            if list.path.is_ident("all") {
                let mut combined = Activity::Active;
                for operand in &operands {
                    combined = combined.and(evaluate(operand, configuration)?);
                }
                Ok(combined)
            } else if list.path.is_ident("any") {
                let mut combined = Activity::Inactive;
                for operand in &operands {
                    combined = combined.or(evaluate(operand, configuration)?);
                }
                Ok(combined)
            } else {
                let mut parts = operands.iter();
                let (Some(operand), None) = (parts.next(), parts.next()) else {
                    return Err(Error::Predicate {
                        detail: "not requires exactly one operand".to_owned(),
                    });
                };
                Ok(evaluate(operand, configuration)?.negate())
            }
        }
    }
}

#[cfg(test)]
/// Configuration activity tests: the evaluation matrix of
/// ARCHITECTURE Section 7.2, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the evaluator documents them"
)]
mod tests {
    use super::{Activity, Configuration, Error, attributes_activity};
    use syn::{Attribute, ItemFn};

    /// A validated unix-like evaluation set with one enabled feature.
    fn unix_configuration() -> Configuration {
        Configuration::new(
            &["unix", "debug_assertions"],
            &[
                ("target_os", "linux"),
                ("target_family", "unix"),
                ("target_pointer_width", "64"),
            ],
            &["default", "extra"],
        )
        .expect("the built-in fixture set must validate")
    }

    /// The attributes of a function rendered with the given gate text.
    fn gated(attribute_text: &str) -> Vec<Attribute> {
        let source = format!("{attribute_text}\nfn probe() {{}}");
        syn::parse_str::<ItemFn>(&source)
            .expect("the gated fixture function must parse")
            .attrs
    }

    /// The activity of one rendered gate under the unix fixture set.
    fn activity_of(attribute_text: &str) -> Result<Activity, Error> {
        attributes_activity(&gated(attribute_text), &unix_configuration())
    }

    mod new {
        use super::super::Configuration;
        use super::unix_configuration;

        #[test]
        fn accepts_builtin_names_keys_and_features() {
            let _configuration = unix_configuration();
        }

        #[test]
        fn refuses_a_name_outside_the_builtin_universe() {
            let error = Configuration::new(&["tokio_unstable"], &[], &[])
                .expect_err("a custom name must refuse");
            assert_eq!(
                error.to_string(),
                "configuration name \"tokio_unstable\" is outside the built-in universe"
            );
        }

        #[test]
        fn refuses_a_key_outside_the_builtin_universe() {
            let error = Configuration::new(&[], &[("vendor_flavor", "blue")], &[])
                .expect_err("a custom key must refuse");
            assert_eq!(
                error.to_string(),
                "configuration name \"vendor_flavor\" is outside the built-in universe"
            );
        }
    }

    mod attributes_activity {
        use super::super::{Activity, Error};
        use super::{activity_of, gated, unix_configuration};

        #[test]
        fn a_set_builtin_name_is_active() {
            assert_eq!(activity_of("#[cfg(unix)]"), Ok(Activity::Active));
        }

        #[test]
        fn an_unset_builtin_name_is_inactive() {
            assert_eq!(activity_of("#[cfg(windows)]"), Ok(Activity::Inactive));
        }

        #[test]
        fn a_custom_name_is_unknown() {
            assert_eq!(
                activity_of("#[cfg(has_vendored_ssl)]"),
                Ok(Activity::Unknown)
            );
        }

        #[test]
        fn an_enabled_feature_is_active() {
            assert_eq!(
                activity_of("#[cfg(feature = \"extra\")]"),
                Ok(Activity::Active)
            );
        }

        #[test]
        fn a_disabled_feature_is_inactive_not_unknown() {
            assert_eq!(
                activity_of("#[cfg(feature = \"vendored\")]"),
                Ok(Activity::Inactive)
            );
        }

        #[test]
        fn a_matching_builtin_pair_is_active() {
            assert_eq!(
                activity_of("#[cfg(target_os = \"linux\")]"),
                Ok(Activity::Active)
            );
        }

        #[test]
        fn a_mismatched_builtin_pair_is_inactive() {
            assert_eq!(
                activity_of("#[cfg(target_os = \"windows\")]"),
                Ok(Activity::Inactive)
            );
        }

        #[test]
        fn a_custom_key_is_unknown() {
            assert_eq!(
                activity_of("#[cfg(vendor_flavor = \"blue\")]"),
                Ok(Activity::Unknown)
            );
        }

        #[test]
        fn a_nested_all_not_tree_evaluates() {
            assert_eq!(
                activity_of("#[cfg(all(unix, not(target_os = \"windows\")))]"),
                Ok(Activity::Active)
            );
        }

        #[test]
        fn all_with_a_proven_false_operand_is_inactive_beside_an_unknown() {
            assert_eq!(
                activity_of("#[cfg(all(windows, has_vendored_ssl))]"),
                Ok(Activity::Inactive)
            );
        }

        #[test]
        fn all_with_an_unknown_operand_and_no_decider_is_unknown() {
            assert_eq!(
                activity_of("#[cfg(all(unix, has_vendored_ssl))]"),
                Ok(Activity::Unknown)
            );
        }

        #[test]
        fn any_with_a_proven_true_operand_is_active_beside_an_unknown() {
            assert_eq!(
                activity_of("#[cfg(any(unix, has_vendored_ssl))]"),
                Ok(Activity::Active)
            );
        }

        #[test]
        fn any_with_an_unknown_operand_and_no_decider_is_unknown() {
            assert_eq!(
                activity_of("#[cfg(any(windows, has_vendored_ssl))]"),
                Ok(Activity::Unknown)
            );
        }

        #[test]
        fn not_of_unknown_stays_unknown() {
            assert_eq!(
                activity_of("#[cfg(not(has_vendored_ssl))]"),
                Ok(Activity::Unknown)
            );
        }

        #[test]
        fn stacked_gates_combine_conjunctively() {
            assert_eq!(
                activity_of("#[cfg(unix)]\n#[cfg(windows)]"),
                Ok(Activity::Inactive)
            );
        }

        #[test]
        fn cfg_attr_with_an_active_predicate_imposes_its_nested_cfg() {
            assert_eq!(
                activity_of("#[cfg_attr(unix, cfg(windows))]"),
                Ok(Activity::Inactive)
            );
        }

        #[test]
        fn cfg_attr_with_an_inactive_predicate_imposes_nothing() {
            assert_eq!(
                activity_of("#[cfg_attr(windows, cfg(has_vendored_ssl))]"),
                Ok(Activity::Active)
            );
        }

        #[test]
        fn cfg_attr_with_an_active_predicate_and_plain_attribute_imposes_nothing() {
            assert_eq!(
                activity_of("#[cfg_attr(unix, must_use)]"),
                Ok(Activity::Active)
            );
        }

        #[test]
        fn cfg_attr_with_an_unknown_predicate_is_unknown() {
            assert_eq!(
                activity_of("#[cfg_attr(has_vendored_ssl, must_use)]"),
                Ok(Activity::Unknown)
            );
        }

        #[test]
        fn non_gate_attributes_impose_no_constraint() {
            assert_eq!(activity_of("#[inline]\n#[must_use]"), Ok(Activity::Active));
        }

        #[test]
        fn refuses_an_unsupported_predicate_head() {
            let error = activity_of("#[cfg(version(\"1.70\"))]").expect_err("version must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_a_non_string_value() {
            let error = activity_of("#[cfg(sixty_four = 64)]").expect_err("must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_a_multi_segment_path_atom() {
            let error = activity_of("#[cfg(vendor::flag)]").expect_err("must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_not_with_two_operands() {
            let error = activity_of("#[cfg(not(unix, windows))]").expect_err("must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_a_nested_cfg_attr_in_applied_position() {
            let error = activity_of("#[cfg_attr(unix, cfg_attr(unix, cfg(windows)))]")
                .expect_err("a nested cfg_attr must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_a_non_list_cfg_in_applied_position() {
            let error =
                activity_of("#[cfg_attr(unix, cfg)]").expect_err("an applied bare cfg must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_cfg_attr_without_an_applied_attribute() {
            let error = super::super::attributes_activity(
                &gated("#[cfg_attr(unix)]"),
                &unix_configuration(),
            )
            .expect_err("a bare cfg_attr must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_cfg_attr_without_a_predicate() {
            let error = activity_of("#[cfg_attr()]").expect_err("an empty cfg_attr must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_cfg_arguments_that_do_not_parse() {
            let error =
                activity_of("#[cfg(42)]").expect_err("unparseable cfg arguments must refuse");
            assert!(
                matches!(error, Error::Syntax { .. }),
                "expected a syntax refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_cfg_attr_arguments_that_do_not_parse() {
            let error = activity_of("#[cfg_attr(42)]")
                .expect_err("unparseable cfg_attr arguments must refuse");
            assert!(
                matches!(error, Error::Syntax { .. }),
                "expected a syntax refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_an_applied_cfg_whose_arguments_do_not_parse() {
            let error = activity_of("#[cfg_attr(unix, cfg(42))]")
                .expect_err("unparseable applied cfg arguments must refuse");
            assert!(
                matches!(error, Error::Syntax { .. }),
                "expected a syntax refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_predicate_operands_that_do_not_parse() {
            let error =
                activity_of("#[cfg(all(42))]").expect_err("unparseable operands must refuse");
            assert!(
                matches!(error, Error::Syntax { .. }),
                "expected a syntax refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_an_unsupported_cfg_attr_predicate() {
            let error = activity_of("#[cfg_attr(version(\"1.70\"), must_use)]")
                .expect_err("an unsupported cfg_attr predicate must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_an_applied_cfg_with_an_unsupported_predicate() {
            let error = activity_of("#[cfg_attr(unix, cfg(version(\"1.70\")))]")
                .expect_err("an unsupported applied predicate must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_a_multi_segment_key_in_a_pair() {
            let error = activity_of("#[cfg(vendor::flag = \"blue\")]")
                .expect_err("a multi-segment key must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_a_multi_segment_predicate_head() {
            let error = activity_of("#[cfg(vendor::probe(\"1\"))]")
                .expect_err("a multi-segment head must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_an_unsupported_operand_inside_all() {
            let error = activity_of("#[cfg(all(version(\"1.70\")))]")
                .expect_err("an unsupported all operand must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_an_unsupported_operand_inside_any() {
            let error = activity_of("#[cfg(any(version(\"1.70\")))]")
                .expect_err("an unsupported any operand must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_an_unsupported_operand_inside_not() {
            let error = activity_of("#[cfg(not(version(\"1.70\")))]")
                .expect_err("an unsupported not operand must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }

        #[test]
        fn refuses_an_unquoted_configuration_value() {
            let error = activity_of("#[cfg(target_os = linux)]")
                .expect_err("a non-literal value must refuse");
            assert!(
                matches!(error, Error::Predicate { .. }),
                "expected a predicate refusal, got {error:?}"
            );
        }
    }

    mod display {
        use super::super::Error;

        #[test]
        fn renders_a_predicate_refusal() {
            let error = Error::Predicate {
                detail: "not requires exactly one operand".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "unsupported configuration predicate: not requires exactly one operand"
            );
        }

        #[test]
        fn renders_a_syntax_refusal() {
            let error = Error::Syntax {
                message: "unexpected token".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "malformed configuration attribute: unexpected token"
            );
        }
    }

    mod negate {
        use super::super::Activity;

        #[test]
        fn flips_definite_outcomes_and_preserves_unknown() {
            assert_eq!(Activity::Active.negate(), Activity::Inactive);
            assert_eq!(Activity::Inactive.negate(), Activity::Active);
            assert_eq!(Activity::Unknown.negate(), Activity::Unknown);
        }
    }

    mod and {
        use super::super::Activity;

        #[test]
        fn inactive_dominates_and_unknown_survives_otherwise() {
            assert_eq!(
                Activity::Inactive.and(Activity::Unknown),
                Activity::Inactive
            );
            assert_eq!(Activity::Active.and(Activity::Unknown), Activity::Unknown);
            assert_eq!(Activity::Active.and(Activity::Active), Activity::Active);
        }
    }

    mod or {
        use super::super::Activity;

        #[test]
        fn active_dominates_and_unknown_survives_otherwise() {
            assert_eq!(Activity::Active.or(Activity::Unknown), Activity::Active);
            assert_eq!(Activity::Inactive.or(Activity::Unknown), Activity::Unknown);
            assert_eq!(
                Activity::Inactive.or(Activity::Inactive),
                Activity::Inactive
            );
        }
    }
}
