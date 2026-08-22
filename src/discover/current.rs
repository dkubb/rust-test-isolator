//! Current-checkout function inventory and exact query resolution.
//!
//! Function-only selection must not pretend that a Git change exists. This
//! module walks the resolved module graph of the captured checkout, parses
//! each claimed Rust source once, and retains active, inactive, and
//! undecidable supported identities. Exact user queries resolve against that
//! closed catalog before planning can receive an active [`TargetFunction`].

#![expect(
    clippy::implicit_return,
    reason = "the current-function pipeline uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible inventory and resolution are intentionally expressed with `?`"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the current inventory lifecycle from refusal to resolution"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "CurrentFunctions is the documented domain name in the current inventory module"
)]
#![expect(
    clippy::single_call_fn,
    reason = "named projection helpers keep identity matching and source provenance explicit"
)]

use crate::cargo::{Error as CargoError, ModuleIndex};
use crate::discover::spans::{self, FileIndex, IndexedFunction};
use crate::discover::targets::{Configurations, SourceReadError, Sources};
use crate::failure::FailureClass;
use crate::git::blob::{AcquiredSource, AcquiredSources, SourceProjectionFailure};
use crate::model::function::{
    CfgActivity, ExplicitInputs, FunctionKey, TargetFunction, TargetSet, Visibility,
};
use crate::model::repository::RepositoryPath;
use crate::model::selection::{FunctionQueries, FunctionQuery};
use alloc::collections::{BTreeMap, BTreeSet};
use core::error;
use core::fmt;

/// One failure while inventorying or resolving current functions.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the current inventory refusal set is one closed boundary contract"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// One current source could not be read from its authoritative snapshot.
    SourceRead {
        /// The exact source-boundary refusal.
        source: SourceReadError,
    },
    /// A successful current-source acquisition was rejected later.
    SourceProjection {
        /// The exact acquisition and later current-inventory refusal.
        source: Box<SourceProjectionFailure<Self>>,
    },
    /// One claimed path did not resolve to exactly one Cargo location.
    Location {
        /// The exact module-index refusal.
        source: Box<CargoError>,
    },
    /// One current file did not lift into model identity.
    Spans {
        /// The exact lifting refusal.
        source: spans::Error,
    },
    /// A claimed current source was proven absent.
    MissingSource {
        /// The exact claimed source path.
        path: RepositoryPath,
    },
    /// A current path belongs to a package without recorded configuration.
    UnconfiguredPackage {
        /// The package with no configuration.
        package: String,
    },
    /// One exact query names no supported current function.
    MissingQuery {
        /// The exact caller spelling.
        query: String,
    },
    /// One fully qualified query names the wrong Cargo target.
    TargetMismatchQuery {
        /// The exact caller spelling.
        query: String,
        /// Every fully qualified correction candidate in canonical order.
        candidates: Vec<String>,
    },
    /// One short exact query names several current functions.
    AmbiguousQuery {
        /// The exact caller spelling.
        query: String,
        /// Every fully qualified candidate in canonical order.
        candidates: Vec<String>,
    },
    /// One exact query names a function that is not active.
    UnavailableQuery {
        /// The exact caller spelling.
        query: String,
        /// The fully qualified current function.
        function: String,
        /// Its exact configuration activity.
        activity: CfgActivity,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::SourceRead { source } => source.class(),
            Self::SourceProjection { source } => source.cause().class(),
            Self::Location { source } => source.class(),
            Self::Spans { source } => source.class(),
            Self::MissingSource { .. }
            | Self::UnconfiguredPackage { .. }
            | Self::MissingQuery { .. }
            | Self::TargetMismatchQuery { .. }
            | Self::AmbiguousQuery { .. }
            | Self::UnavailableQuery { .. } => FailureClass::Discovery,
        }
    }

    /// Separates exact successful source acquisitions from their later
    /// refusal, or returns an ordinary refusal unchanged.
    ///
    /// # Errors
    ///
    /// Returns this ordinary refusal unchanged when it has no successful
    /// current-source acquisition to separate.
    #[inline]
    pub fn into_source_projection(self) -> Result<SourceProjectionFailure<Self>, Self> {
        match self {
            Self::SourceProjection { source } => Ok(*source),
            Self::Location { source } => match source.into_source_projection() {
                Ok(projection) => {
                    let (acquisitions, cause) = projection.into_parts();
                    Ok(acquisitions.refused(Self::Location {
                        source: Box::new(cause),
                    }))
                }
                Err(ordinary) => Err(Self::Location {
                    source: Box::new(ordinary),
                }),
            },
            ordinary @ (Self::SourceRead { .. }
            | Self::Spans { .. }
            | Self::MissingSource { .. }
            | Self::UnconfiguredPackage { .. }
            | Self::MissingQuery { .. }
            | Self::TargetMismatchQuery { .. }
            | Self::AmbiguousQuery { .. }
            | Self::UnavailableQuery { .. }) => Err(ordinary),
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceRead { source } => write!(f, "{source}"),
            Self::SourceProjection { source } => write!(f, "{}", source.cause()),
            Self::Location { source } => write!(f, "{source}"),
            Self::Spans { source } => write!(f, "{source}"),
            Self::MissingSource { path } => {
                write!(f, "claimed current source {path} is absent")
            }
            Self::UnconfiguredPackage { package } => {
                write!(f, "package {package} has no recorded build configuration")
            }
            Self::MissingQuery { query } => {
                write!(
                    f,
                    "function query \"{query}\" has no supported current match"
                )
            }
            Self::TargetMismatchQuery { query, candidates } => write!(
                f,
                "function query \"{query}\" names no function in that Cargo target; \
                 canonical candidates: {}",
                candidates.join(", ")
            ),
            Self::AmbiguousQuery { query, candidates } => write!(
                f,
                "function query \"{query}\" is ambiguous: {}",
                candidates.join(", ")
            ),
            Self::UnavailableQuery {
                query,
                function,
                activity,
            } => write!(
                f,
                "function query \"{query}\" names {function}, which is {}",
                activity.describe()
            ),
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
            Self::SourceRead { source } => Some(source),
            Self::SourceProjection { source } => Some(source.cause()),
            Self::Location { source } => Some(source.as_ref()),
            Self::Spans { source } => Some(source),
            Self::MissingSource { .. }
            | Self::UnconfiguredPackage { .. }
            | Self::MissingQuery { .. }
            | Self::TargetMismatchQuery { .. }
            | Self::AmbiguousQuery { .. }
            | Self::UnavailableQuery { .. } => None,
        }
    }
}

impl From<spans::Error> for Error {
    #[inline]
    fn from(source: spans::Error) -> Self {
        Self::Spans { source }
    }
}

/// Every supported function in the captured current checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentFunctions {
    /// Supported records grouped by canonical structured identity.
    functions: BTreeMap<FunctionKey, Vec<IndexedFunction>>,
}

impl CurrentFunctions {
    /// Every current function required by later contract mapping.
    #[inline]
    #[must_use]
    pub fn module_functions(&self) -> Vec<(FunctionKey, Visibility, ExplicitInputs)> {
        self.functions
            .values()
            .flatten()
            .map(|function| {
                (
                    function.id.key.clone(),
                    function.visibility,
                    function.explicit_inputs,
                )
            })
            .collect()
    }

    /// Resolves every exact query against the current catalog.
    ///
    /// # Errors
    ///
    /// Returns an error when a query is missing, ambiguous, inactive,
    /// undecidable, or cannot become a verification target.
    #[inline]
    pub fn resolve(&self, queries: &FunctionQueries) -> Result<ResolvedFunctions, Error> {
        let mut mappings = Vec::new();
        let mut targets = BTreeMap::new();
        for query in queries.queries() {
            let candidates = self
                .functions
                .iter()
                .filter(|(key, _functions)| matches(query, key))
                .collect::<Vec<_>>();
            let definitions = match candidates.as_slice() {
                [] => return Err(missing_query(&self.functions, query)),
                [(_key, definitions)] => definitions.as_slice(),
                several => {
                    return Err(Error::AmbiguousQuery {
                        query: query.original().to_owned(),
                        candidates: several
                            .iter()
                            .map(|(key, _functions)| qualified(key))
                            .collect(),
                    });
                }
            };
            let viable = definitions
                .iter()
                .filter(|candidate| !matches!(&candidate.activity, CfgActivity::Inactive { .. }))
                .collect::<Vec<_>>();
            let candidate = match viable.as_slice() {
                [candidate] => *candidate,
                [] => definitions.first().ok_or_else(|| Error::MissingQuery {
                    query: query.original().to_owned(),
                })?,
                several => {
                    return Err(Error::AmbiguousQuery {
                        query: query.original().to_owned(),
                        candidates: located_candidates(several),
                    });
                }
            };
            let target = TargetFunction::new(
                candidate.id.clone(),
                candidate.visibility,
                candidate.explicit_inputs,
                &candidate.activity,
            )
            .map_err(|_source| Error::UnavailableQuery {
                query: query.original().to_owned(),
                function: qualified(&candidate.id.key),
                activity: candidate.activity.clone(),
            })?;
            targets.insert(target.key().clone(), target.clone());
            mappings.push(ResolvedFunction {
                query: query.clone(),
                target,
            });
        }
        Ok(ResolvedFunctions {
            targets: TargetSet::from_keyed(targets),
            mappings,
        })
    }
}

/// One exact query resolved to one active current function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFunction {
    /// The validated caller projection.
    query: FunctionQuery,
    /// The exact active current function it names.
    target: TargetFunction,
}

impl ResolvedFunction {
    /// The validated caller projection.
    #[inline]
    #[must_use]
    pub const fn query(&self) -> &FunctionQuery {
        &self.query
    }

    /// The exact active current function it names.
    #[inline]
    #[must_use]
    pub const fn target(&self) -> &TargetFunction {
        &self.target
    }
}

/// One non-empty exact resolution of caller queries to active functions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFunctions {
    /// Deduplicated active targets in canonical structured-identity order.
    targets: TargetSet,
    /// Every distinct query and its exact target in query order.
    mappings: Vec<ResolvedFunction>,
}

impl ResolvedFunctions {
    /// The deduplicated active targets.
    #[inline]
    #[must_use]
    pub const fn targets(&self) -> &TargetSet {
        &self.targets
    }

    /// Every distinct query and its exact target in canonical query order.
    #[inline]
    #[must_use]
    pub fn mappings(&self) -> &[ResolvedFunction] {
        &self.mappings
    }
}

/// Inventories every supported function in the captured current checkout.
///
/// # Errors
///
/// Returns a refusal when a claimed source cannot be read, parsed, located,
/// configured, or folded into one canonical current-function catalog.
#[inline]
pub fn inventory(
    index: &ModuleIndex,
    sources: &dyn Sources,
    configurations: &Configurations,
) -> Result<CurrentFunctions, Error> {
    let mut functions: BTreeMap<FunctionKey, Vec<IndexedFunction>> = BTreeMap::new();
    for located in index.source_locations() {
        let (path, location) = located.map_err(|source| Error::Location {
            source: Box::new(source),
        })?;
        let configuration = configurations
            .get(&location.target.package)
            .ok_or_else(|| Error::UnconfiguredPackage {
                package: location.target.package.to_string(),
            })?;
        let acquisition = sources
            .acquire_after(path)
            .map_err(|source| Error::SourceRead { source })?;
        let text = acquisition.text().ok_or_else(|| {
            source_refusal(&acquisition, Error::MissingSource { path: path.clone() })
        })?;
        let parsed = projected(
            &acquisition,
            FileIndex::parse(text, path.clone(), location, configuration).map_err(Error::from),
        )?;
        for function in parsed.functions() {
            let key = function.id.key.clone();
            functions.entry(key).or_default().push(function.clone());
        }
    }
    Ok(CurrentFunctions { functions })
}

/// Whether one exact query projection names one structured identity.
fn matches(query: &FunctionQuery, key: &FunctionKey) -> bool {
    query.target().is_none_or(|target| target == &key.target) && projection_matches(query, key)
}

/// Whether one exact query projection names one key without target filtering.
fn projection_matches(query: &FunctionQuery, key: &FunctionKey) -> bool {
    query.projection() == key.qualified()
}

/// Builds the typed refusal for an exact query with no target-filtered match.
fn missing_query(
    functions: &BTreeMap<FunctionKey, Vec<IndexedFunction>>,
    query: &FunctionQuery,
) -> Error {
    let candidates = query.target().map_or_else(Vec::new, |_target| {
        functions
            .keys()
            .filter(|key| projection_matches(query, key))
            .map(qualified)
            .collect()
    });
    if candidates.is_empty() {
        Error::MissingQuery {
            query: query.original().to_owned(),
        }
    } else {
        Error::TargetMismatchQuery {
            query: query.original().to_owned(),
            candidates,
        }
    }
}

/// Renders same-identity contenders with only the location that distinguishes
/// them after proven-inactive siblings have been removed.
fn located_candidates(candidates: &[&IndexedFunction]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut rendered = Vec::new();
    for candidate in candidates {
        let label = format!(
            "{} [{}:{}]",
            qualified(&candidate.id.key),
            candidate.id.file,
            candidate.id.span
        );
        if seen.insert(label.clone()) {
            rendered.push(label);
        }
    }
    rendered
}

/// The fully target-qualified query projection of one canonical function.
fn qualified(key: &FunctionKey) -> String {
    format!(
        "{}/{}:{}/{}",
        key.target.package,
        key.target.kind.name(),
        key.target.name,
        key.qualified()
    )
}

/// Attaches one later refusal to the exact current source it rejected.
fn projected<Value>(
    acquisition: &AcquiredSource,
    result: Result<Value, Error>,
) -> Result<Value, Error> {
    result.map_err(|cause| source_refusal(acquisition, cause))
}

/// Attaches one ordinary refusal to one exact current acquisition.
fn source_refusal(acquisition: &AcquiredSource, cause: Error) -> Error {
    Error::SourceProjection {
        source: Box::new(AcquiredSources::one(acquisition.clone()).refused(cause)),
    }
}

#[cfg(test)]
/// Current inventory examples grouped by the public inventory and resolution
/// contracts.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use super::{CurrentFunctions, Error, inventory};
    use crate::cargo::{Error as CargoError, ModuleIndex, SourceTarget};
    use crate::discover::targets::{Configurations, SourceReadError, Sources};
    use crate::failure::FailureClass;
    use crate::git::blob::AcquiredSourceCalls;
    use crate::model::function::{
        CargoTarget, ExplicitInputs, PackageName, TargetKind, TargetName,
    };
    use crate::model::repository::RepositoryPath;
    use crate::model::selection::FunctionQueries;
    use crate::source::config::Configuration;
    use alloc::collections::BTreeMap;
    use core::error::Error as _;

    /// One source seam with independently replaceable current bytes.
    #[derive(Debug, Clone, Default)]
    pub(super) struct Fixed {
        /// Current source text by canonical path.
        current: BTreeMap<String, String>,
        /// One injected source-boundary refusal.
        failure: Option<SourceReadError>,
    }

    #[expect(
        clippy::missing_trait_methods,
        reason = "current inventory never reads the historical adapter"
    )]
    impl Sources for Fixed {
        fn before(&self, _path: &RepositoryPath) -> Result<Option<String>, SourceReadError> {
            Ok(None)
        }

        fn after(&self, path: &RepositoryPath) -> Result<Option<String>, SourceReadError> {
            self.failure
                .clone()
                .map_or_else(|| Ok(self.current.get(&path.to_string()).cloned()), Err)
        }
    }

    /// One exact Cargo source target.
    pub(super) fn source(package: &str, name: &str, kind: TargetKind, root: &str) -> SourceTarget {
        SourceTarget {
            target: CargoTarget {
                package: PackageName::parse(package).expect("the package must parse"),
                name: TargetName::parse(name).expect("the target must parse"),
                kind,
            },
            root: path(root),
        }
    }

    /// One canonical repository path.
    fn path(text: &str) -> RepositoryPath {
        RepositoryPath::parse(text).expect("the path must parse")
    }

    /// One active fixture configuration with no enabled package features.
    pub(super) fn configuration() -> Configuration {
        Configuration::new(&["unix"], &[], &[]).expect("the configuration must build")
    }

    /// Builds one current graph, source seam, and configuration table.
    pub(super) fn fixture(
        targets: Vec<SourceTarget>,
        files: &[(&str, &str)],
    ) -> (ModuleIndex, Fixed, Configurations) {
        let current = files
            .iter()
            .map(|(file, text)| ((*file).to_owned(), (*text).to_owned()))
            .collect::<BTreeMap<_, _>>();
        let effective = configuration();
        let read = |file: &RepositoryPath| current.get(&file.to_string()).cloned();
        let configured = |_package: &PackageName| Some(&effective);
        let index = ModuleIndex::from_current_sources(targets, &read, &configured)
            .expect("the current graph must resolve");
        let packages = index
            .targets()
            .map(|target| (target.target.package.clone(), effective.clone()))
            .collect();
        (
            index,
            Fixed {
                current,
                failure: None,
            },
            Configurations::new(packages),
        )
    }

    /// Inventories one library-root fixture.
    fn library(text: &str) -> CurrentFunctions {
        let (index, sources, configurations) = fixture(
            vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
            &[("src/lib.rs", text)],
        );
        inventory(&index, &sources, &configurations).expect("the current functions must inventory")
    }

    /// Parses one non-empty exact query set.
    pub(super) fn queries(texts: &[&str]) -> FunctionQueries {
        FunctionQueries::parse(
            &texts
                .iter()
                .map(|text| (*text).to_owned())
                .collect::<Vec<_>>(),
        )
        .expect("the queries must parse")
    }

    mod inventory_contract {
        use super::*;

        #[test]
        fn inventories_active_and_inactive_supported_functions() {
            let current =
                library("pub fn active() {}\n#[cfg(feature = \"extra\")] pub fn inactive() {}\n");
            let functions = current
                .module_functions()
                .into_iter()
                .map(|(key, visibility, inputs)| (key.qualified(), visibility.name(), inputs))
                .collect::<Vec<_>>();

            assert_eq!(
                functions,
                [
                    ("active".to_owned(), "public", ExplicitInputs::None),
                    ("inactive".to_owned(), "public", ExplicitInputs::None),
                ]
            );
        }

        #[test]
        fn retains_a_malformed_current_source_acquisition() {
            let (index, mut sources, configurations) = fixture(
                vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                &[("src/lib.rs", "pub fn value() {}")],
            );
            sources
                .current
                .insert("src/lib.rs".to_owned(), "fn {".to_owned());

            let error = inventory(&index, &sources, &configurations)
                .expect_err("the malformed current source must refuse");
            assert_eq!(error.class(), FailureClass::Discovery);
            assert!(!error.to_string().is_empty());
            assert!(error.source().is_some());
            let projection = error
                .into_source_projection()
                .expect("the refusal must retain its current acquisition");
            let acquisition = projection
                .acquisitions()
                .as_single()
                .expect("one current source was rejected");

            assert_eq!(acquisition.path(), &path("src/lib.rs"));
            assert_eq!(acquisition.text(), Some("fn {"));
            assert!(matches!(
                acquisition.calls(),
                AcquiredSourceCalls::Unobserved
            ));
            assert!(matches!(projection.cause(), Error::Spans { .. }));
            assert_eq!(projection.cause().class(), FailureClass::Discovery);
            assert!(!projection.cause().to_string().is_empty());
            assert!(projection.cause().source().is_some());
        }

        #[test]
        fn retains_a_proven_absent_current_source() {
            let (index, mut sources, configurations) = fixture(
                vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                &[("src/lib.rs", "pub fn value() {}")],
            );
            sources.current.clear();

            let error = inventory(&index, &sources, &configurations)
                .expect_err("a claimed absent current source must refuse");
            let projection = error
                .into_source_projection()
                .expect("the proven absence must remain attached");

            assert!(matches!(
                projection.cause(),
                Error::MissingSource { path: missing } if missing == &path("src/lib.rs")
            ));
            assert_eq!(
                projection.cause().to_string(),
                "claimed current source src/lib.rs is absent"
            );
            assert_eq!(projection.cause().class(), FailureClass::Discovery);
            assert!(projection.cause().source().is_none());
        }

        #[test]
        fn retains_an_ambiguous_current_location() {
            let (index, sources, configurations) = fixture(
                vec![
                    source("alpha", "first", TargetKind::Library, "src/lib.rs"),
                    source("alpha", "second", TargetKind::Library, "src/lib.rs"),
                ],
                &[("src/lib.rs", "pub fn value() {}")],
            );

            let error = inventory(&index, &sources, &configurations)
                .expect_err("an ambiguous current source owner must refuse");
            let projection = error
                .into_source_projection()
                .expect("the location refusal must retain its source");

            assert!(matches!(projection.cause(), Error::Location { .. }));
            assert_eq!(projection.cause().class(), FailureClass::Discovery);
            assert!(projection.cause().to_string().contains("several targets"));
            assert!(projection.cause().source().is_some());
        }

        #[test]
        fn preserves_an_unobserved_location_refusal() {
            let error = Error::Location {
                source: Box::new(CargoError::AmbiguousPath {
                    path: path("src/lib.rs"),
                    candidates: vec!["alpha:lib:first".to_owned()],
                }),
            };

            let ordinary = error
                .clone()
                .into_source_projection()
                .expect_err("an unobserved location remains ordinary");

            assert_eq!(ordinary, error);
            assert_eq!(ordinary.class(), FailureClass::Discovery);
            assert!(ordinary.to_string().contains("several targets"));
            assert!(ordinary.source().is_some());
        }

        #[test]
        fn preserves_a_current_source_boundary_refusal() {
            let (index, mut sources, configurations) = fixture(
                vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                &[("src/lib.rs", "pub fn value() {}")],
            );
            sources.failure = Some(SourceReadError::new("current read refused".to_owned()));

            let error = inventory(&index, &sources, &configurations)
                .expect_err("the source refusal must survive");

            assert!(matches!(error, Error::SourceRead { .. }));
            assert_eq!(error.class(), FailureClass::Tooling);
            assert_eq!(error.to_string(), "current read refused");
            assert!(error.source().is_some());
            assert_eq!(error.clone().into_source_projection(), Err(error));
        }

        #[test]
        fn refuses_a_claim_without_recorded_configuration() {
            let (index, sources, _configurations) = fixture(
                vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                &[("src/lib.rs", "pub fn value() {}")],
            );

            let error = inventory(&index, &sources, &Configurations::new(Vec::new()))
                .expect_err("an unconfigured package must refuse");

            assert!(matches!(
                &error,
                Error::UnconfiguredPackage { package } if package == "alpha"
            ));
            assert_eq!(error.class(), FailureClass::Discovery);
            assert_eq!(
                error.to_string(),
                "package alpha has no recorded build configuration"
            );
            assert!(error.source().is_none());
        }
    }

    mod resolve {
        use super::*;

        #[test]
        fn resolves_one_unique_short_query() {
            let current = library("pub fn value() {}\npub fn other() {}\n");

            let resolved = current
                .resolve(&queries(&["value"]))
                .expect("the unique short query must resolve");
            let mapping = resolved
                .mappings()
                .first()
                .expect("one query must have one mapping");

            assert_eq!(resolved.targets().len(), 1);
            assert_eq!(mapping.query().original(), "value");
            assert_eq!(mapping.target().key().qualified(), "value");
        }

        #[test]
        fn a_full_query_disambiguates_equal_short_projections() {
            let targets = vec![
                source("alpha", "alpha", TargetKind::Library, "src/lib.rs"),
                source("alpha", "tool", TargetKind::Binary, "src/main.rs"),
            ];
            let (index, sources, configurations) = fixture(
                targets,
                &[
                    ("src/lib.rs", "pub fn run() {}"),
                    ("src/main.rs", "pub fn run() {}"),
                ],
            );
            let current = inventory(&index, &sources, &configurations)
                .expect("both current targets must inventory");

            let resolved = current
                .resolve(&queries(&["alpha/bin:tool/run"]))
                .expect("the target-qualified query must resolve");
            let target = resolved
                .targets()
                .targets()
                .next()
                .expect("one binary target must remain");

            assert_eq!(target.key().target.kind, TargetKind::Binary);
            assert_eq!(target.key().target.name.text(), "tool");
        }

        #[test]
        fn selects_the_only_active_same_key_definition() {
            let source_text = "#[cfg(feature = \"extra\")]\npub fn value() {}\n\
                               #[cfg(not(feature = \"extra\"))]\npub fn value() {}\n";
            let current = library(source_text);
            let expected_start = u32::try_from(
                source_text
                    .find("#[cfg(not(feature")
                    .expect("the active declaration must exist"),
            )
            .expect("the fixture span must fit");

            let resolved = current.resolve(&queries(&["value"]));
            let selected_start = resolved.map(|functions| {
                functions
                    .targets()
                    .targets()
                    .next()
                    .expect("one active definition must remain")
                    .id()
                    .span
                    .start()
            });

            assert_eq!(selected_start, Ok(expected_start));
        }

        #[test]
        fn refuses_an_active_definition_beside_unsupported_activity() {
            let source_text = "#[cfg(unix)] pub fn value() {}\n\
                               #[cfg(has_custom)] pub fn value() {}\n";
            let current = library(source_text);
            let first_end = source_text
                .find('\n')
                .expect("the first declaration must end");
            let second_start = first_end + 1;
            let second_end = source_text.len() - 1;

            let error = current
                .resolve(&queries(&["value"]))
                .expect_err("unsupported activity beside an active twin must refuse");
            let expected = Error::AmbiguousQuery {
                query: "value".to_owned(),
                candidates: vec![
                    format!("alpha/lib:alpha/value [src/lib.rs:0..{first_end}]"),
                    format!("alpha/lib:alpha/value [src/lib.rs:{second_start}..{second_end}]"),
                ],
            };

            assert_eq!(error, expected);
        }

        #[test]
        fn refuses_generic_trait_owner_collisions_with_distinct_locations() {
            let source_text = "pub struct Failure;\n\
                               impl From<u8> for Failure {\n\
                                   fn from(_: u8) -> Self { Self }\n\
                               }\n\
                               impl From<u16> for Failure {\n\
                                   fn from(_: u16) -> Self { Self }\n\
                               }\n";
            let current = library(source_text);
            let first_start = source_text
                .find("fn from(_: u8)")
                .expect("the first method must exist");
            let first_end = first_start + "fn from(_: u8) -> Self { Self }".len();
            let second_start = source_text
                .find("fn from(_: u16)")
                .expect("the second method must exist");
            let second_end = second_start + "fn from(_: u16) -> Self { Self }".len();

            let error = current
                .resolve(&queries(&["<From for Failure>::from"]))
                .expect_err("generic trait-owner collisions must remain ambiguous");
            let expected = Error::AmbiguousQuery {
                query: "<From for Failure>::from".to_owned(),
                candidates: vec![
                    format!(
                        "alpha/lib:alpha/<From for Failure>::from \
                         [src/lib.rs:{first_start}..{first_end}]"
                    ),
                    format!(
                        "alpha/lib:alpha/<From for Failure>::from \
                         [src/lib.rs:{second_start}..{second_end}]"
                    ),
                ],
            };

            assert_eq!(error, expected);
        }

        #[test]
        fn deduplicates_byte_identical_ambiguity_locations() {
            let mut current = library("pub fn value() {}\n");
            let (key, duplicate) = current
                .functions
                .iter()
                .next()
                .and_then(|(key, definitions)| {
                    definitions
                        .first()
                        .map(|definition| (key.clone(), definition.clone()))
                })
                .expect("one current definition must exist");
            current
                .functions
                .get_mut(&key)
                .expect("the identity group must exist")
                .push(duplicate.clone());

            let error = current
                .resolve(&queries(&["value"]))
                .expect_err("byte-identical definitions must remain ambiguous");
            let expected = Error::AmbiguousQuery {
                query: "value".to_owned(),
                candidates: vec![format!(
                    "alpha/lib:alpha/value [{}:{}]",
                    duplicate.id.file, duplicate.id.span
                )],
            };

            assert_eq!(error, expected);
        }

        #[test]
        fn refuses_an_empty_internal_identity_group() {
            let mut current = library("pub fn value() {}\n");
            let key = current
                .functions
                .keys()
                .next()
                .expect("one current identity must exist")
                .clone();
            current.functions.insert(key, Vec::new());

            let error = current
                .resolve(&queries(&["value"]))
                .expect_err("an empty identity group must refuse");

            assert_eq!(
                error,
                Error::MissingQuery {
                    query: "value".to_owned()
                }
            );
        }

        #[test]
        fn refuses_an_ambiguous_short_query_with_exact_candidates() {
            let (index, sources, configurations) = fixture(
                vec![
                    source("alpha", "alpha", TargetKind::Library, "src/lib.rs"),
                    source("alpha", "tool", TargetKind::Binary, "src/main.rs"),
                ],
                &[
                    ("src/lib.rs", "pub fn run() {}"),
                    ("src/main.rs", "pub fn run() {}"),
                ],
            );
            let current = inventory(&index, &sources, &configurations)
                .expect("both current targets must inventory");

            let error = current
                .resolve(&queries(&["run"]))
                .expect_err("the short query must remain ambiguous");

            assert!(matches!(
                &error,
                Error::AmbiguousQuery { query, candidates }
                    if query == "run"
                        && candidates == &[
                            "alpha/lib:alpha/run".to_owned(),
                            "alpha/bin:tool/run".to_owned(),
                        ]
            ));
            assert!(error.to_string().contains("alpha/lib:alpha/run"));
            assert_eq!(error.class(), FailureClass::Discovery);
            assert!(error.source().is_none());
        }

        #[test]
        fn refuses_a_target_mismatch_with_every_qualified_correction() {
            let (index, sources, configurations) = fixture(
                vec![
                    source("alpha", "alpha", TargetKind::Library, "src/lib.rs"),
                    source("alpha", "tool", TargetKind::Binary, "src/main.rs"),
                ],
                &[
                    ("src/lib.rs", "pub fn run() {}"),
                    ("src/main.rs", "pub fn run() {}"),
                ],
            );
            let current = inventory(&index, &sources, &configurations)
                .expect("both correction candidates must inventory");

            let error = current
                .resolve(&queries(&["alpha/bin:missing/run"]))
                .expect_err("a mismatched exact Cargo target must refuse");
            let expected = Error::TargetMismatchQuery {
                query: "alpha/bin:missing/run".to_owned(),
                candidates: vec![
                    "alpha/lib:alpha/run".to_owned(),
                    "alpha/bin:tool/run".to_owned(),
                ],
            };

            assert_eq!(error, expected);
            assert_eq!(error.class(), FailureClass::Discovery);
            assert_eq!(
                error.to_string(),
                "function query \"alpha/bin:missing/run\" names no function in that Cargo \
                 target; canonical candidates: alpha/lib:alpha/run, alpha/bin:tool/run"
            );
            assert!(error.source().is_none());
            assert_eq!(error.clone().into_source_projection(), Err(error));
        }

        #[test]
        fn refuses_a_missing_exact_query() {
            let error = library("pub fn value() {}")
                .resolve(&queries(&["missing"]))
                .expect_err("a missing exact query must refuse");

            assert!(matches!(
                &error,
                Error::MissingQuery { query } if query == "missing"
            ));
            assert!(error.to_string().contains("no supported current match"));
        }

        #[test]
        fn refuses_an_inactive_exact_query() {
            let error =
                library("#[cfg(feature = \"extra\")] pub fn disabled() {}\npub fn active() {}\n")
                    .resolve(&queries(&["disabled"]))
                    .expect_err("an inactive exact query must refuse");

            assert!(matches!(
                &error,
                Error::UnavailableQuery { query, function, .. }
                    if query == "disabled" && function == "alpha/lib:alpha/disabled"
            ));
            assert!(error.to_string().contains("inactive"));
            assert_eq!(error.class(), FailureClass::Discovery);
            assert!(error.source().is_none());
        }

        #[test]
        fn deduplicates_two_queries_that_name_one_target() {
            let resolved = library("pub fn value() {}")
                .resolve(&queries(&["value", "alpha/lib:alpha/value"]))
                .expect("both projections name one current function");

            assert_eq!(resolved.targets().len(), 1);
            assert_eq!(resolved.mappings().len(), 2);
        }
    }
}

#[cfg(test)]
/// Generated exact-query witnesses for the current catalog.
#[expect(
    clippy::expect_used,
    reason = "property fixtures use fixed values that must remain valid"
)]
mod proptests {
    use super::tests::{configuration, fixture, queries, source};
    use super::{Error, inventory};
    use crate::discover::targets::Configurations;
    use crate::model::function::{PackageName, TargetKind};
    use crate::source::config::Configuration;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn every_generated_unique_exact_query_resolves(
            name in "[a-z][a-z0-9_]{0,15}",
        ) {
            let source_text = format!("pub fn {name}() {{}}\n");
            let (index, sources, configurations) = fixture(
                vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                &[("src/lib.rs", &source_text)],
            );
            let current = inventory(&index, &sources, &configurations)
                .expect("the generated current function must inventory");

            let resolved = current.resolve(&queries(&[&name]));

            prop_assert_eq!(
                resolved.map(|found| {
                    found
                        .targets()
                        .targets()
                        .map(|target| target.key().qualified())
                        .collect::<Vec<_>>()
                }),
                Ok(vec![name]),
            );
        }

        #[test]
        fn every_generated_missing_query_refuses(
            present in "[a-m][a-z0-9_]{0,15}",
            missing in "[n-z][a-z0-9_]{0,15}",
        ) {
            let source_text = format!("pub fn {present}() {{}}\n");
            let (index, sources, configurations) = fixture(
                vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                &[("src/lib.rs", &source_text)],
            );
            let current = inventory(&index, &sources, &configurations)
                .expect("the generated current function must inventory");

            let error = current
                .resolve(&queries(&[&missing]))
                .expect_err("the disjoint generated query must refuse");

            prop_assert_eq!(error, Error::MissingQuery { query: missing });
        }

        #[test]
        fn current_only_graphs_keep_the_generated_configuration(
            enabled in any::<bool>(),
        ) {
            let feature = enabled.then_some("extra").into_iter().collect::<Vec<_>>();
            let configured = Configurations::new(vec![(
                PackageName::parse("alpha")
                    .expect("the package must parse"),
                Configuration::new(&["unix"], &[], &feature)
                    .expect("the configuration must build"),
            )]);
            let _baseline = configuration();
            let source_text = "#[cfg(feature = \"extra\")] pub fn gated() {}\n";
            let (index, sources, _default) = fixture(
                vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                &[("src/lib.rs", source_text)],
            );
            let current = inventory(&index, &sources, &configured)
                .expect("the generated current source must inventory");

            let result = current.resolve(&queries(&["gated"]));

            prop_assert_eq!(result.is_ok(), enabled);
        }
    }
}
