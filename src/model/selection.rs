//! Exact function-query identity (ARCHITECTURE Section 4.1).
//!
//! A query is a checked projection, never canonical function identity. Short
//! queries retain one exact owner-qualified rendering. Qualified queries add
//! one exact Cargo target. Resolution later replaces either projection with a
//! [`crate::model::function::FunctionKey`] before planning can consume it.

#![expect(
    clippy::implicit_return,
    reason = "the model uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from error to validated query"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "slice patterns bind by reference; explicit dereference keeps the accepted query text visible"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible query parsing is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::single_call_fn,
    reason = "named grammar steps keep target and function projection refusals distinct"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "TargetSelection is the documented domain name in the selection module"
)]

use crate::model::function::{
    CargoTarget, Error as FunctionError, Identifier, ModulePath, PackageName, TargetKind,
    TargetName, TypePath,
};
use crate::model::selector::{Error as SelectorError, Selector};
use alloc::collections::BTreeSet;
use core::error;
use core::fmt;

/// One failure while parsing exact function selection.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the function-query refusal set is a closed boundary contract"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Neither a Git selector nor a function query was supplied.
    MissingSelection,
    /// A query component was empty.
    Empty {
        /// The component that requires content.
        domain: &'static str,
    },
    /// A query component used an unsupported grammar.
    Malformed {
        /// The component carrying the grammar.
        domain: &'static str,
        /// The exact reason it refused.
        detail: String,
    },
    /// A package, target, module, owner, or item identity was unusable.
    Identity {
        /// The identity component being parsed.
        component: &'static str,
        /// The exact function-model refusal.
        source: FunctionError,
    },
    /// The optional Git selector was unusable.
    Selector {
        /// The exact selector refusal.
        source: SelectorError,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSelection => {
                write!(
                    f,
                    "a Git selector or at least one function query is required"
                )
            }
            Self::Empty { domain } => write!(f, "{domain} must not be empty"),
            Self::Malformed { domain, detail } => {
                write!(f, "{domain} is malformed: {detail}")
            }
            Self::Identity { component, source } => {
                write!(f, "function query {component} is unusable: {source}")
            }
            Self::Selector { source } => write!(f, "Git selector is unusable: {source}"),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {
    #[inline]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Identity { source, .. } => Some(source),
            Self::Selector { source } => Some(source),
            Self::MissingSelection | Self::Empty { .. } | Self::Malformed { .. } => None,
        }
    }
}

/// One non-empty, canonically ordered set of exact function queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionQueries {
    /// Exact queries in canonical caller-spelling order.
    queries: Vec<FunctionQuery>,
}

impl FunctionQueries {
    /// Parses and canonicalizes one non-empty set of function queries.
    ///
    /// # Errors
    ///
    /// Returns an error when no query was supplied or any query is unusable.
    #[inline]
    pub fn parse(texts: &[String]) -> Result<Self, Error> {
        if texts.is_empty() {
            return Err(Error::Empty {
                domain: "function queries",
            });
        }
        let queries = texts
            .iter()
            .map(|text| FunctionQuery::parse(text))
            .collect::<Result<BTreeSet<_>, Error>>()?
            .into_iter()
            .collect();
        Ok(Self { queries })
    }

    /// Every distinct query in canonical caller-spelling order.
    #[inline]
    #[must_use]
    pub fn queries(&self) -> &[FunctionQuery] {
        &self.queries
    }
}

/// The three valid ways an invocation can select target functions.
#[expect(
    clippy::exhaustive_enums,
    reason = "change, functions, and their intersection are the closed selection algebra"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSelection {
    /// Select every supported current function touched by one Git change.
    Change {
        /// The validated Git selector.
        selector: Selector,
    },
    /// Select exact supported functions from the current checkout.
    Functions {
        /// The non-empty exact query set.
        functions: FunctionQueries,
    },
    /// Intersect one Git change with exact supported current functions.
    ChangedFunctions {
        /// The validated Git selector.
        selector: Selector,
        /// The non-empty exact query set.
        functions: FunctionQueries,
    },
}

impl TargetSelection {
    /// Parses the one valid selection shape represented by raw CLI input.
    ///
    /// # Errors
    ///
    /// Returns an error when both inputs are absent or either supplied input
    /// is unusable.
    #[inline]
    pub fn parse(selector: Option<&str>, function_texts: &[String]) -> Result<Self, Error> {
        let query_set = if function_texts.is_empty() {
            None
        } else {
            Some(FunctionQueries::parse(function_texts)?)
        };
        match (selector, query_set) {
            (None, None) => Err(Error::MissingSelection),
            (Some(text), None) => Ok(Self::Change {
                selector: Selector::parse(text).map_err(|source| Error::Selector { source })?,
            }),
            (None, Some(queries)) => Ok(Self::Functions { functions: queries }),
            (Some(text), Some(queries)) => Ok(Self::ChangedFunctions {
                selector: Selector::parse(text).map_err(|source| Error::Selector { source })?,
                functions: queries,
            }),
        }
    }

    /// The optional validated Git selector.
    #[inline]
    #[must_use]
    pub const fn selector(&self) -> Option<&Selector> {
        match self {
            Self::Change { selector } | Self::ChangedFunctions { selector, .. } => Some(selector),
            Self::Functions { .. } => None,
        }
    }

    /// The optional non-empty function query set.
    #[inline]
    #[must_use]
    pub const fn functions(&self) -> Option<&FunctionQueries> {
        match self {
            Self::Functions { functions } | Self::ChangedFunctions { functions, .. } => {
                Some(functions)
            }
            Self::Change { .. } => None,
        }
    }

    /// The stable selection-kind name used in evidence.
    #[inline]
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Change { .. } => "change",
            Self::Functions { .. } => "functions",
            Self::ChangedFunctions { .. } => "changed-functions",
        }
    }
}

/// One exact user-authored current-function projection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FunctionQuery {
    /// The exact caller spelling retained for evidence.
    original: String,
    /// The optional exact Cargo target qualifier.
    target: Option<CargoTarget>,
    /// The exact owner-qualified function projection.
    projection: String,
}

impl FunctionQuery {
    /// Parses one short or Cargo-target-qualified function query.
    ///
    /// # Errors
    ///
    /// Returns an error when the query is empty or outside the exact grammar
    /// ratified by IDEA Section 3.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Err(Error::Empty {
                domain: "function query",
            });
        }
        if let Some(control) = text.chars().find(|character| character.is_control()) {
            return Err(Error::Malformed {
                domain: "function query",
                detail: format!("control character {control:?} is not allowed"),
            });
        }
        let parts: Vec<&str> = text.split('/').collect();
        let (target, projection) = match parts.as_slice() {
            [projection] => (None, *projection),
            [package, qualifier, projection] => {
                (Some(parse_target(package, qualifier)?), *projection)
            }
            _ => {
                return Err(Error::Malformed {
                    domain: "function query",
                    detail: "expected FUNCTION or PACKAGE/KIND:TARGET/FUNCTION".to_owned(),
                });
            }
        };
        parse_projection(projection)?;
        Ok(Self {
            original: text.to_owned(),
            target,
            projection: projection.to_owned(),
        })
    }

    /// The exact caller spelling.
    #[inline]
    #[must_use]
    pub fn original(&self) -> &str {
        &self.original
    }

    /// The optional exact Cargo target qualifier.
    #[inline]
    #[must_use]
    pub const fn target(&self) -> Option<&CargoTarget> {
        self.target.as_ref()
    }

    /// The exact owner-qualified function projection.
    #[inline]
    #[must_use]
    pub fn projection(&self) -> &str {
        &self.projection
    }
}

/// Parses the exact Cargo target qualifier of one full query.
fn parse_target(package: &str, qualifier: &str) -> Result<CargoTarget, Error> {
    let (kind_text, target) = qualifier.split_once(':').ok_or_else(|| Error::Malformed {
        domain: "function query target",
        detail: "expected KIND:TARGET".to_owned(),
    })?;
    let kind = match kind_text {
        "lib" => TargetKind::Library,
        "bin" => TargetKind::Binary,
        _ => {
            return Err(Error::Malformed {
                domain: "function query target kind",
                detail: format!("{kind_text:?} is not lib or bin"),
            });
        }
    };
    Ok(CargoTarget {
        package: PackageName::parse(package).map_err(|source| Error::Identity {
            component: "package",
            source,
        })?,
        name: TargetName::parse(target).map_err(|source| Error::Identity {
            component: "target",
            source,
        })?,
        kind,
    })
}

/// Proves that one projection can be emitted by `FunctionKey::qualified`.
fn parse_projection(projection: &str) -> Result<(), Error> {
    if projection.is_empty() {
        return Err(Error::Empty {
            domain: "function query projection",
        });
    }
    match projection.split_once('<') {
        None => projection
            .split("::")
            .try_for_each(|component| identity(Identifier::parse(component), "identifier")),
        Some((module, owner)) => parse_trait_projection(module, owner),
    }
}

/// Proves one module-qualified `<Trait for Type>::method` projection.
fn parse_trait_projection(module_prefix: &str, owner: &str) -> Result<(), Error> {
    if !module_prefix.is_empty() {
        let stripped = module_prefix
            .strip_suffix("::")
            .ok_or_else(|| Error::Malformed {
                domain: "function query projection",
                detail: "a trait owner follows a module separator".to_owned(),
            })?;
        identity(ModulePath::parse(stripped), "module path")?;
    }
    let (trait_path, implementation) =
        owner.split_once(" for ").ok_or_else(|| Error::Malformed {
            domain: "function query projection",
            detail: "a trait owner contains ` for `".to_owned(),
        })?;
    let (type_path, function) =
        implementation
            .split_once(">::")
            .ok_or_else(|| Error::Malformed {
                domain: "function query projection",
                detail: "a trait owner ends with `>::FUNCTION`".to_owned(),
            })?;
    identity(TypePath::parse(trait_path), "trait path")?;
    identity(TypePath::parse(type_path), "type path")?;
    identity(Identifier::parse(function), "function name")
}

/// Adapts one exact function-model identity refusal.
fn identity<Value>(
    result: Result<Value, FunctionError>,
    component: &'static str,
) -> Result<(), Error> {
    result
        .map(|_value| ())
        .map_err(|source| Error::Identity { component, source })
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use super::{Error, FunctionQueries, FunctionQuery, TargetSelection};
    use crate::model::function::TargetKind;
    use core::error::Error as _;

    mod parse {
        use super::{Error, FunctionQuery, TargetKind};
        use core::error::Error as _;

        #[test]
        fn accepts_an_exact_short_projection() {
            let query = FunctionQuery::parse("evidence::render")
                .expect("a supported short projection must parse");

            assert_eq!(query.original(), "evidence::render");
            assert_eq!(query.projection(), "evidence::render");
            assert!(query.target().is_none());
        }

        #[test]
        fn accepts_an_exact_cargo_target_qualifier() {
            let text = "rust-test-isolator/bin:rust-test-isolator/evidence::render";

            let query = FunctionQuery::parse(text)
                .expect("a supported fully qualified projection must parse");
            let target = query.target().expect("the target qualifier must exist");

            assert_eq!(query.original(), text);
            assert_eq!(query.projection(), "evidence::render");
            assert_eq!(target.package.text(), "rust-test-isolator");
            assert_eq!(target.kind, TargetKind::Binary);
            assert_eq!(target.name.text(), "rust-test-isolator");
        }

        #[test]
        fn accepts_a_trait_owner_projection() {
            let projection = "model::<Display for FunctionKey>::fmt";

            let query = FunctionQuery::parse(projection)
                .expect("an exact trait owner projection must parse");

            assert_eq!(query.projection(), projection);

            let root = FunctionQuery::parse("<Display for FunctionKey>::fmt")
                .expect("a root trait owner projection must parse");
            assert_eq!(root.projection(), "<Display for FunctionKey>::fmt");
        }

        #[test]
        fn refuses_empty_and_non_exact_queries() {
            for text in [
                "",
                "evidence::*",
                "evidence/render",
                "package/lib:target",
                "package/lib/evidence::render",
                "package/example:target/evidence::render",
                "package/lib:/evidence::render",
                "package/:target/evidence::render",
                "package/lib:target/",
                "evidence::render\n",
                "model<Display for FunctionKey>::fmt",
                "model::<Display FunctionKey>::fmt",
                "model::<Display for FunctionKey::fmt",
            ] {
                assert!(
                    FunctionQuery::parse(text).is_err(),
                    "query {text:?} must refuse"
                );
            }
        }

        #[test]
        fn retains_identity_refusals_as_sources() {
            for text in [
                "1package/lib:target/evidence::render",
                "package/lib:1target/evidence::render",
                "1model::<Display for FunctionKey>::fmt",
                "model::<1Display for FunctionKey>::fmt",
                "model::<Display for 1FunctionKey>::fmt",
                "model::<Display for FunctionKey>::1fmt",
            ] {
                let error = FunctionQuery::parse(text)
                    .expect_err("an invalid identity component must refuse");

                assert!(matches!(error, Error::Identity { .. }));
                assert!(error.source().is_some());
            }
        }
    }

    mod function_queries_parse {
        use super::{Error, FunctionQueries};

        #[test]
        fn requires_at_least_one_query() {
            assert_eq!(
                FunctionQueries::parse(&[]),
                Err(Error::Empty {
                    domain: "function queries"
                })
            );
        }

        #[test]
        fn sorts_and_deduplicates_exact_spellings() {
            let texts = vec![
                "zeta::run".to_owned(),
                "alpha::run".to_owned(),
                "zeta::run".to_owned(),
            ];

            let queries =
                FunctionQueries::parse(&texts).expect("a non-empty exact query set must parse");
            let observed: Vec<&str> = queries
                .queries()
                .iter()
                .map(super::FunctionQuery::original)
                .collect();

            assert_eq!(observed, ["alpha::run", "zeta::run"]);
        }

        #[test]
        fn refuses_one_invalid_member() {
            let texts = vec!["alpha::run".to_owned(), "alpha::*".to_owned()];

            let _error = FunctionQueries::parse(&texts)
                .expect_err("one invalid query must refuse the complete set");
        }
    }

    mod target_selection_parse {
        use super::{Error, TargetSelection};
        use core::error::Error as _;

        #[test]
        fn constructs_each_closed_selection_shape() {
            let function = vec!["evidence::render".to_owned()];
            let change =
                TargetSelection::parse(Some("HEAD"), &[]).expect("a change selection must parse");
            let functions =
                TargetSelection::parse(None, &function).expect("a function selection must parse");
            let intersection = TargetSelection::parse(Some("HEAD"), &function)
                .expect("an intersected selection must parse");

            assert_eq!(change.name(), "change");
            assert!(change.selector().is_some());
            assert!(change.functions().is_none());
            assert_eq!(functions.name(), "functions");
            assert!(functions.selector().is_none());
            assert_eq!(
                functions.functions().map(|queries| queries.queries().len()),
                Some(1)
            );
            assert_eq!(intersection.name(), "changed-functions");
            assert!(intersection.selector().is_some());
            assert!(intersection.functions().is_some());
        }

        #[test]
        fn refuses_an_absent_selection() {
            let error = TargetSelection::parse(None, &[])
                .expect_err("an absent target selection must refuse");

            assert_eq!(error, Error::MissingSelection);
            assert!(error.source().is_none());
            assert!(error.to_string().contains("at least one function"));
        }

        #[test]
        fn retains_a_selector_refusal() {
            let function = vec!["evidence::render".to_owned()];
            for functions in [&[][..], function.as_slice()] {
                let error = TargetSelection::parse(Some("main...HEAD"), functions)
                    .expect_err("an unsupported selector must refuse");

                assert!(matches!(error, Error::Selector { .. }));
                assert!(error.source().is_some());
                assert!(error.to_string().contains("Git selector is unusable"));
            }
        }

        #[test]
        fn refuses_an_invalid_function_before_composition() {
            let functions = vec!["evidence::*".to_owned()];

            let error = TargetSelection::parse(Some("HEAD"), &functions)
                .expect_err("an invalid function query must refuse");

            assert!(matches!(error, Error::Identity { .. }));
        }
    }

    #[test]
    fn ordinary_refusals_have_no_nested_source() {
        let empty = FunctionQuery::parse("").expect_err("an empty query must refuse");
        let malformed =
            FunctionQuery::parse("evidence/render").expect_err("a malformed query must refuse");
        let identity = FunctionQuery::parse("1package/lib:target/evidence::render")
            .expect_err("an invalid identity must refuse");

        assert!(empty.source().is_none());
        assert!(malformed.source().is_none());
        assert!(identity.source().is_some());
        assert_eq!(empty.to_string(), "function query must not be empty");
        assert!(malformed.to_string().contains("is malformed"));
        assert!(identity.to_string().contains("is unusable"));
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "property fixtures fail by panicking; the harness reports the message"
)]
mod proptests {
    use super::{FunctionQueries, FunctionQuery, TargetSelection};
    use proptest::{option, prelude::*};

    proptest! {
        #[test]
        fn parses_generated_short_projections(
            module in "[a-z][a-z0-9_]{0,15}",
            function in "[a-z][a-z0-9_]{0,15}",
        ) {
            let text = format!("{module}::{function}");

            let query = FunctionQuery::parse(&text)
                .expect("a generated exact projection must parse");

            prop_assert_eq!(query.original(), text.as_str());
            prop_assert_eq!(query.projection(), text.as_str());
            prop_assert!(query.target().is_none());
        }

        #[test]
        fn parses_generated_target_qualified_projections(
            package in "[a-z][a-z0-9_-]{0,15}",
            target in "[a-z][a-z0-9_-]{0,15}",
            module in "[a-z][a-z0-9_]{0,15}",
            function in "[a-z][a-z0-9_]{0,15}",
            library in any::<bool>(),
        ) {
            let kind = if library { "lib" } else { "bin" };
            let text = format!(
                "{package}/{kind}:{target}/{module}::{function}"
            );

            let query = FunctionQuery::parse(&text)
                .expect("a generated qualified projection must parse");

            prop_assert_eq!(query.original(), text.as_str());
            prop_assert_eq!(query.projection(), format!("{module}::{function}"));
            prop_assert_eq!(query.target().map(|value| value.kind.name()), Some(kind));
        }

        #[test]
        fn query_order_and_duplicates_do_not_change_the_selection(
            left_name in "[a-z][a-z0-9_]{0,15}",
            right_name in "[a-z][a-z0-9_]{0,15}",
        ) {
            let left = format!("module::{left_name}");
            let right = format!("module::{right_name}");
            let first_texts = vec![left.clone(), right.clone(), left.clone()];
            let second_texts = vec![right, left];

            let first_queries = FunctionQueries::parse(&first_texts)
                .expect("the first generated query set must parse");
            let second_queries = FunctionQueries::parse(&second_texts)
                .expect("the second generated query set must parse");

            prop_assert_eq!(first_queries, second_queries);
        }

        #[test]
        fn generated_valid_inputs_choose_exactly_one_selection_shape(
            selector in option::of(Just("HEAD")),
            function in option::of("[a-z][a-z0-9_]{0,15}"),
        ) {
            let functions: Vec<String> = function
                .into_iter()
                .map(|name| format!("module::{name}"))
                .collect();

            let selection = TargetSelection::parse(selector, &functions);

            match (selector.is_some(), functions.is_empty()) {
                (false, true) => prop_assert_eq!(selection, Err(super::Error::MissingSelection)),
                (true, true) => prop_assert_eq!(selection.map(|value| value.name()), Ok("change")),
                (false, false) => prop_assert_eq!(selection.map(|value| value.name()), Ok("functions")),
                (true, false) => prop_assert_eq!(selection.map(|value| value.name()), Ok("changed-functions")),
            }
        }
    }
}
