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
    TargetName, TraitPath, TypePath,
};
use crate::model::selector::{Error as SelectorError, Selector};
use alloc::collections::BTreeSet;
use core::error;
use core::fmt;
use core::sync::atomic::{AtomicUsize, Ordering};

/// The greatest accepted number of raw function queries in one invocation.
///
/// Estimated as a generous interactive and generated-selection batch while
/// keeping pre-plan evidence and resolution work explicitly finite.
pub const MAX_FUNCTION_QUERIES: usize = 256;

/// The greatest accepted length of one function query, in bytes. Estimated
/// from the repository path ceiling and the expected package/target prefix.
pub const MAX_FUNCTION_QUERY_BYTES: usize = 4096;

/// The greatest accepted sum of raw function-query bytes in one invocation.
/// This independently bounds repeated short queries below count times the
/// per-query ceiling.
pub const MAX_FUNCTION_QUERY_TOTAL_BYTES: usize = 0x0001_0000;

/// Packed ingress-state shift. Twenty low bits hold the total-byte budget;
/// the remaining native-word bits hold the accepted count.
const INGRESS_COUNT_SHIFT: u32 = 20;

/// Packed ingress-state mask for the total-byte budget.
const INGRESS_TOTAL_MASK: usize = 0x000f_ffff;

/// Projects one in-memory size into the explicit-width refusal boundary.
#[expect(
    clippy::expect_used,
    reason = "every supported Rust pointer width fits losslessly in u64"
)]
fn reported_size(value: usize) -> u64 {
    u64::try_from(value).expect("every supported Rust pointer width must fit in u64")
}

/// Projects one byte ceiling into its narrow public refusal carrier.
#[expect(
    clippy::expect_used,
    reason = "the configured byte ceilings are proven to fit in u32"
)]
fn reported_byte_limit(value: usize) -> u32 {
    u32::try_from(value).expect("the configured byte ceiling must fit in u32")
}

/// Projects one query-count ceiling into its narrow public refusal carrier.
#[expect(
    clippy::expect_used,
    reason = "the configured query-count ceiling is proven to fit in u16"
)]
fn reported_query_limit(value: usize) -> u16 {
    u16::try_from(value).expect("the configured query-count ceiling must fit in u16")
}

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
    /// Exhaustive current selection was combined with a narrowing input.
    IncompatibleAllFunctions,
    /// A query component was empty.
    Empty {
        /// The component that requires content.
        domain: &'static str,
    },
    /// A query or query set exceeded its byte ceiling.
    TooLong {
        /// The domain that carries the bound.
        domain: &'static str,
        /// The bound in bytes.
        limit: u32,
        /// The rejected length in bytes.
        length: u64,
    },
    /// A query set exceeded its item-count ceiling.
    TooMany {
        /// The greatest accepted query count.
        limit: u16,
        /// The rejected query count.
        count: u64,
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
            Self::IncompatibleAllFunctions => write!(
                f,
                "all-functions selection cannot be combined with a Git selector or function query"
            ),
            Self::Empty { domain } => write!(f, "{domain} must not be empty"),
            Self::TooLong {
                domain,
                limit,
                length,
            } => write!(f, "{domain} is {length} bytes; the limit is {limit}"),
            Self::TooMany { limit, count } => {
                write!(f, "function query count {count} exceeds the limit {limit}")
            }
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
            Self::MissingSelection
            | Self::IncompatibleAllFunctions
            | Self::Empty { .. }
            | Self::TooLong { .. }
            | Self::TooMany { .. }
            | Self::Malformed { .. } => None,
        }
    }
}

/// One streaming raw-query budget for a command-line or embedding ingress.
#[derive(Debug, Default)]
pub struct FunctionQueryIngress {
    /// Accepted count and total bytes updated in one atomic transaction.
    state: AtomicUsize,
}

impl FunctionQueryIngress {
    /// Creates one empty ingress budget.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: AtomicUsize::new(0),
        }
    }

    /// Accepts one raw query only while every ingress ceiling remains valid.
    ///
    /// # Errors
    ///
    /// Returns an error when this query exceeds the per-query byte ceiling,
    /// query-count ceiling, or aggregate byte ceiling.
    #[inline]
    pub fn accept(&self, text: String) -> Result<String, Error> {
        if text.len() > MAX_FUNCTION_QUERY_BYTES {
            return Err(Error::TooLong {
                domain: "function query",
                limit: reported_byte_limit(MAX_FUNCTION_QUERY_BYTES),
                length: reported_size(text.len()),
            });
        }
        let update = self
            .state
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                let count = current >> INGRESS_COUNT_SHIFT;
                let total_bytes = current & INGRESS_TOTAL_MASK;
                let next_count = count.wrapping_add(1);
                let next_total_bytes = total_bytes.wrapping_add(text.len());
                (next_count <= MAX_FUNCTION_QUERIES
                    && next_total_bytes <= MAX_FUNCTION_QUERY_TOTAL_BYTES)
                    .then_some((next_count << INGRESS_COUNT_SHIFT).wrapping_add(next_total_bytes))
            });
        if let Err(current) = update {
            let count = current >> INGRESS_COUNT_SHIFT;
            let total_bytes = current & INGRESS_TOTAL_MASK;
            let next_count = count.wrapping_add(1);
            let next_total_bytes = total_bytes.wrapping_add(text.len());
            if next_count <= MAX_FUNCTION_QUERIES {
                return Err(Error::TooLong {
                    domain: "function queries",
                    limit: reported_byte_limit(MAX_FUNCTION_QUERY_TOTAL_BYTES),
                    length: reported_size(next_total_bytes),
                });
            }
            return Err(Error::TooMany {
                limit: reported_query_limit(MAX_FUNCTION_QUERIES),
                count: reported_size(next_count),
            });
        }
        Ok(text)
    }
}

/// Validates only the raw query-list count and byte ceilings.
///
/// This check reads string lengths but does not split, scan, parse, clone, or
/// canonicalize query contents. Public ingress paths can therefore fail
/// closed before copying raw requests into taskless evidence.
///
/// # Errors
///
/// Returns an error when the list exceeds the query-count ceiling, any query
/// exceeds the per-query byte ceiling, or the list exceeds the total-byte
/// ceiling.
#[inline]
pub fn validate_query_bounds(texts: &[String]) -> Result<(), Error> {
    if texts.len() > MAX_FUNCTION_QUERIES {
        return Err(Error::TooMany {
            limit: reported_query_limit(MAX_FUNCTION_QUERIES),
            count: reported_size(texts.len()),
        });
    }
    let total_bytes: usize = texts.iter().try_fold(0, |total: usize, text| {
        if text.len() > MAX_FUNCTION_QUERY_BYTES {
            return Err(Error::TooLong {
                domain: "function query",
                limit: reported_byte_limit(MAX_FUNCTION_QUERY_BYTES),
                length: reported_size(text.len()),
            });
        }
        Ok(total.wrapping_add(text.len()))
    })?;
    if total_bytes > MAX_FUNCTION_QUERY_TOTAL_BYTES {
        return Err(Error::TooLong {
            domain: "function queries",
            limit: reported_byte_limit(MAX_FUNCTION_QUERY_TOTAL_BYTES),
            length: reported_size(total_bytes),
        });
    }
    Ok(())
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
    pub fn parse_queries(texts: &[String]) -> Result<Self, Error> {
        if texts.is_empty() {
            return Err(Error::Empty {
                domain: "function queries",
            });
        }
        validate_query_bounds(texts)?;
        let queries = texts
            .iter()
            .map(|text| FunctionQuery::parse_query(text))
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
    /// Select every supported production function active in the current checkout.
    AllFunctions,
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
    pub fn parse_selection(
        selector: Option<&str>,
        function_texts: &[String],
        all_functions: bool,
    ) -> Result<Self, Error> {
        if all_functions {
            return if selector.is_none() && function_texts.is_empty() {
                Ok(Self::AllFunctions)
            } else {
                Err(Error::IncompatibleAllFunctions)
            };
        }
        let query_set = if function_texts.is_empty() {
            None
        } else {
            Some(FunctionQueries::parse_queries(function_texts)?)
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
            Self::AllFunctions | Self::Functions { .. } => None,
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
            Self::AllFunctions | Self::Change { .. } => None,
        }
    }

    /// The stable selection-kind name used in evidence.
    #[inline]
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::AllFunctions => "all-functions",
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
    pub fn parse_query(text: &str) -> Result<Self, Error> {
        if text.len() > MAX_FUNCTION_QUERY_BYTES {
            return Err(Error::TooLong {
                domain: "function query",
                limit: reported_byte_limit(MAX_FUNCTION_QUERY_BYTES),
                length: reported_size(text.len()),
            });
        }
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
    identity(TraitPath::parse(trait_path), "trait path")?;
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
    use super::{
        Error, FunctionQueries, FunctionQuery, FunctionQueryIngress, INGRESS_COUNT_SHIFT,
        INGRESS_TOTAL_MASK, MAX_FUNCTION_QUERIES, MAX_FUNCTION_QUERY_BYTES,
        MAX_FUNCTION_QUERY_TOTAL_BYTES, TargetSelection, reported_byte_limit, reported_query_limit,
        reported_size, validate_query_bounds,
    };
    use crate::model::function::{Identifier, TargetKind};
    use crate::model::selector::Selector;
    use core::sync::atomic::Ordering;

    fn every_error() -> Vec<Error> {
        let identity = Identifier::parse("1invalid").expect_err("the identity fixture must refuse");
        let selector =
            Selector::parse("main...HEAD").expect_err("the selector fixture must refuse");
        vec![
            Error::MissingSelection,
            Error::IncompatibleAllFunctions,
            Error::Empty {
                domain: "function query",
            },
            Error::TooLong {
                domain: "function query",
                limit: 4,
                length: 5,
            },
            Error::TooMany { limit: 2, count: 3 },
            Error::Malformed {
                domain: "function query",
                detail: "unsupported form".to_owned(),
            },
            Error::Identity {
                component: "identifier",
                source: identity,
            },
            Error::Selector { source: selector },
        ]
    }

    fn ingress_state(ingress: &FunctionQueryIngress) -> (usize, usize) {
        let state = ingress.state.load(Ordering::Relaxed);
        (state >> INGRESS_COUNT_SHIFT, state & INGRESS_TOTAL_MASK)
    }

    mod reported_byte_limit {
        use super::reported_byte_limit;

        #[test]
        fn projects_the_configured_byte_ceilings_exactly() {
            let observed = [reported_byte_limit(4_096), reported_byte_limit(0x0001_0000)];

            assert_eq!(observed, [4_096, 0x0001_0000]);
        }
    }

    mod reported_query_limit {
        use super::reported_query_limit;

        #[test]
        fn projects_the_configured_query_ceiling_exactly() {
            let observed = reported_query_limit(256);

            assert_eq!(observed, 256);
        }
    }

    mod reported_size {
        use super::reported_size;

        #[test]
        fn projects_representative_in_memory_sizes_exactly() {
            let observed = [reported_size(0), reported_size(0x0001_0000)];

            assert_eq!(observed, [0, 0x0001_0000]);
        }
    }

    mod function_query_ingress {
        mod accept {
            use super::super::{
                Error, FunctionQueryIngress, MAX_FUNCTION_QUERIES, MAX_FUNCTION_QUERY_BYTES,
                MAX_FUNCTION_QUERY_TOTAL_BYTES, ingress_state, reported_byte_limit,
                reported_query_limit, reported_size,
            };

            #[test]
            fn accepts_one_query_and_records_its_budget() {
                let ingress = FunctionQueryIngress::new();

                let result = ingress.accept("module::run".to_owned());
                let state = ingress_state(&ingress);

                assert_eq!(result, Ok("module::run".to_owned()));
                assert_eq!(state, (1, "module::run".len()));
            }

            #[test]
            fn accepts_one_query_at_the_per_query_byte_ceiling() {
                let ingress = FunctionQueryIngress::new();
                let text = "a".repeat(MAX_FUNCTION_QUERY_BYTES);

                let result = ingress.accept(text.clone());
                let state = ingress_state(&ingress);

                assert_eq!(result, Ok(text));
                assert_eq!(state, (1, MAX_FUNCTION_QUERY_BYTES));
            }

            #[test]
            fn refuses_a_query_above_the_per_query_ceiling_without_mutation() {
                let ingress = FunctionQueryIngress::new();
                let length = MAX_FUNCTION_QUERY_BYTES.wrapping_add(1);

                let result = ingress.accept("a".repeat(length));
                let state = ingress_state(&ingress);

                assert_eq!(
                    result,
                    Err(Error::TooLong {
                        domain: "function query",
                        limit: reported_byte_limit(MAX_FUNCTION_QUERY_BYTES),
                        length: reported_size(length),
                    })
                );
                assert_eq!(state, (0, 0));
            }

            #[test]
            fn refuses_the_first_query_above_the_count_ceiling() {
                let ingress = FunctionQueryIngress::new();
                let texts = vec!["a".to_owned(); MAX_FUNCTION_QUERIES.wrapping_add(1)];
                let mut expected = vec![Ok("a".to_owned()); MAX_FUNCTION_QUERIES];
                expected.push(Err(Error::TooMany {
                    limit: reported_query_limit(MAX_FUNCTION_QUERIES),
                    count: reported_size(MAX_FUNCTION_QUERIES.wrapping_add(1)),
                }));

                let results = texts
                    .into_iter()
                    .map(|text| ingress.accept(text))
                    .collect::<Vec<_>>();
                let state = ingress_state(&ingress);

                assert_eq!(results, expected);
                assert_eq!(state, (MAX_FUNCTION_QUERIES, MAX_FUNCTION_QUERIES));
            }

            #[test]
            fn refuses_the_first_byte_above_the_total_ceiling() {
                let ingress = FunctionQueryIngress::new();
                let mut texts = vec!["a".repeat(256); 255];
                texts.push("a".repeat(257));
                let mut expected = vec![Ok("a".repeat(256)); 255];
                expected.push(Err(Error::TooLong {
                    domain: "function queries",
                    limit: reported_byte_limit(MAX_FUNCTION_QUERY_TOTAL_BYTES),
                    length: reported_size(MAX_FUNCTION_QUERY_TOTAL_BYTES.wrapping_add(1)),
                }));

                let results = texts
                    .into_iter()
                    .map(|text| ingress.accept(text))
                    .collect::<Vec<_>>();
                let state = ingress_state(&ingress);

                assert_eq!(results, expected);
                assert_eq!(
                    state,
                    (
                        MAX_FUNCTION_QUERIES.wrapping_sub(1),
                        MAX_FUNCTION_QUERY_TOTAL_BYTES.wrapping_sub(256),
                    )
                );
            }
        }

        mod new {
            use super::super::{FunctionQueryIngress, ingress_state};

            #[test]
            fn creates_an_empty_ingress_budget() {
                let ingress = FunctionQueryIngress::new();

                let state = ingress_state(&ingress);

                assert_eq!(state, (0, 0));
            }
        }
    }

    mod error {
        #[expect(
            clippy::module_inception,
            reason = "the contract path mirrors the exact Rust source identity"
        )]
        mod error {
            #[expect(
                clippy::module_inception,
                reason = "the contract path mirrors the exact Rust source identity"
            )]
            mod error {
                mod source {
                    use super::super::super::super::every_error;
                    use core::error::Error as _;

                    #[test]
                    fn exposes_only_the_two_nested_refusals() {
                        let errors = every_error();

                        let sources = errors
                            .iter()
                            .map(|error| error.source().map(ToString::to_string))
                            .collect::<Vec<_>>();

                        assert_eq!(
                sources,
                [
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(
                        "identifier is malformed: an identifier does not start with a digit"
                            .to_owned()
                    ),
                    Some(
                        "selector \"main...HEAD\" is unsupported: three-dot ranges are outside \
                         the initial selector language"
                            .to_owned()
                    ),
                ]
            );
                    }
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::every_error;

                    #[test]
                    fn renders_every_closed_refusal_exactly() {
                        let errors = every_error();

                        let rendered = errors.iter().map(ToString::to_string).collect::<Vec<_>>();

                        assert_eq!(
                            rendered,
                            [
                                "a Git selector or at least one function query is required",
                                "all-functions selection cannot be combined with a Git selector or function query",
                                "function query must not be empty",
                                "function query is 5 bytes; the limit is 4",
                                "function query count 3 exceeds the limit 2",
                                "function query is malformed: unsupported form",
                                "function query identifier is unusable: identifier is malformed: \
                                 an identifier does not start with a digit",
                                "Git selector is unusable: selector \"main...HEAD\" is unsupported: \
                                 three-dot ranges are outside the initial selector language",
                            ]
                        );
                    }
                }
            }
        }
    }

    mod function_query {
        mod target {
            use super::super::{FunctionQuery, TargetKind};

            #[test]
            fn returns_none_for_an_unqualified_query() {
                let query = FunctionQuery::parse_query("evidence::render")
                    .expect("the exact function query must parse");

                assert!(query.target().is_none());
            }

            #[test]
            fn exposes_all_parts_of_a_qualified_target() {
                let query =
                    FunctionQuery::parse_query("rust-test-isolator/bin:rti/evidence::render")
                        .expect("the exact qualified query must parse");
                let target = query.target().expect("the target qualifier must exist");

                assert_eq!(target.package.text(), "rust-test-isolator");
                assert_eq!(target.kind, TargetKind::Binary);
                assert_eq!(target.name.text(), "rti");
            }
        }

        mod projection {
            use super::super::FunctionQuery;

            #[test]
            fn returns_only_the_function_from_a_qualified_query() {
                let query =
                    FunctionQuery::parse_query("rust-test-isolator/bin:rti/evidence::render")
                        .expect("the exact qualified query must parse");

                assert_eq!(query.projection(), "evidence::render");
            }

            #[test]
            fn preserves_an_unqualified_function_projection() {
                let query = FunctionQuery::parse_query("evidence::render")
                    .expect("the exact function query must parse");

                assert_eq!(query.projection(), "evidence::render");
            }
        }

        mod original {
            use super::super::FunctionQuery;

            #[test]
            fn preserves_the_exact_qualified_caller_spelling() {
                let text = "rust-test-isolator/bin:rti/evidence::render";
                let query =
                    FunctionQuery::parse_query(text).expect("the exact qualified query must parse");

                assert_eq!(query.original(), text);
            }
        }

        mod parse_query {
            use super::super::{
                Error, FunctionQuery, MAX_FUNCTION_QUERY_BYTES, TargetKind, reported_byte_limit,
                reported_size,
            };
            use core::error::Error as _;

            #[test]
            fn accepts_an_exact_short_projection() {
                let query = FunctionQuery::parse_query("evidence::render")
                    .expect("a supported short projection must parse");

                assert_eq!(query.original(), "evidence::render");
                assert_eq!(query.projection(), "evidence::render");
                assert!(query.target().is_none());
            }

            #[test]
            fn accepts_an_exact_cargo_target_qualifier() {
                let text = "rust-test-isolator/bin:rust-test-isolator/evidence::render";

                let query = FunctionQuery::parse_query(text)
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

                let query = FunctionQuery::parse_query(projection)
                    .expect("an exact trait owner projection must parse");

                assert_eq!(query.projection(), projection);

                let root = FunctionQuery::parse_query("<Display for FunctionKey>::fmt")
                    .expect("a root trait owner projection must parse");
                assert_eq!(root.projection(), "<Display for FunctionKey>::fmt");
            }

            #[test]
            fn accepts_a_generic_trait_owner_projection() {
                let projection = "adapters::coverage::<From<process::Error> for Error>::from";

                let query = FunctionQuery::parse_query(projection)
                    .expect("an exact generic trait owner projection must parse");

                assert_eq!(query.projection(), projection);
            }

            #[test]
            fn accepts_nested_generic_trait_owner_projections() {
                let projections = [
                    "workflow::<TryFrom<Dag<NestedWorkflow<T>>> for Workflow>::try_from",
                    "workflow::<TryFrom<RawWorkflow<T>> for Workflow>::try_from",
                ];

                for projection in projections {
                    let query = FunctionQuery::parse_query(projection)
                        .expect("an exact nested generic trait owner projection must parse");

                    assert_eq!(query.projection(), projection);
                }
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
                        FunctionQuery::parse_query(text).is_err(),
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
                    let error = FunctionQuery::parse_query(text)
                        .expect_err("an invalid identity component must refuse");

                    assert!(matches!(error, Error::Identity { .. }));
                    assert!(error.source().is_some());
                }
            }

            #[test]
            fn accepts_the_byte_ceiling_and_refuses_the_next_byte() {
                let mut components = vec!["a".repeat(255); 15];
                components.push("a".repeat(241));
                let longest = components.join("::");
                let oversized = format!("{longest}a");

                let accepted = FunctionQuery::parse_query(&longest);
                let refused = FunctionQuery::parse_query(&oversized);

                assert_eq!(accepted.err(), None, "the query byte ceiling must parse");
                assert_eq!(
                    refused,
                    Err(Error::TooLong {
                        domain: "function query",
                        limit: reported_byte_limit(MAX_FUNCTION_QUERY_BYTES),
                        length: reported_size(MAX_FUNCTION_QUERY_BYTES + 1),
                    }),
                    "the first byte above the query ceiling must refuse"
                );
            }

            #[test]
            fn ordinary_refusals_have_exact_source_shapes() {
                let empty = FunctionQuery::parse_query("").expect_err("an empty query must refuse");
                let malformed = FunctionQuery::parse_query("evidence/render")
                    .expect_err("a malformed query must refuse");
                let identity = FunctionQuery::parse_query("1package/lib:target/evidence::render")
                    .expect_err("an invalid identity must refuse");

                assert!(empty.source().is_none());
                assert!(malformed.source().is_none());
                assert!(identity.source().is_some());
                assert_eq!(empty.to_string(), "function query must not be empty");
                assert!(malformed.to_string().contains("is malformed"));
                assert!(identity.to_string().contains("is unusable"));
            }
        }
    }

    mod validate_query_bounds {
        use super::{
            Error, MAX_FUNCTION_QUERIES, MAX_FUNCTION_QUERY_BYTES, MAX_FUNCTION_QUERY_TOTAL_BYTES,
            reported_byte_limit, reported_query_limit, reported_size, validate_query_bounds,
        };

        #[test]
        fn accepts_empty_and_exactly_bounded_raw_lists() {
            let empty = Vec::new();
            let longest = vec!["a".repeat(MAX_FUNCTION_QUERY_BYTES)];
            let query = "a".repeat(256);
            let bounded = vec![query; MAX_FUNCTION_QUERIES];

            let empty_result = validate_query_bounds(&empty);
            let longest_result = validate_query_bounds(&longest);
            let bounded_result = validate_query_bounds(&bounded);

            assert_eq!(empty_result, Ok(()), "an absent query list must be bounded");
            assert_eq!(
                longest_result,
                Ok(()),
                "the exact per-query byte ceiling must be bounded"
            );
            assert_eq!(
                bounded_result,
                Ok(()),
                "the exact count and total-byte ceilings must be bounded"
            );
        }

        #[test]
        fn refuses_each_first_exceeded_ceiling() {
            let too_many = vec![String::new(); MAX_FUNCTION_QUERIES + 1];
            let too_long = vec!["a".repeat(MAX_FUNCTION_QUERY_BYTES + 1)];
            let query = "a".repeat(257);
            let too_large = vec![query; MAX_FUNCTION_QUERIES];
            let total_length = too_large.iter().map(String::len).sum();

            let count_result = validate_query_bounds(&too_many);
            let query_result = validate_query_bounds(&too_long);
            let total_result = validate_query_bounds(&too_large);

            assert_eq!(
                count_result,
                Err(Error::TooMany {
                    limit: reported_query_limit(MAX_FUNCTION_QUERIES),
                    count: reported_size(MAX_FUNCTION_QUERIES + 1),
                }),
                "the first count above the ceiling must refuse"
            );
            assert_eq!(
                query_result,
                Err(Error::TooLong {
                    domain: "function query",
                    limit: reported_byte_limit(MAX_FUNCTION_QUERY_BYTES),
                    length: reported_size(MAX_FUNCTION_QUERY_BYTES + 1),
                }),
                "the first per-query byte above the ceiling must refuse"
            );
            assert_eq!(
                total_result,
                Err(Error::TooLong {
                    domain: "function queries",
                    limit: reported_byte_limit(MAX_FUNCTION_QUERY_TOTAL_BYTES),
                    length: reported_size(total_length),
                }),
                "the first aggregate byte above the ceiling must refuse"
            );
        }
    }

    mod function_queries {
        mod queries {
            use super::super::{FunctionQueries, FunctionQuery};

            #[test]
            fn exposes_the_canonical_query_slice() {
                let texts = vec![
                    "zeta::run".to_owned(),
                    "alpha::run".to_owned(),
                    "zeta::run".to_owned(),
                ];
                let queries =
                    FunctionQueries::parse_queries(&texts).expect("the fixture queries must parse");

                let observed: Vec<&str> = queries
                    .queries()
                    .iter()
                    .map(FunctionQuery::original)
                    .collect();

                assert_eq!(observed, ["alpha::run", "zeta::run"]);
            }
        }

        mod parse_queries {
            use super::super::{
                Error, FunctionQueries, MAX_FUNCTION_QUERIES, MAX_FUNCTION_QUERY_TOTAL_BYTES,
                reported_byte_limit, reported_query_limit, reported_size,
            };

            #[test]
            fn requires_at_least_one_query() {
                assert_eq!(
                    FunctionQueries::parse_queries(&[]),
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

                let queries = FunctionQueries::parse_queries(&texts)
                    .expect("a non-empty exact query set must parse");
                let observed: Vec<&str> = queries
                    .queries()
                    .iter()
                    .map(super::super::FunctionQuery::original)
                    .collect();

                assert_eq!(observed, ["alpha::run", "zeta::run"]);
            }

            #[test]
            fn refuses_one_invalid_member() {
                let texts = vec!["alpha::run".to_owned(), "alpha::*".to_owned()];

                let _error = FunctionQueries::parse_queries(&texts)
                    .expect_err("one invalid query must refuse the complete set");
            }

            #[test]
            fn accepts_the_count_ceiling_and_refuses_one_more_query() {
                let accepted = vec!["module::run".to_owned(); MAX_FUNCTION_QUERIES];
                let refused = vec!["module::run".to_owned(); MAX_FUNCTION_QUERIES + 1];

                let accepted_result = FunctionQueries::parse_queries(&accepted);
                let refused_result = FunctionQueries::parse_queries(&refused);

                assert_eq!(
                    accepted_result.err(),
                    None,
                    "the query-count ceiling must parse"
                );
                assert_eq!(
                    refused_result,
                    Err(Error::TooMany {
                        limit: reported_query_limit(MAX_FUNCTION_QUERIES),
                        count: reported_size(MAX_FUNCTION_QUERIES + 1),
                    }),
                    "the first query above the count ceiling must refuse"
                );
            }

            #[test]
            fn refuses_a_valid_query_list_above_the_total_byte_ceiling() {
                let component = "a".repeat(255);
                let query = format!("module::{component}");
                let texts = vec![query; MAX_FUNCTION_QUERIES];
                let length = texts.iter().map(String::len).sum();

                let result = FunctionQueries::parse_queries(&texts);

                assert_eq!(
                    result,
                    Err(Error::TooLong {
                        domain: "function queries",
                        limit: reported_byte_limit(MAX_FUNCTION_QUERY_TOTAL_BYTES),
                        length: reported_size(length),
                    }),
                    "a valid query list above the total-byte ceiling must refuse"
                );
            }
        }
    }

    mod target_selection {
        mod functions {
            use super::super::TargetSelection;

            #[test]
            fn exposes_queries_only_for_function_bearing_shapes() {
                let query = vec!["evidence::render".to_owned()];
                let functions = TargetSelection::parse_selection(None, &query, false)
                    .expect("the function selection must parse");
                let change = TargetSelection::parse_selection(Some("HEAD"), &[], false)
                    .expect("the change selection must parse");

                assert_eq!(
                    functions.functions().map(|queries| queries.queries().len()),
                    Some(1)
                );
                assert!(change.functions().is_none());
            }
        }

        mod name {
            use super::super::TargetSelection;

            #[test]
            fn names_every_closed_selection_shape() {
                let query = vec!["evidence::render".to_owned()];
                let names = [
                    TargetSelection::parse_selection(None, &[], true)
                        .expect("all-functions must parse")
                        .name(),
                    TargetSelection::parse_selection(Some("HEAD"), &[], false)
                        .expect("change must parse")
                        .name(),
                    TargetSelection::parse_selection(None, &query, false)
                        .expect("functions must parse")
                        .name(),
                    TargetSelection::parse_selection(Some("HEAD"), &query, false)
                        .expect("changed-functions must parse")
                        .name(),
                ];

                assert_eq!(
                    names,
                    ["all-functions", "change", "functions", "changed-functions"]
                );
            }
        }

        mod selector {
            use super::super::TargetSelection;
            use crate::model::selector::Selector;

            #[test]
            fn exposes_selectors_only_for_change_bearing_shapes() {
                let query = vec!["evidence::render".to_owned()];
                let changed = TargetSelection::parse_selection(Some("HEAD"), &query, false)
                    .expect("the changed-function selection must parse");
                let functions = TargetSelection::parse_selection(None, &query, false)
                    .expect("the function selection must parse");

                assert_eq!(changed.selector().map(Selector::original), Some("HEAD"));
                assert!(functions.selector().is_none());
            }
        }

        mod parse_selection {
            use super::super::{Error, TargetSelection};
            use core::error::Error as _;

            #[test]
            fn constructs_each_closed_selection_shape() {
                let function = vec!["evidence::render".to_owned()];
                let change = TargetSelection::parse_selection(Some("HEAD"), &[], false)
                    .expect("a change selection must parse");
                let functions = TargetSelection::parse_selection(None, &function, false)
                    .expect("a function selection must parse");
                let intersection = TargetSelection::parse_selection(Some("HEAD"), &function, false)
                    .expect("an intersected selection must parse");
                let all = TargetSelection::parse_selection(None, &[], true)
                    .expect("exhaustive selection must parse");

                assert_eq!(all.name(), "all-functions");
                assert!(all.selector().is_none());
                assert!(all.functions().is_none());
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
            fn refuses_every_narrowed_all_functions_shape_before_parsing() {
                let invalid = vec!["evidence::*".to_owned()];
                for (selector, functions) in [
                    (Some("HEAD"), &[][..]),
                    (None, invalid.as_slice()),
                    (Some("HEAD"), invalid.as_slice()),
                ] {
                    let error = TargetSelection::parse_selection(selector, functions, true)
                        .expect_err("all-functions must remain unnarrowed");
                    assert_eq!(error, Error::IncompatibleAllFunctions);
                }
            }

            #[test]
            fn refuses_an_absent_selection() {
                let error = TargetSelection::parse_selection(None, &[], false)
                    .expect_err("an absent target selection must refuse");

                assert_eq!(error, Error::MissingSelection);
                assert!(error.source().is_none());
                assert!(error.to_string().contains("at least one function"));
            }

            #[test]
            fn retains_a_selector_refusal() {
                let function = vec!["evidence::render".to_owned()];
                for functions in [&[][..], function.as_slice()] {
                    let error =
                        TargetSelection::parse_selection(Some("main...HEAD"), functions, false)
                            .expect_err("an unsupported selector must refuse");

                    assert!(matches!(error, Error::Selector { .. }));
                    assert!(error.source().is_some());
                    assert!(error.to_string().contains("Git selector is unusable"));
                }
            }

            #[test]
            fn refuses_an_invalid_function_before_composition() {
                let functions = vec!["evidence::*".to_owned()];

                let error = TargetSelection::parse_selection(Some("HEAD"), &functions, false)
                    .expect_err("an invalid function query must refuse");

                assert!(matches!(error, Error::Identity { .. }));
            }
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "property fixtures fail by panicking; the harness reports the message"
)]
mod proptests {
    use super::{
        Error, FunctionQueries, FunctionQuery, FunctionQueryIngress, INGRESS_COUNT_SHIFT,
        INGRESS_TOTAL_MASK, TargetSelection, reported_byte_limit, reported_query_limit,
        reported_size, validate_query_bounds,
    };
    use crate::model::function::Error as FunctionError;
    use crate::model::selector::Error as SelectorError;
    use core::sync::atomic::Ordering;
    use proptest::{collection, option, prelude::*};

    const MIN_OVERFLOW: usize = 1;
    const QUERY_CHUNK_BYTES: usize = 256;

    fn ingress_state(ingress: &FunctionQueryIngress) -> (usize, usize) {
        let state = ingress.state.load(Ordering::Relaxed);
        (state >> INGRESS_COUNT_SHIFT, state & INGRESS_TOTAL_MASK)
    }

    mod reported_byte_limit {
        use super::reported_byte_limit;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn projects_every_generated_u16_byte_limit_exactly(value in any::<u16>()) {
                let observed = reported_byte_limit(usize::from(value));

                prop_assert_eq!(observed, u32::from(value));
            }
        }
    }

    mod reported_query_limit {
        use super::reported_query_limit;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn projects_every_generated_u16_query_limit_exactly(value in any::<u16>()) {
                let observed = reported_query_limit(usize::from(value));

                prop_assert_eq!(observed, value);
            }
        }
    }

    mod reported_size {
        use super::reported_size;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn projects_every_generated_u32_size_exactly(value in any::<u32>()) {
                let native = usize::try_from(value)
                    .expect("the pinned 64-bit target must represent every generated u32");

                let observed = reported_size(native);

                prop_assert_eq!(observed, u64::from(value));
            }
        }
    }

    fn error_case() -> impl Strategy<Value = (Error, String, Option<String>)> {
        prop_oneof![
            Just((
                Error::MissingSelection,
                "a Git selector or at least one function query is required".to_owned(),
                None,
            )),
            prop_oneof![Just("function query"), Just("function queries")].prop_map(|domain| {
                (
                    Error::Empty { domain },
                    format!("{domain} must not be empty"),
                    None,
                )
            }),
            (MIN_OVERFLOW..=1024, MIN_OVERFLOW..=1024).prop_map(|(limit, extra)| {
                let length = limit.wrapping_add(extra);
                (
                    Error::TooLong {
                        domain: "function query",
                        limit: reported_byte_limit(limit),
                        length: reported_size(length),
                    },
                    format!("function query is {length} bytes; the limit is {limit}"),
                    None,
                )
            }),
            (MIN_OVERFLOW..=128, MIN_OVERFLOW..=128).prop_map(|(limit, extra)| {
                let count = limit.wrapping_add(extra);
                (
                    Error::TooMany {
                        limit: reported_query_limit(limit),
                        count: reported_size(count),
                    },
                    format!("function query count {count} exceeds the limit {limit}"),
                    None,
                )
            }),
            "[a-z][a-z ]{0,31}".prop_map(|detail| {
                (
                    Error::Malformed {
                        domain: "function query",
                        detail: detail.clone(),
                    },
                    format!("function query is malformed: {detail}"),
                    None,
                )
            }),
            "[a-z][a-z ]{0,31}".prop_map(|detail| {
                let source = format!("identifier is malformed: {detail}");
                (
                    Error::Identity {
                        component: "identifier",
                        source: FunctionError::Malformed {
                            domain: "identifier",
                            detail,
                        },
                    },
                    format!("function query identifier is unusable: {source}"),
                    Some(source),
                )
            }),
            "[a-z][a-z0-9_]{0,15}".prop_map(|start| {
                let selector = format!("{start}...HEAD");
                let reason = "three-dot ranges are outside the initial selector language";
                let source = format!("selector {selector:?} is unsupported: {reason}");
                (
                    Error::Selector {
                        source: SelectorError::UnsupportedForm { selector, reason },
                    },
                    format!("Git selector is unusable: {source}"),
                    Some(source),
                )
            }),
        ]
    }

    mod error {
        #[expect(
            clippy::module_inception,
            reason = "the contract path mirrors the exact Rust source identity"
        )]
        mod error {
            #[expect(
                clippy::module_inception,
                reason = "the contract path mirrors the exact Rust source identity"
            )]
            mod error {
                mod source {
                    use super::super::super::super::*;
                    use core::error::Error as _;

                    proptest! {
                        #[test]
                        fn exposes_the_exact_generated_nested_source(
                            (error, _rendered, expected) in error_case(),
                        ) {
                            let actual = error.source().map(ToString::to_string);

                            prop_assert_eq!(actual, expected);
                        }
                    }
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::*;

                    proptest! {
                        #[test]
                        fn renders_every_generated_closed_shape_exactly(
                            (error, expected, _source) in error_case(),
                        ) {
                            let actual = error.to_string();

                            prop_assert_eq!(actual, expected);
                        }
                    }
                }
            }
        }
    }

    mod function_query_ingress {
        mod accept {
            use super::super::*;

            proptest! {
                #[test]
                fn accepts_every_generated_bounded_stream_transactionally(
                    texts in collection::vec("[a-z]{0,64}", 0..=64),
                ) {
                    let ingress = FunctionQueryIngress::new();
                    let expected_total = texts
                        .iter()
                        .fold(usize::MIN, |total, text| total.wrapping_add(text.len()));
                    let expected = texts.iter().cloned().map(Ok).collect::<Vec<_>>();
                    let expected_count = expected.len();

                    let results = texts
                        .into_iter()
                        .map(|text| ingress.accept(text))
                        .collect::<Vec<_>>();
                    let state = ingress_state(&ingress);

                    prop_assert_eq!(results, expected);
                    prop_assert_eq!(state, (expected_count, expected_total));
                }

                #[test]
                fn accepts_every_generated_query_at_the_per_query_ceiling(
                    character in "[a-z]",
                ) {
                    let ingress = FunctionQueryIngress::new();
                    let text = character.repeat(super::super::super::MAX_FUNCTION_QUERY_BYTES);

                    let result = ingress.accept(text.clone());
                    let state = ingress_state(&ingress);

                    prop_assert_eq!(result, Ok(text));
                    prop_assert_eq!(state, (1, super::super::super::MAX_FUNCTION_QUERY_BYTES));
                }

                #[test]
                fn refuses_every_generated_per_query_overflow_without_mutation(
                    extra in MIN_OVERFLOW..=128,
                ) {
                    let ingress = FunctionQueryIngress::new();
                    let length = super::super::super::MAX_FUNCTION_QUERY_BYTES.wrapping_add(extra);

                    let result = ingress.accept("a".repeat(length));
                    let state = ingress_state(&ingress);

                    prop_assert_eq!(
                        result,
                        Err(Error::TooLong {
                            domain: "function query",
                            limit: reported_byte_limit(super::super::super::MAX_FUNCTION_QUERY_BYTES),
                            length: reported_size(length),
                        })
                    );
                    prop_assert_eq!(state, (0, 0));
                }

                #[test]
                fn refuses_every_generated_count_overflow_without_mutating_the_ceiling(
                    extra in MIN_OVERFLOW..=32,
                ) {
                    let ingress = FunctionQueryIngress::new();
                    let ceiling = super::super::super::MAX_FUNCTION_QUERIES;
                    let count = ceiling.wrapping_add(extra);
                    let texts = vec!["a".to_owned(); count];
                    let mut expected = vec![Ok("a".to_owned()); ceiling];
                    expected.extend(vec![
                        Err(Error::TooMany {
                            limit: reported_query_limit(ceiling),
                            count: reported_size(ceiling.wrapping_add(1)),
                        });
                        extra
                    ]);

                    let results = texts
                        .into_iter()
                        .map(|text| ingress.accept(text))
                        .collect::<Vec<_>>();
                    let state = ingress_state(&ingress);

                    prop_assert_eq!(results, expected);
                    prop_assert_eq!(state, (ceiling, ceiling));
                }

                #[test]
                fn refuses_every_generated_total_overflow_transactionally(
                    extra in MIN_OVERFLOW..=128,
                ) {
                    let ingress = FunctionQueryIngress::new();
                    let mut texts = vec!["a".repeat(256); 255];
                    texts.push("a".repeat(QUERY_CHUNK_BYTES.wrapping_add(extra)));
                    let mut expected = vec![Ok("a".repeat(256)); 255];
                    expected.push(Err(Error::TooLong {
                        domain: "function queries",
                        limit: reported_byte_limit(
                            super::super::super::MAX_FUNCTION_QUERY_TOTAL_BYTES,
                        ),
                        length: reported_size(
                            super::super::super::MAX_FUNCTION_QUERY_TOTAL_BYTES.wrapping_add(extra),
                        ),
                    }));

                    let results = texts
                        .into_iter()
                        .map(|text| ingress.accept(text))
                        .collect::<Vec<_>>();
                    let state = ingress_state(&ingress);

                    prop_assert_eq!(results, expected);
                    prop_assert_eq!(
                        state,
                        (
                            super::super::super::MAX_FUNCTION_QUERIES.wrapping_sub(1),
                            super::super::super::MAX_FUNCTION_QUERY_TOTAL_BYTES.wrapping_sub(256),
                        )
                    );
                }
            }
        }
    }

    mod function_query {
        mod target {
            use super::super::FunctionQuery;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn exposes_generated_optional_target_qualifiers(
                    package in "[a-z][a-z0-9_-]{0,15}",
                    target_name in "[a-z][a-z0-9_-]{0,15}",
                    module in "[a-z][a-z0-9_]{0,15}",
                    function in "[a-z][a-z0-9_]{0,15}",
                    library in any::<bool>(),
                ) {
                    let projection = format!("{module}::{function}");
                    let short = FunctionQuery::parse_query(&projection)
                        .expect("generated function projections must parse");
                    prop_assert!(short.target().is_none());

                    let kind = if library { "lib" } else { "bin" };
                    let qualified = format!("{package}/{kind}:{target_name}/{projection}");
                    let query = FunctionQuery::parse_query(&qualified)
                        .expect("generated qualified queries must parse");
                    let target = query.target().expect("qualified queries have a target");

                    prop_assert_eq!(target.package.text(), package);
                    prop_assert_eq!(target.kind.name(), kind);
                    prop_assert_eq!(target.name.text(), target_name);
                }
            }
        }

        mod projection {
            use super::super::FunctionQuery;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn extracts_generated_qualified_function_projections(
                    package in "[a-z][a-z0-9_-]{0,15}",
                    target in "[a-z][a-z0-9_-]{0,15}",
                    module in "[a-z][a-z0-9_]{0,15}",
                    function in "[a-z][a-z0-9_]{0,15}",
                ) {
                    let projection = format!("{module}::{function}");
                    let text = format!("{package}/bin:{target}/{projection}");
                    let query = FunctionQuery::parse_query(&text)
                        .expect("generated qualified queries must parse");

                    prop_assert_eq!(query.projection(), projection);
                }
            }
        }

        mod original {
            use super::super::FunctionQuery;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_qualified_caller_spellings(
                    package in "[a-z][a-z0-9_-]{0,15}",
                    target in "[a-z][a-z0-9_-]{0,15}",
                    module in "[a-z][a-z0-9_]{0,15}",
                    function in "[a-z][a-z0-9_]{0,15}",
                    library in any::<bool>(),
                ) {
                    let kind = if library { "lib" } else { "bin" };
                    let text = format!("{package}/{kind}:{target}/{module}::{function}");
                    let query = FunctionQuery::parse_query(&text)
                        .expect("generated qualified queries must parse");

                    prop_assert_eq!(query.original(), text);
                }
            }
        }

        mod parse_query {
            use super::super::*;
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName, TraitPath, TypePath,
            };

            proptest! {
                #[test]
                fn accepts_generated_short_projections(
                    module in "[a-z][a-z0-9_]{0,15}",
                    function in "[a-z][a-z0-9_]{0,15}",
                ) {
                    let text = format!("{module}::{function}");

                    let query = FunctionQuery::parse_query(&text)
                        .expect("a generated exact projection must parse");

                    prop_assert_eq!(query.original(), text.as_str());
                    prop_assert_eq!(query.projection(), text.as_str());
                    prop_assert!(query.target().is_none());
                }

                #[test]
                fn accepts_generated_target_qualified_projections(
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

                    let query = FunctionQuery::parse_query(&text)
                        .expect("a generated qualified projection must parse");

                    prop_assert_eq!(query.original(), text.as_str());
                    prop_assert_eq!(query.projection(), format!("{module}::{function}"));
                    prop_assert_eq!(query.target().map(|value| value.kind.name()), Some(kind));
                }

                #[test]
                fn every_generated_recursive_identity_round_trips_through_query_projection(
                    suffix in "[A-Z][A-Za-z0-9_]{0,7}",
                ) {
                    let trait_path = format!("TryFrom<Outer{suffix}<Inner{suffix}>>");
                    let key = FunctionKey {
                        target: CargoTarget {
                            package: PackageName::parse("witness")
                                .expect("the package must parse"),
                            name: TargetName::parse("witness")
                                .expect("the target must parse"),
                            kind: TargetKind::Library,
                        },
                        module_path: ModulePath::parse("workflow")
                            .expect("the module must parse"),
                        owner: Owner::Trait {
                            trait_path: TraitPath::parse(&trait_path)
                                .expect("the recursive trait path must parse"),
                            type_path: TypePath::parse("Workflow")
                                .expect("the implementing type must parse"),
                        },
                        name: Identifier::parse("try_from")
                            .expect("the function name must parse"),
                    };
                    let projection = key.qualified();

                    let query = FunctionQuery::parse_query(&projection)
                        .expect("the generated canonical identity must parse as a query");

                    prop_assert_eq!(query.projection(), projection);
                }

                #[test]
                fn accepts_every_generated_query_at_the_byte_ceiling(character in "[a-z]") {
                    let mut components = vec!["a".repeat(255); 15];
                    components.push(format!("{}{}", "a".repeat(240), character));
                    let text = components.join("::");

                    let result = FunctionQuery::parse_query(&text);

                    prop_assert_eq!(text.len(), super::super::super::MAX_FUNCTION_QUERY_BYTES);
                    prop_assert!(result.is_ok(), "the exact query byte ceiling must parse");
                }

                #[test]
                fn refuses_every_query_above_the_byte_ceiling(extra in MIN_OVERFLOW..=128) {
                    let length = super::super::super::MAX_FUNCTION_QUERY_BYTES.wrapping_add(extra);
                    let text = "a".repeat(length);

                    let result = FunctionQuery::parse_query(&text);

                    prop_assert_eq!(
                        result,
                        Err(Error::TooLong {
                            domain: "function query",
                            limit: reported_byte_limit(super::super::super::MAX_FUNCTION_QUERY_BYTES),
                            length: reported_size(length),
                        })
                    );
                }

                #[test]
                fn refuses_every_generated_control_character(
                    name in "[a-z][a-z0-9_]{0,15}",
                    control in prop_oneof![Just('\0'), Just('\n'), Just('\t')],
                ) {
                    let text = format!("module::{name}{control}");

                    let result = FunctionQuery::parse_query(&text);

                    prop_assert_eq!(
                        result,
                        Err(Error::Malformed {
                            domain: "function query",
                            detail: format!("control character {control:?} is not allowed"),
                        })
                    );
                }

                #[test]
                fn refuses_every_generated_non_field_slash_shape(
                    left in "[a-z][a-z0-9_]{0,15}",
                    right in "[a-z][a-z0-9_]{0,15}",
                ) {
                    let text = format!("{left}/{right}");

                    let result = FunctionQuery::parse_query(&text);

                    prop_assert_eq!(
                        result,
                        Err(Error::Malformed {
                            domain: "function query",
                            detail: "expected FUNCTION or PACKAGE/KIND:TARGET/FUNCTION".to_owned(),
                        })
                    );
                }

                #[test]
                fn retains_every_generated_target_identity_refusal(
                    package in "[a-z][a-z0-9_-]{0,15}",
                ) {
                    let text = format!("1{package}/lib:target/module::run");

                    let result = FunctionQuery::parse_query(&text);

                    prop_assert_eq!(
                        result,
                        Err(Error::Identity {
                            component: "package",
                            source: FunctionError::Malformed {
                                domain: "package name",
                                detail: "a name starts with an ASCII letter".to_owned(),
                            },
                        })
                    );
                }

                #[test]
                fn retains_every_generated_projection_identity_refusal(
                    name in "[a-z][a-z0-9_]{0,15}",
                ) {
                    let text = format!("module::{name}*");

                    let result = FunctionQuery::parse_query(&text);

                    prop_assert_eq!(
                        result,
                        Err(Error::Identity {
                            component: "identifier",
                            source: FunctionError::Malformed {
                                domain: "identifier",
                                detail: "character '*' is not allowed in an identifier".to_owned(),
                            },
                        })
                    );
                }

                #[test]
                fn preserves_every_generated_trait_projection_boundary(
                    suffix in "[A-Za-z][A-Za-z0-9_]{0,7}",
                ) {
                    let trait_name = format!("Display{suffix}");
                    let type_name = format!("Type{suffix}");
                    let function = format!("run{suffix}");
                    let cases = [
                        (format!("<{trait_name} for {type_name}>::{function}"), true),
                        (
                            format!(
                                "model::<From<process::{type_name}> for {type_name}>::{function}"
                            ),
                            true,
                    ),
                    (format!("model<{trait_name} for {type_name}>::{function}"), false),
                    (
                        format!("0model::<{trait_name} for {type_name}>::{function}"),
                        false,
                    ),
                    (format!("<{trait_name} {type_name}>::{function}"), false),
                        (format!("<{trait_name} for {type_name}::{function}"), false),
                        (format!("<0Trait for {type_name}>::{function}"), false),
                        (format!("<{trait_name} for 0Type>::{function}"), false),
                        (format!("<{trait_name} for {type_name}>::0run"), false),
                    ];

                    for (query, accepted) in cases {
                        prop_assert_eq!(FunctionQuery::parse_query(&query).is_ok(), accepted);
                    }
                }
            }

            proptest! {
                #[test]
                fn refuses_the_empty_projection(text in Just(String::new())) {
                    let result = FunctionQuery::parse_query(&text);

                    prop_assert_eq!(
                        result,
                        Err(Error::Empty {
                            domain: "function query",
                        })
                    );
                }
            }
        }
    }

    mod function_queries {
        mod queries {
            use super::super::FunctionQueries;
            use alloc::collections::BTreeSet;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn exposes_every_generated_distinct_query_in_order(
                    names in prop::collection::vec("[a-z][a-z0-9_]{0,15}", 1..=8),
                ) {
                    let texts = names
                        .iter()
                        .map(|name| format!("module::{name}"))
                        .collect::<Vec<_>>();
                    let expected = texts.iter().cloned().collect::<BTreeSet<_>>()
                        .into_iter().collect::<Vec<_>>();
                    let queries = FunctionQueries::parse_queries(&texts)
                        .expect("generated exact queries must parse");
                    let observed = queries.queries().iter()
                        .map(|query| query.original().to_owned())
                        .collect::<Vec<_>>();

                    prop_assert_eq!(observed, expected);
                }
            }
        }

        mod parse_queries {
            use super::super::*;
            use alloc::collections::BTreeSet;

            proptest! {
                #[test]
                fn canonicalizes_every_generated_order_and_duplicate(
                    left_name in "[a-z][a-z0-9_]{0,15}",
                    right_name in "[a-z][a-z0-9_]{0,15}",
                ) {
                    let left = format!("module::{left_name}");
                    let right = format!("module::{right_name}");
                    let first_texts = vec![left.clone(), right.clone(), left.clone()];
                    let second_texts = vec![right, left];

                    let first_queries = FunctionQueries::parse_queries(&first_texts)
                        .expect("the first generated query set must parse");
                    let second_queries = FunctionQueries::parse_queries(&second_texts)
                        .expect("the second generated query set must parse");

                    prop_assert_eq!(first_queries, second_queries);
                }

                #[test]
                fn refuses_every_count_above_the_ceiling(extra in MIN_OVERFLOW..=32) {
                    let count = super::super::super::MAX_FUNCTION_QUERIES.wrapping_add(extra);
                    let texts = vec!["module::run".to_owned(); count];

                    let result = FunctionQueries::parse_queries(&texts);

                    prop_assert_eq!(
                        result,
                        Err(Error::TooMany {
                            limit: reported_query_limit(super::super::super::MAX_FUNCTION_QUERIES),
                            count: reported_size(count),
                        })
                    );
                }

                #[test]
                fn accepts_every_generated_nonempty_set(
                    texts in collection::vec("[a-z][a-z0-9_]{0,15}", 1..=8),
                ) {
                    let qualified = texts
                        .iter()
                        .map(|name| format!("module::{name}"))
                        .collect::<Vec<_>>();
                    let expected = qualified
                        .iter()
                        .cloned()
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect::<Vec<_>>();

                    let result = FunctionQueries::parse_queries(&qualified);

                    let queries = result.expect("a generated non-empty exact set must parse");
                    let actual = queries
                        .queries()
                        .iter()
                        .map(|query| query.original().to_owned())
                        .collect::<Vec<_>>();
                    prop_assert_eq!(actual, expected);
                }

                #[test]
                fn refuses_the_empty_set(texts in Just(Vec::<String>::new())) {
                    let result = FunctionQueries::parse_queries(&texts);

                    prop_assert_eq!(
                        result,
                        Err(Error::Empty {
                            domain: "function queries",
                        })
                    );
                }

                #[test]
                fn retains_every_generated_invalid_member_refusal(
                    name in "[a-z][a-z0-9_]{0,15}",
                ) {
                    let texts = vec!["module::valid".to_owned(), format!("module::{name}*")];

                    let result = FunctionQueries::parse_queries(&texts);

                    prop_assert_eq!(
                        result,
                        Err(Error::Identity {
                            component: "identifier",
                            source: FunctionError::Malformed {
                                domain: "identifier",
                                detail: "character '*' is not allowed in an identifier".to_owned(),
                            },
                        })
                    );
                }
            }
        }
    }

    mod target_selection {
        mod functions {
            use super::super::*;

            proptest! {
                #[test]
                fn exposes_every_generated_function_query(name in "[a-z][a-z0-9_]{0,15}") {
                    let query = format!("module::{name}");
                    let functions = vec![query.clone()];
                    let selection = TargetSelection::parse_selection(None, &functions, false)
                        .expect("the generated function selection must parse");

                    prop_assert_eq!(
                        selection
                            .functions()
                            .and_then(|queries| queries.queries().first())
                            .map(FunctionQuery::original),
                        Some(query.as_str()),
                    );
                }
            }
        }

        mod name {
            use super::super::*;

            proptest! {
                #[test]
                fn names_each_generated_selection_shape(
                    with_selector in any::<bool>(),
                    with_function in any::<bool>(),
                ) {
                    let selector = with_selector.then_some("HEAD");
                    let functions = if with_function {
                        vec!["module::run".to_owned()]
                    } else {
                        Vec::new()
                    };
                    let selection = TargetSelection::parse_selection(selector, &functions, false);
                    let expected = match (with_selector, with_function) {
                        (false, false) => None,
                        (true, false) => Some("change"),
                        (false, true) => Some("functions"),
                        (true, true) => Some("changed-functions"),
                    };

                    prop_assert_eq!(selection.as_ref().ok().map(TargetSelection::name), expected);
                }
            }
        }

        mod selector {
            use super::super::*;

            proptest! {
                #[test]
                fn exposes_a_selector_exactly_when_generated(
                    with_selector in any::<bool>(),
                    with_function in any::<bool>(),
                ) {
                    prop_assume!(with_selector || with_function);
                    let selector = with_selector.then_some("HEAD");
                    let functions = if with_function {
                        vec!["module::run".to_owned()]
                    } else {
                        Vec::new()
                    };
                    let selection = TargetSelection::parse_selection(selector, &functions, false)
                        .expect("the generated nonempty selection must parse");

                    prop_assert_eq!(selection.selector().is_some(), with_selector);
                }
            }
        }

        mod parse_selection {
            use super::super::*;

            proptest! {
            #[test]
            fn chooses_the_generated_nonempty_selection_shape(
                selector in option::of(Just("HEAD")),
                function in option::of("[a-z][a-z0-9_]{0,15}"),
            ) {
                let functions: Vec<String> = function
                    .into_iter()
                    .map(|name| format!("module::{name}"))
                    .collect();

                let selection = TargetSelection::parse_selection(selector, &functions, false);

                match (selector.is_some(), functions.is_empty()) {
                    (false, true) => {
                        prop_assert_eq!(selection, Err(Error::MissingSelection));
                    }
                    (true, true) => {
                        prop_assert_eq!(selection.map(|value| value.name()), Ok("change"));
                    }
                    (false, false) => {
                        prop_assert_eq!(selection.map(|value| value.name()), Ok("functions"));
                    }
                    (true, false) => {
                        prop_assert_eq!(
                            selection.map(|value| value.name()),
                            Ok("changed-functions")
                        );
                    }
                }
            }

            #[test]
            fn refuses_every_generated_unsupported_selector(
                start in "[a-z][a-z0-9_]{0,15}",
                with_function in any::<bool>(),
            ) {
                let selector = format!("{start}...HEAD");
                let functions = if with_function {
                    vec!["module::run".to_owned()]
                } else {
                    Vec::new()
                };

                let result = TargetSelection::parse_selection(Some(&selector), &functions, false);

                prop_assert!(
                    matches!(result, Err(Error::Selector { .. })),
                    "an unsupported selector must retain a selector refusal"
                );
            }

            #[test]
            fn retains_every_generated_function_refusal_before_composition(
                selector in option::of(Just("HEAD")),
                name in "[a-z][a-z0-9_]{0,15}",
            ) {
                let functions = vec![format!("module::{name}*")];

                let result = TargetSelection::parse_selection(selector, &functions, false);

                prop_assert_eq!(
                    result,
                    Err(Error::Identity {
                        component: "identifier",
                        source: FunctionError::Malformed {
                            domain: "identifier",
                            detail: "character '*' is not allowed in an identifier".to_owned(),
                        },
                    })
                );
            }
            }
        }
    }

    mod validate_query_bounds {
        use super::*;

        proptest! {
            #[test]
            fn accepts_every_generated_list_within_all_ceilings(
                texts in collection::vec("[a-z]{0,64}", 0..=64),
            ) {
                let result = validate_query_bounds(&texts);

                prop_assert_eq!(result, Ok(()));
            }

            #[test]
            fn accepts_every_generated_list_at_the_byte_ceilings(character in "[a-z]") {
                const EXACT_TOTAL_QUERY_COUNT: usize = 16;
                let text = character.repeat(super::super::MAX_FUNCTION_QUERY_BYTES);
                let texts = vec![text; EXACT_TOTAL_QUERY_COUNT];

                let result = validate_query_bounds(&texts);

                prop_assert_eq!(result, Ok(()));
            }

            #[test]
            fn refuses_every_generated_per_query_overflow(extra in MIN_OVERFLOW..=128) {
                let length = super::super::MAX_FUNCTION_QUERY_BYTES.wrapping_add(extra);
                let texts = vec!["a".repeat(length)];

                let result = validate_query_bounds(&texts);

                prop_assert_eq!(
                    result,
                    Err(Error::TooLong {
                        domain: "function query",
                        limit: reported_byte_limit(super::super::MAX_FUNCTION_QUERY_BYTES),
                        length: reported_size(length),
                    })
                );
            }

            #[test]
            fn refuses_every_generated_count_overflow(extra in MIN_OVERFLOW..=32) {
                let count = super::super::MAX_FUNCTION_QUERIES.wrapping_add(extra);
                let texts = vec![String::new(); count];

                let result = validate_query_bounds(&texts);

                prop_assert_eq!(
                    result,
                    Err(Error::TooMany {
                        limit: reported_query_limit(super::super::MAX_FUNCTION_QUERIES),
                        count: reported_size(count),
                    })
                );
            }

            #[test]
            fn refuses_every_generated_total_byte_overflow(extra in MIN_OVERFLOW..=128) {
                let mut texts = vec!["a".repeat(256); 255];
                texts.push("a".repeat(QUERY_CHUNK_BYTES.wrapping_add(extra)));

                let result = validate_query_bounds(&texts);

                prop_assert_eq!(
                    result,
                    Err(Error::TooLong {
                        domain: "function queries",
                        limit: reported_byte_limit(super::super::MAX_FUNCTION_QUERY_TOTAL_BYTES),
                        length: reported_size(
                            super::super::MAX_FUNCTION_QUERY_TOTAL_BYTES.wrapping_add(extra),
                        ),
                    })
                );
            }
        }
    }
}
