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
use crate::discover::targets::{Configurations, Discovery, SourceReadError, Sources};
use crate::failure::FailureClass;
use crate::git::blob::{AcquiredSource, AcquiredSources, SourceProjectionFailure};
use crate::model::function::{
    CargoTarget, CfgActivity, ExplicitInputs, FunctionKey, PredicateEvidence, TargetFunction,
    TargetSet, Visibility,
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
    /// Exhaustive selection found a parser-confirmed function outside the
    /// supported identity model.
    UnsupportedFunction {
        /// The Cargo target containing the function.
        target: Box<CargoTarget>,
        /// The source file containing the function.
        file: RepositoryPath,
        /// The first byte of the function-owned span.
        start: usize,
        /// The byte after the function-owned span.
        end: usize,
        /// The exact parser-origin projection refusal.
        detail: String,
    },
    /// Exhaustive selection found a function whose activity is undecidable.
    UnsupportedActivity {
        /// The fully qualified current function.
        function: String,
        /// The predicate the current evaluator cannot decide.
        predicate: String,
    },
    /// Exhaustive selection found several active definitions of one identity.
    AmbiguousCurrentFunction {
        /// The fully qualified current function.
        function: String,
        /// Every active source contender in canonical presentation order.
        candidates: Vec<String>,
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
            | Self::UnavailableQuery { .. }
            | Self::UnsupportedFunction { .. }
            | Self::UnsupportedActivity { .. }
            | Self::AmbiguousCurrentFunction { .. } => FailureClass::Discovery,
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
            | Self::UnavailableQuery { .. }
            | Self::UnsupportedFunction { .. }
            | Self::UnsupportedActivity { .. }
            | Self::AmbiguousCurrentFunction { .. }) => Err(ordinary),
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
            Self::UnsupportedFunction {
                target,
                file,
                start,
                end,
                detail,
            } => write!(
                f,
                "all-functions selection found an unsupported production function in {target} at {file} bytes {start}..{end}: {detail}"
            ),
            Self::UnsupportedActivity {
                function,
                predicate,
            } => write!(
                f,
                "all-functions selection cannot decide whether {function} is active: {predicate}"
            ),
            Self::AmbiguousCurrentFunction {
                function,
                candidates,
            } => write!(
                f,
                "all-functions selection found several active definitions of {function}: {}",
                candidates.join(", ")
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
            | Self::UnavailableQuery { .. }
            | Self::UnsupportedFunction { .. }
            | Self::UnsupportedActivity { .. }
            | Self::AmbiguousCurrentFunction { .. } => None,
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
    /// Parser-confirmed functions whose exact identities are unsupported.
    unsupported: Vec<UnsupportedCurrentFunction>,
}

/// One parser-confirmed production function outside the exact identity model.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnsupportedCurrentFunction {
    /// The Cargo target containing the unsupported projection.
    target: CargoTarget,
    /// The source file containing the unsupported projection.
    file: RepositoryPath,
    /// The first byte of the parser-owned span.
    start: usize,
    /// The byte after the parser-owned span.
    end: usize,
    /// The exact parser-origin projection refusal.
    detail: String,
}

/// One inactive definition explicitly excluded from exhaustive selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExcludedFunction {
    /// The exact parser-confirmed definition.
    pub function: IndexedFunction,
    /// The exact inactive configuration predicate.
    pub predicate: PredicateEvidence,
}

impl ExcludedFunction {
    /// Constructs one exact exclusion for evidence boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn for_test(function: IndexedFunction, predicate: PredicateEvidence) -> Self {
        Self {
            function,
            predicate,
        }
    }
}

/// Every selected and explicitly excluded current production function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AllFunctionSelection {
    /// The selected functions in the ordinary discovery carrier.
    pub discovery: Discovery,
    /// Every active selected function in canonical order.
    pub selected: Vec<TargetFunction>,
    /// Every exact excluded definition in canonical order.
    pub excluded: Vec<ExcludedFunction>,
}

impl AllFunctionSelection {
    /// Constructs exhaustive selection evidence input in owner-boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn for_test(
        discovery: Discovery,
        selected: Vec<TargetFunction>,
        excluded: Vec<ExcludedFunction>,
    ) -> Self {
        Self {
            discovery,
            selected,
            excluded,
        }
    }
}

impl CurrentFunctions {
    /// Selects every active supported function and accounts for every inactive
    /// definition.
    ///
    /// # Errors
    ///
    /// Refuses unsupported identities, undecidable activity, or multiple
    /// active definitions of one canonical identity.
    pub(crate) fn select_all(&self) -> Result<AllFunctionSelection, Error> {
        if let Some(function) = self.unsupported.first() {
            return Err(Error::UnsupportedFunction {
                target: Box::new(function.target.clone()),
                file: function.file.clone(),
                start: function.start,
                end: function.end,
                detail: function.detail.clone(),
            });
        }
        let mut selected = BTreeMap::new();
        let mut excluded = Vec::new();
        for (key, definitions) in &self.functions {
            let mut active = Vec::new();
            for definition in definitions {
                match &definition.activity {
                    CfgActivity::Active => active.push(definition),
                    CfgActivity::Inactive { predicate } => excluded.push(ExcludedFunction {
                        function: definition.clone(),
                        predicate: predicate.clone(),
                    }),
                    CfgActivity::Unsupported { predicate } => {
                        return Err(Error::UnsupportedActivity {
                            function: qualified(key),
                            predicate: predicate.to_string(),
                        });
                    }
                }
            }
            let definition = match active.as_slice() {
                [] => continue,
                [definition] => *definition,
                several => {
                    return Err(Error::AmbiguousCurrentFunction {
                        function: qualified(key),
                        candidates: located_candidates(several),
                    });
                }
            };
            let target = definition
                .target()
                .map_err(|_source| Error::UnavailableQuery {
                    query: qualified(key),
                    function: qualified(key),
                    activity: definition.activity.clone(),
                })?;
            selected.insert(key.clone(), target);
        }
        excluded.sort_by(|left, right| {
            let first = &left.function;
            let second = &right.function;
            first
                .id
                .key
                .cmp(&second.id.key)
                .then_with(|| first.id.file.cmp(&second.id.file))
                .then_with(|| first.id.span.cmp(&second.id.span))
        });
        let targets = TargetSet::from_keyed(selected);
        let discovery = Discovery::from_current(targets.clone(), self.module_functions());
        Ok(AllFunctionSelection {
            selected: targets.targets().cloned().collect(),
            discovery,
            excluded,
        })
    }

    /// Every proven-active current function required by later contract mapping.
    #[inline]
    #[must_use]
    pub fn module_functions(&self) -> Vec<(FunctionKey, Visibility, ExplicitInputs)> {
        self.functions
            .values()
            .flatten()
            .filter(|function| matches!(function.activity, CfgActivity::Active))
            .map(|function| {
                (
                    function.id.key.clone(),
                    function.visibility,
                    function.explicit_inputs,
                )
            })
            .collect()
    }

    /// Every proven-active current function in a selected target's source module.
    fn selected_module_functions(
        &self,
        targets: &TargetSet,
    ) -> Vec<(FunctionKey, Visibility, ExplicitInputs)> {
        let modules = targets
            .targets()
            .map(|target| {
                (
                    target.key().target.clone(),
                    target.key().module_path.clone(),
                )
            })
            .collect::<BTreeSet<_>>();
        self.module_functions()
            .into_iter()
            .filter(|(key, _visibility, _inputs)| {
                modules.contains(&(key.target.clone(), key.module_path.clone()))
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
            let target = candidate
                .target()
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

/// The result of composing one resolved query with an optional Git change.
#[expect(
    clippy::exhaustive_enums,
    reason = "a valid resolved query is either selected or outside the requested change"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FunctionDisposition {
    /// The exact current function belongs to the final target set.
    Selected,
    /// The exact current function lies outside the requested Git change.
    OutsideChange,
}

impl FunctionDisposition {
    /// The stable disposition name used in selection evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Selected => "selected",
            Self::OutsideChange => "outside-change",
        }
    }
}

/// One resolved query together with its final selection disposition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionSelectionEntry {
    /// The exact current-function resolution.
    resolved: ResolvedFunction,
    /// Whether optional change intersection retained it.
    disposition: FunctionDisposition,
}

impl FunctionSelectionEntry {
    /// The validated caller projection.
    #[inline]
    #[must_use]
    pub const fn query(&self) -> &FunctionQuery {
        self.resolved.query()
    }

    /// The exact active current function it names.
    #[inline]
    #[must_use]
    pub const fn target(&self) -> &TargetFunction {
        self.resolved.target()
    }

    /// Whether optional change intersection retained the function.
    #[inline]
    #[must_use]
    pub const fn disposition(&self) -> FunctionDisposition {
        self.disposition
    }
}

/// Final function targets plus every caller query's explicit disposition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionSelection {
    /// The discovery surface later planning consumes.
    discovery: Discovery,
    /// Every distinct query and its final disposition in query order.
    entries: Vec<FunctionSelectionEntry>,
}

impl FunctionSelection {
    /// Constructs exact selection evidence input in owner-boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn for_test(
        discovery: Discovery,
        entries: Vec<(FunctionQuery, TargetFunction, FunctionDisposition)>,
    ) -> Self {
        Self {
            discovery,
            entries: entries
                .into_iter()
                .map(|(query, target, disposition)| FunctionSelectionEntry {
                    resolved: ResolvedFunction { query, target },
                    disposition,
                })
                .collect(),
        }
    }

    /// The exact discovery surface later planning consumes.
    #[inline]
    #[must_use]
    pub const fn discovery(&self) -> &Discovery {
        &self.discovery
    }

    /// Every distinct caller query and its final disposition.
    #[inline]
    #[must_use]
    pub fn entries(&self) -> &[FunctionSelectionEntry] {
        &self.entries
    }
}

/// Builds function-only discovery from exact active current resolutions.
#[inline]
#[must_use]
pub fn select_current(
    current: &CurrentFunctions,
    resolved: ResolvedFunctions,
) -> FunctionSelection {
    let discovery = Discovery::from_current(
        resolved.targets.clone(),
        current.selected_module_functions(&resolved.targets),
    );
    FunctionSelection {
        discovery,
        entries: resolved
            .mappings
            .into_iter()
            .map(|mapping| FunctionSelectionEntry {
                resolved: mapping,
                disposition: FunctionDisposition::Selected,
            })
            .collect(),
    }
}

/// Intersects exact active current resolutions with Git-changed targets.
#[inline]
#[must_use]
pub fn intersect_changed(changed: &Discovery, resolved: ResolvedFunctions) -> FunctionSelection {
    let selected = TargetSet::from_keyed(
        resolved
            .targets
            .targets()
            .filter(|target| changed.targets().contains(target.key()))
            .map(|target| (target.key().clone(), target.clone()))
            .collect(),
    );
    let discovery = changed.retain_targets(&selected);
    FunctionSelection {
        discovery,
        entries: resolved
            .mappings
            .into_iter()
            .map(|mapping| {
                let disposition = if selected.contains(mapping.target().key()) {
                    FunctionDisposition::Selected
                } else {
                    FunctionDisposition::OutsideChange
                };
                FunctionSelectionEntry {
                    resolved: mapping,
                    disposition,
                }
            })
            .collect(),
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
    let mut unsupported = Vec::new();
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
        for function in parsed.unsupported_functions() {
            unsupported.push(UnsupportedCurrentFunction {
                target: parsed.location().target.clone(),
                file: parsed.file().clone(),
                start: function.span.start,
                end: function.span.end,
                detail: function.description.clone(),
            });
        }
    }
    unsupported.sort_by(|first, second| {
        first
            .target
            .cmp(&second.target)
            .then_with(|| first.file.cmp(&second.file))
            .then_with(|| first.start.cmp(&second.start))
    });
    Ok(CurrentFunctions {
        functions,
        unsupported,
    })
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
    use crate::discover::spans::Error as SpansError;
    use crate::discover::targets::{Configurations, SourceReadError, Sources};
    use crate::failure::FailureClass;
    use crate::git::blob::{AcquiredSource, AcquiredSourceCalls};
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, PackageName, PredicateEvidence, TargetFunction,
        TargetKind, TargetName,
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

    /// Builds a binary entrypoint through parsing, inventory, and exhaustive
    /// selection rather than manufacturing parser authority in a test.
    #[expect(
        clippy::redundant_pub_crate,
        reason = "the crate-visible re-export shares one parser-owned fixture without exposing the test module"
    )]
    pub(crate) fn binary_entrypoint(package: &str, target: &str) -> TargetFunction {
        let (index, sources, configurations) = fixture(
            vec![source(package, target, TargetKind::Binary, "src/main.rs")],
            &[("src/main.rs", "fn main() {}")],
        );
        let current = inventory(&index, &sources, &configurations)
            .expect("the binary entrypoint must inventory");
        current
            .select_all()
            .expect("the parser-confirmed binary entrypoint must select")
            .selected
            .into_iter()
            .next()
            .expect("one binary entrypoint must be selected")
    }

    /// Parses one non-empty exact query set.
    pub(super) fn queries(texts: &[&str]) -> FunctionQueries {
        FunctionQueries::parse_queries(
            &texts
                .iter()
                .map(|text| (*text).to_owned())
                .collect::<Vec<_>>(),
        )
        .expect("the queries must parse")
    }

    /// One ordinary source-boundary refusal.
    fn source_read_refusal(detail: &str) -> Error {
        Error::SourceRead {
            source: SourceReadError::new(detail.to_owned()),
        }
    }

    /// One later refusal attached to a successful current-source acquisition.
    fn source_projection_refusal(cause: Error) -> Error {
        let acquisition =
            AcquiredSource::unobserved(path("src/lib.rs"), Some("pub fn value() {}".to_owned()));
        Error::SourceProjection {
            source: Box::new(acquisition.refused(cause)),
        }
    }

    /// One ordinary Cargo-location refusal.
    fn location_refusal() -> Error {
        Error::Location {
            source: Box::new(CargoError::AmbiguousPath {
                path: path("src/lib.rs"),
                candidates: vec!["alpha:lib:first".to_owned()],
            }),
        }
    }

    /// One ordinary supported-span refusal.
    fn spans_refusal() -> Error {
        Error::Spans {
            source: SpansError::Span {
                file: path("src/lib.rs"),
                span: 1..2,
            },
        }
    }

    /// Every current-discovery leaf refusal with no nested error source.
    fn leaf_refusals() -> Vec<Error> {
        let inactive = PredicateEvidence::new("feature = \"extra\"")
            .expect("the predicate evidence must build");
        vec![
            Error::MissingSource {
                path: path("src/missing.rs"),
            },
            Error::UnconfiguredPackage {
                package: "alpha".to_owned(),
            },
            Error::MissingQuery {
                query: "missing".to_owned(),
            },
            Error::TargetMismatchQuery {
                query: "alpha/bin:missing/run".to_owned(),
                candidates: vec!["alpha/lib:alpha/run".to_owned()],
            },
            Error::AmbiguousQuery {
                query: "run".to_owned(),
                candidates: vec![
                    "alpha/lib:alpha/run".to_owned(),
                    "alpha/bin:tool/run".to_owned(),
                ],
            },
            Error::UnavailableQuery {
                query: "disabled".to_owned(),
                function: "alpha/lib:alpha/disabled".to_owned(),
                activity: CfgActivity::Inactive {
                    predicate: inactive,
                },
            },
        ]
    }

    mod error {
        mod class {
            use super::super::*;

            #[test]
            fn classifies_each_refusal_source() {
                let mut errors = vec![
                    source_read_refusal("read refused"),
                    source_projection_refusal(Error::MissingSource {
                        path: path("src/lib.rs"),
                    }),
                    location_refusal(),
                    spans_refusal(),
                ];
                errors.extend(leaf_refusals());

                let classes = errors.iter().map(Error::class).collect::<Vec<_>>();

                assert_eq!(
                    classes,
                    [
                        FailureClass::Tooling,
                        FailureClass::Discovery,
                        FailureClass::Discovery,
                        FailureClass::Discovery,
                        FailureClass::Discovery,
                        FailureClass::Discovery,
                        FailureClass::Discovery,
                        FailureClass::Discovery,
                        FailureClass::Discovery,
                        FailureClass::Discovery,
                    ]
                );
            }
        }

        mod into_source_projection {
            use super::super::*;

            #[test]
            fn separates_a_direct_current_projection() {
                let acquisition = AcquiredSource::unobserved(
                    path("src/lib.rs"),
                    Some("pub fn value() {}".to_owned()),
                );
                let projection = acquisition.refused(Error::MissingSource {
                    path: path("src/missing.rs"),
                });
                let error = Error::SourceProjection {
                    source: Box::new(projection.clone()),
                };

                let result = error.into_source_projection();

                assert_eq!(result, Ok(projection));
            }

            #[test]
            fn lifts_a_nested_cargo_projection() {
                let acquisition = AcquiredSource::unobserved(
                    path("src/lib.rs"),
                    Some("pub fn value() {}".to_owned()),
                );
                let cause = CargoError::ModuleGraph {
                    target: "alpha:lib:alpha".to_owned(),
                    detail: "module refused".to_owned(),
                };
                let error = Error::Location {
                    source: Box::new(CargoError::SourceProjection {
                        source: Box::new(acquisition.clone().refused(cause.clone())),
                    }),
                };
                let expected = acquisition.refused(Error::Location {
                    source: Box::new(cause),
                });

                let result = error.into_source_projection();

                assert_eq!(result, Ok(expected));
            }

            #[test]
            fn preserves_an_ordinary_location_refusal() {
                let error = location_refusal();

                let result = error.clone().into_source_projection();

                assert_eq!(result, Err(error));
            }

            #[test]
            fn preserves_every_ordinary_non_location_refusal() {
                let mut errors = vec![source_read_refusal("read refused"), spans_refusal()];
                errors.extend(leaf_refusals());

                let results = errors
                    .iter()
                    .cloned()
                    .map(Error::into_source_projection)
                    .collect::<Vec<_>>();
                let expected = errors.into_iter().map(Err).collect::<Vec<_>>();

                assert_eq!(results, expected);
            }
        }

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

                    #[test]
                    fn returns_each_nested_cause_and_no_cause_for_leaf_refusals() {
                        let mut errors = vec![
                            source_read_refusal("read refused"),
                            source_projection_refusal(Error::MissingSource {
                                path: path("src/projected.rs"),
                            }),
                            location_refusal(),
                            spans_refusal(),
                        ];
                        errors.extend(leaf_refusals());

                        let sources = errors
                            .iter()
                            .map(|error| error.source().map(ToString::to_string))
                            .collect::<Vec<_>>();

                        assert_eq!(
                            sources,
                            [
                                Some("read refused".to_owned()),
                                Some(
                                    "claimed current source src/projected.rs is absent".to_owned()
                                ),
                                Some(
                                    "path src/lib.rs is claimed by several targets: alpha:lib:first"
                                        .to_owned()
                                ),
                                Some(
                                    "src/lib.rs reports the unusable owned span 1..2".to_owned()
                                ),
                                None,
                                None,
                                None,
                                None,
                                None,
                                None,
                            ]
                        );
                    }
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::*;

                    #[test]
                    fn renders_each_refusal_shape_exactly() {
                        let inactive = PredicateEvidence::new("feature = \"extra\"")
                            .expect("the predicate evidence must build");
                        let errors = [
                            source_read_refusal("read refused"),
                            source_projection_refusal(Error::MissingSource {
                                path: path("src/projected.rs"),
                            }),
                            location_refusal(),
                            spans_refusal(),
                            Error::MissingSource {
                                path: path("src/missing.rs"),
                            },
                            Error::UnconfiguredPackage {
                                package: "alpha".to_owned(),
                            },
                            Error::MissingQuery {
                                query: "missing".to_owned(),
                            },
                            Error::TargetMismatchQuery {
                                query: "alpha/bin:missing/run".to_owned(),
                                candidates: vec!["alpha/lib:alpha/run".to_owned()],
                            },
                            Error::AmbiguousQuery {
                                query: "run".to_owned(),
                                candidates: vec![
                                    "alpha/lib:alpha/run".to_owned(),
                                    "alpha/bin:tool/run".to_owned(),
                                ],
                            },
                            Error::UnavailableQuery {
                                query: "disabled".to_owned(),
                                function: "alpha/lib:alpha/disabled".to_owned(),
                                activity: CfgActivity::Inactive {
                                    predicate: inactive,
                                },
                            },
                        ];

                        let rendered = errors.iter().map(ToString::to_string).collect::<Vec<_>>();

                        assert_eq!(
                            rendered,
                            [
                                "read refused",
                                "claimed current source src/projected.rs is absent",
                                "path src/lib.rs is claimed by several targets: alpha:lib:first",
                                "src/lib.rs reports the unusable owned span 1..2",
                                "claimed current source src/missing.rs is absent",
                                "package alpha has no recorded build configuration",
                                "function query \"missing\" has no supported current match",
                                "function query \"alpha/bin:missing/run\" names no function in that Cargo \
                     target; canonical candidates: alpha/lib:alpha/run",
                                "function query \"run\" is ambiguous: alpha/lib:alpha/run, \
                     alpha/bin:tool/run",
                                "function query \"disabled\" names alpha/lib:alpha/disabled, which is \
                     inactive",
                            ]
                        );
                    }
                }
            }
        }
    }

    mod inventory_contract {
        use super::*;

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

    mod inventory {
        use super::*;

        #[test]
        fn catalogs_every_parser_confirmed_current_function() {
            let current = library("pub fn public() {}\nfn private() {}\n");
            let functions = current
                .module_functions()
                .into_iter()
                .map(|(key, _, _)| key.qualified())
                .collect::<Vec<_>>();

            assert_eq!(functions, ["private", "public"]);
        }
    }

    mod current_functions {
        mod select_all {
            use super::super::*;
            use crate::model::function::Visibility;

            #[test]
            fn admits_only_the_parser_confirmed_binary_entrypoint() {
                let (index, sources, configurations) = fixture(
                    vec![source("alpha", "alpha", TargetKind::Binary, "src/main.rs")],
                    &[("src/main.rs", "fn main() {}")],
                );
                let current = inventory(&index, &sources, &configurations)
                    .expect("the binary entrypoint must inventory");

                let selection = current
                    .select_all()
                    .expect("the parser-confirmed entrypoint must select");
                let selected = selection
                    .selected
                    .first()
                    .expect("one entrypoint must be selected");

                assert_eq!(selection.selected.len(), 1);
                assert_eq!(selected.key().qualified(), "main");
                assert_eq!(selected.visibility(), Visibility::BinaryEntrypoint);
                assert_eq!(selected.explicit_inputs(), ExplicitInputs::None);
            }

            #[test]
            fn refuses_an_input_bearing_binary_entrypoint() {
                let (index, sources, configurations) = fixture(
                    vec![source("alpha", "alpha", TargetKind::Binary, "src/main.rs")],
                    &[("src/main.rs", "fn main(input: String) { drop(input); }")],
                );
                let current = inventory(&index, &sources, &configurations)
                    .expect("the unsupported entrypoint must inventory explicitly");

                let error = current
                    .select_all()
                    .expect_err("an input-bearing entrypoint must refuse exhaustive selection");

                assert!(matches!(&error, Error::UnsupportedFunction { detail, .. }
                    if detail.contains("accepts an explicit runtime input")));
            }

            #[test]
            fn partitions_active_and_inactive_current_definitions() {
                let current = library("pub fn active() {}\n#[cfg(windows)] fn inactive() {}\n");

                let selection = current
                    .select_all()
                    .expect("the complete supported inventory must select");
                let selected = selection
                    .selected
                    .first()
                    .expect("one active function must be selected");
                let excluded = selection
                    .excluded
                    .first()
                    .expect("one inactive function must be excluded");

                assert_eq!(selection.selected.len(), 1);
                assert_eq!(selected.key().qualified(), "active");
                assert_eq!(selection.excluded.len(), 1);
                assert_eq!(excluded.function.id.key.qualified(), "inactive");
                assert_eq!(excluded.predicate.text(), "#[cfg(windows)]");
            }

            #[test]
            fn refuses_undecidable_activity() {
                let error = library("#[cfg(has_vendored_ssl)] pub fn optional() {}\n")
                    .select_all()
                    .expect_err("undecidable activity must refuse exhaustive selection");

                assert!(matches!(
                    &error,
                    Error::UnsupportedActivity { function, predicate }
                        if function == "alpha/lib:alpha/optional"
                            && predicate == "#[cfg(has_vendored_ssl)]"
                ));
                assert_eq!(
                    error.to_string(),
                    "all-functions selection cannot decide whether alpha/lib:alpha/optional is active: #[cfg(has_vendored_ssl)]"
                );
            }

            #[test]
            fn refuses_multiple_active_definitions_of_one_identity() {
                let error = library("pub fn repeated() {}\npub fn repeated() {}\n")
                    .select_all()
                    .expect_err("one current identity must not have two active definitions");

                assert!(matches!(
                    &error,
                    Error::AmbiguousCurrentFunction { function, candidates }
                        if function == "alpha/lib:alpha/repeated" && candidates.len() == 2
                ));
                assert!(error.to_string().starts_with(
                    "all-functions selection found several active definitions of alpha/lib:alpha/repeated: "
                ));
            }

            #[test]
            fn preserves_an_invalid_active_target_projection() {
                let mut current = library("pub fn value() {}\n");
                let definition = current
                    .functions
                    .values_mut()
                    .next()
                    .and_then(|definitions| definitions.first_mut())
                    .expect("one active definition must exist");
                definition.visibility = Visibility::BinaryEntrypoint;

                let error = current
                    .select_all()
                    .expect_err("an invalid target projection must refuse");

                assert!(matches!(error, Error::UnavailableQuery { .. }));
            }

            #[test]
            fn orders_repeated_inactive_definitions_by_source_span() {
                let current = library(
                    "#[cfg(windows)] fn repeated() {}\n\
                     #[cfg(target_os = \"windows\")] fn repeated() {}\n",
                );

                let selection = current
                    .select_all()
                    .expect("inactive definitions must be accounted for");
                let starts = selection
                    .excluded
                    .iter()
                    .map(|excluded| excluded.function.id.span.start())
                    .collect::<Vec<_>>();

                assert_eq!(starts.len(), 2);
                assert!(
                    starts.first().expect("one first span must exist")
                        < starts.last().expect("one last span must exist")
                );
            }
        }

        mod module_functions {
            use super::super::*;

            #[test]
            fn projects_only_proven_active_cfg_exclusive_definitions() {
                let current = library(
                    "#[cfg(feature = \"extra\")] pub fn value(input: u8) { let _ = input; }\n\
                     #[cfg(not(feature = \"extra\"))] pub fn value() {}\n\
                     #[cfg(custom)] pub fn unknown() {}\n",
                );
                let functions = current
                    .module_functions()
                    .into_iter()
                    .map(|(key, visibility, inputs)| (key.qualified(), visibility.name(), inputs))
                    .collect::<Vec<_>>();

                assert_eq!(
                    functions,
                    [("value".to_owned(), "public", ExplicitInputs::None)]
                );
            }
        }

        mod resolve {
            use super::super::*;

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
            fn resolves_generic_trait_owners_independently() {
                let source_text = "mod process { pub struct Error; }\n\
                               mod selection { pub struct Error; }\n\
                               pub struct Failure;\n\
                               impl From<process::Error> for Failure {\n\
                                   fn from(_: process::Error) -> Self { Self }\n\
                               }\n\
                               impl From<selection::Error> for Failure {\n\
                                   fn from(_: selection::Error) -> Self { Self }\n\
                               }\n";
                let current = library(source_text);
                let query = "<From<process::Error> for Failure>::from";

                let resolved = current
                    .resolve(&queries(&[query]))
                    .expect("the exact generic trait owner must resolve");
                let qualified = resolved
                    .targets()
                    .targets()
                    .map(|target| target.id().key.qualified())
                    .collect::<Vec<_>>();

                assert_eq!(qualified, vec![query]);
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
                let error = library(
                    "#[cfg(feature = \"extra\")] pub fn disabled() {}\npub fn active() {}\n",
                )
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

    mod select_current {
        use super::*;
        use crate::discover::current::select_current;

        #[test]
        fn function_only_selection_keeps_every_resolved_target() {
            let current = library("pub fn alpha() {}\npub fn beta() {}\n");
            let resolved = current
                .resolve(&queries(&["alpha", "beta"]))
                .expect("both exact functions must resolve");

            let selection = select_current(&current, resolved);
            let dispositions = selection
                .entries()
                .iter()
                .map(|entry| {
                    (
                        entry.query().original(),
                        entry.target().key().qualified(),
                        entry.disposition().name(),
                    )
                })
                .collect::<Vec<_>>();

            assert_eq!(selection.discovery().targets().len(), 2);
            assert!(selection.discovery().changes().is_empty());
            assert_eq!(selection.discovery().module_functions().len(), 2);
            assert_eq!(
                dispositions,
                [
                    ("alpha", "alpha".to_owned(), "selected"),
                    ("beta", "beta".to_owned(), "selected"),
                ]
            );
        }
    }

    mod select_all {
        use super::*;

        #[test]
        fn selects_active_public_and_private_functions_and_records_inactive_ones() {
            let current =
                library("pub fn public() {}\nfn private() {}\n#[cfg(windows)] fn disabled() {}\n");

            let all = current
                .select_all()
                .expect("the complete supported inventory must select");
            let selected = all
                .selected
                .iter()
                .map(|target| (target.key().qualified(), target.visibility().name()))
                .collect::<Vec<_>>();
            let excluded = all
                .excluded
                .iter()
                .map(|entry| {
                    let function = &entry.function;
                    let predicate = match &function.activity {
                        CfgActivity::Inactive { predicate } => predicate.text(),
                        CfgActivity::Active | CfgActivity::Unsupported { .. } => "unexpected",
                    };
                    (function.id.key.qualified(), predicate)
                })
                .collect::<Vec<_>>();

            assert_eq!(
                selected,
                [
                    ("private".to_owned(), "private"),
                    ("public".to_owned(), "public"),
                ]
            );
            assert_eq!(excluded, [("disabled".to_owned(), "#[cfg(windows)]")]);
            assert_eq!(all.discovery.targets().len(), 2);
            assert_eq!(all.discovery.module_functions().len(), 2);
        }

        #[test]
        fn refuses_a_parser_confirmed_unsupported_identity() {
            let error = library("pub fn caf\u{e9}() {}\npub fn r\u{e9}sum\u{e9}() {}\n")
                .select_all()
                .expect_err("an unsupported production identity must refuse exhaustive selection");

            assert!(matches!(&error, Error::UnsupportedFunction { .. }));
            assert!(
                error
                    .to_string()
                    .contains("unsupported production function")
            );
        }

        #[test]
        fn selects_functions_outside_default_workspace_members() {
            let (index, sources, configurations) = fixture(
                vec![
                    source("alpha", "alpha", TargetKind::Library, "src/lib.rs"),
                    source("helper", "helper", TargetKind::Library, "helper/src/lib.rs"),
                ],
                &[
                    ("src/lib.rs", "pub fn product() {}"),
                    ("helper/src/lib.rs", "pub fn fixture() {}"),
                ],
            );
            let current = inventory(&index, &sources, &configurations)
                .expect("both workspace members must inventory");

            let all = current
                .select_all()
                .expect("the complete production inventory must select");
            let selected = all
                .selected
                .iter()
                .map(|target| target.key().qualified())
                .collect::<Vec<_>>();

            assert_eq!(selected, ["product", "fixture"]);
            assert_eq!(
                all.selected
                    .get(1)
                    .expect("the helper target must be selected")
                    .key()
                    .target
                    .package
                    .text(),
                "helper"
            );
            assert!(all.excluded.is_empty());
        }
    }

    mod intersect_changed {
        use super::*;
        use crate::discover::current::{FunctionDisposition, intersect_changed};
        use crate::discover::targets::Discovery;

        #[test]
        fn change_intersection_marks_queries_outside_the_range() {
            let current = library("pub fn alpha() {}\npub fn beta() {}\n");
            let changed_target = current
                .resolve(&queries(&["alpha"]))
                .expect("the changed function must resolve");
            let changed = Discovery::from_current(
                changed_target.targets().clone(),
                current.module_functions(),
            );
            let requested = current
                .resolve(&queries(&["alpha", "beta"]))
                .expect("both exact functions must resolve before intersection");

            let selection = intersect_changed(&changed, requested);
            let dispositions = selection
                .entries()
                .iter()
                .map(|entry| (entry.query().original(), entry.disposition()))
                .collect::<Vec<_>>();
            let selected = selection
                .discovery()
                .targets()
                .targets()
                .map(|target| target.key().qualified())
                .collect::<Vec<_>>();

            assert_eq!(selected, ["alpha"]);
            assert_eq!(
                dispositions,
                [
                    ("alpha", FunctionDisposition::Selected),
                    ("beta", FunctionDisposition::OutsideChange),
                ]
            );
            assert_eq!(selection.discovery().module_functions().len(), 2);
        }

        #[test]
        fn disjoint_change_intersection_is_an_explicit_empty_selection() {
            let current = library("pub fn alpha() {}\npub fn beta() {}\n");
            let changed_target = current
                .resolve(&queries(&["alpha"]))
                .expect("the changed function must resolve");
            let changed = Discovery::from_current(
                changed_target.targets().clone(),
                current.module_functions(),
            );
            let requested = current
                .resolve(&queries(&["beta"]))
                .expect("the outside function must resolve before intersection");

            let selection = intersect_changed(&changed, requested);

            assert!(selection.discovery().is_empty());
            assert_eq!(
                selection
                    .entries()
                    .first()
                    .expect("one query must be recorded")
                    .disposition(),
                FunctionDisposition::OutsideChange
            );
            assert_eq!(
                selection
                    .entries()
                    .first()
                    .expect("one query must be recorded")
                    .disposition()
                    .name(),
                "outside-change"
            );
        }
    }
}

#[cfg(test)]
pub(crate) use tests::binary_entrypoint as test_binary_entrypoint;

#[cfg(test)]
/// Generated exact-query witnesses for the current catalog.
#[expect(
    clippy::expect_used,
    reason = "property fixtures use fixed values that must remain valid"
)]
mod proptests {
    use super::tests::{configuration, fixture, queries, source};
    use super::{Error, inventory};
    use crate::cargo::Error as CargoError;
    use crate::discover::spans::Error as SpansError;
    use crate::discover::targets::Configurations;
    use crate::discover::targets::SourceReadError;
    use crate::failure::FailureClass;
    use crate::git::blob::{AcquiredSource, SourceProjectionFailure};
    use crate::model::function::{CfgActivity, PackageName, PredicateEvidence, TargetKind};
    use crate::model::repository::RepositoryPath;
    use crate::source::config::Configuration;
    use proptest::prelude::*;

    /// One independently generated shape from the closed current-error set.
    #[derive(Debug, Clone)]
    enum ErrorShape {
        SourceRead { detail: String },
        SourceProjection { stem: String },
        Location { stem: String, projected: bool },
        Spans { stem: String, start: u16, end: u16 },
        MissingSource { stem: String },
        UnconfiguredPackage { name: String },
        MissingQuery { name: String },
        TargetMismatchQuery { name: String },
        AmbiguousQuery { name: String },
        UnavailableQuery { name: String, unsupported: bool },
    }

    impl ErrorShape {
        /// Materializes the generated raw shape without consulting any error
        /// method under test.
        fn error(&self) -> Error {
            match self {
                Self::SourceRead { detail } => Error::SourceRead {
                    source: SourceReadError::new(detail.clone()),
                },
                Self::SourceProjection { stem } => Error::SourceProjection {
                    source: Box::new(acquisition(stem).refused(Error::MissingSource {
                        path: missing_path(stem),
                    })),
                },
                Self::Location {
                    stem,
                    projected: true,
                } => Error::Location {
                    source: Box::new(CargoError::SourceProjection {
                        source: Box::new(acquisition(stem).refused(cargo_cause(stem))),
                    }),
                },
                Self::Location {
                    stem,
                    projected: false,
                } => Error::Location {
                    source: Box::new(CargoError::AmbiguousPath {
                        path: source_path(stem),
                        candidates: vec![format!("alpha:lib:{stem}")],
                    }),
                },
                Self::Spans { stem, start, end } => Error::Spans {
                    source: SpansError::Span {
                        file: source_path(stem),
                        span: usize::from(*start)..usize::from(*end),
                    },
                },
                Self::MissingSource { stem } => Error::MissingSource {
                    path: source_path(stem),
                },
                Self::UnconfiguredPackage { name } => Error::UnconfiguredPackage {
                    package: name.clone(),
                },
                Self::MissingQuery { name } => Error::MissingQuery {
                    query: name.clone(),
                },
                Self::TargetMismatchQuery { name } => Error::TargetMismatchQuery {
                    query: format!("alpha/bin:missing/{name}"),
                    candidates: vec![format!("alpha/lib:alpha/{name}")],
                },
                Self::AmbiguousQuery { name } => Error::AmbiguousQuery {
                    query: name.clone(),
                    candidates: vec![
                        format!("alpha/lib:alpha/{name}"),
                        format!("alpha/bin:tool/{name}"),
                    ],
                },
                Self::UnavailableQuery { name, unsupported } => Error::UnavailableQuery {
                    query: name.clone(),
                    function: format!("alpha/lib:alpha/{name}"),
                    activity: unavailable_activity(name, *unsupported),
                },
            }
        }

        /// The class required by the independently generated shape.
        const fn expected_class(&self) -> FailureClass {
            match self {
                Self::SourceRead { .. } => FailureClass::Tooling,
                Self::SourceProjection { .. }
                | Self::Location { .. }
                | Self::Spans { .. }
                | Self::MissingSource { .. }
                | Self::UnconfiguredPackage { .. }
                | Self::MissingQuery { .. }
                | Self::TargetMismatchQuery { .. }
                | Self::AmbiguousQuery { .. }
                | Self::UnavailableQuery { .. } => FailureClass::Discovery,
            }
        }

        /// The exact display required by the independently generated shape.
        fn expected_display(&self) -> String {
            match self {
                Self::SourceRead { detail } => detail.clone(),
                Self::SourceProjection { stem } => {
                    format!("claimed current source {} is absent", missing_path(stem))
                }
                Self::Location {
                    stem,
                    projected: true,
                } => format!(
                    "target alpha:lib:{stem} has an unusable module graph: {stem} module refused"
                ),
                Self::Location {
                    stem,
                    projected: false,
                } => format!(
                    "path {} is claimed by several targets: alpha:lib:{stem}",
                    source_path(stem)
                ),
                Self::Spans { stem, start, end } => format!(
                    "{} reports the unusable owned span {start}..{end}",
                    source_path(stem)
                ),
                Self::MissingSource { stem } => {
                    format!("claimed current source {} is absent", source_path(stem))
                }
                Self::UnconfiguredPackage { name } => {
                    format!("package {name} has no recorded build configuration")
                }
                Self::MissingQuery { name } => {
                    format!("function query \"{name}\" has no supported current match")
                }
                Self::TargetMismatchQuery { name } => format!(
                    "function query \"alpha/bin:missing/{name}\" names no function in that Cargo \
                     target; canonical candidates: alpha/lib:alpha/{name}"
                ),
                Self::AmbiguousQuery { name } => format!(
                    "function query \"{name}\" is ambiguous: alpha/lib:alpha/{name}, \
                     alpha/bin:tool/{name}"
                ),
                Self::UnavailableQuery { name, unsupported } => format!(
                    "function query \"{name}\" names alpha/lib:alpha/{name}, which is {}",
                    if *unsupported {
                        "of undecidable activity"
                    } else {
                        "inactive"
                    }
                ),
            }
        }

        /// The rendered nested source, when the generated shape owns one.
        fn expected_source(&self) -> Option<String> {
            match self {
                Self::SourceRead { detail } => Some(detail.clone()),
                Self::SourceProjection { .. } | Self::Location { .. } | Self::Spans { .. } => {
                    Some(self.expected_display())
                }
                Self::MissingSource { .. }
                | Self::UnconfiguredPackage { .. }
                | Self::MissingQuery { .. }
                | Self::TargetMismatchQuery { .. }
                | Self::AmbiguousQuery { .. }
                | Self::UnavailableQuery { .. } => None,
            }
        }

        /// The projection result required by the independently generated shape.
        fn expected_projection(&self) -> Result<SourceProjectionFailure<Error>, Error> {
            match self {
                Self::SourceProjection { stem } => {
                    Ok(acquisition(stem).refused(Error::MissingSource {
                        path: missing_path(stem),
                    }))
                }
                Self::Location {
                    stem,
                    projected: true,
                } => Ok(acquisition(stem).refused(Error::Location {
                    source: Box::new(cargo_cause(stem)),
                })),
                Self::SourceRead { .. }
                | Self::Location {
                    projected: false, ..
                }
                | Self::Spans { .. }
                | Self::MissingSource { .. }
                | Self::UnconfiguredPackage { .. }
                | Self::MissingQuery { .. }
                | Self::TargetMismatchQuery { .. }
                | Self::AmbiguousQuery { .. }
                | Self::UnavailableQuery { .. } => Err(self.error()),
            }
        }
    }

    const MIN_SPAN_LENGTH: u8 = 1;

    /// One bounded identifier used only as raw generated fixture input.
    fn atom() -> impl Strategy<Value = String> {
        "[a-z]{1,8}"
    }

    /// Generates every closed current-error variant for each bounded raw
    /// input, including both nested-location and unavailable-activity shapes.
    fn error_shapes() -> impl Strategy<Value = Vec<ErrorShape>> {
        (atom(), any::<u8>(), MIN_SPAN_LENGTH..=u8::MAX).prop_map(|(name, raw_start, length)| {
            let span_start = u16::from(raw_start);
            let span_end = span_start
                .checked_add(u16::from(length))
                .expect("the generated span end must fit");
            vec![
                ErrorShape::SourceRead {
                    detail: name.clone(),
                },
                ErrorShape::SourceProjection { stem: name.clone() },
                ErrorShape::Location {
                    stem: name.clone(),
                    projected: false,
                },
                ErrorShape::Location {
                    stem: name.clone(),
                    projected: true,
                },
                ErrorShape::Spans {
                    stem: name.clone(),
                    start: span_start,
                    end: span_end,
                },
                ErrorShape::MissingSource { stem: name.clone() },
                ErrorShape::UnconfiguredPackage { name: name.clone() },
                ErrorShape::MissingQuery { name: name.clone() },
                ErrorShape::TargetMismatchQuery { name: name.clone() },
                ErrorShape::AmbiguousQuery { name: name.clone() },
                ErrorShape::UnavailableQuery {
                    name: name.clone(),
                    unsupported: false,
                },
                ErrorShape::UnavailableQuery {
                    name,
                    unsupported: true,
                },
            ]
        })
    }

    /// One canonical generated source path.
    fn source_path(stem: &str) -> RepositoryPath {
        RepositoryPath::parse(&format!("src/{stem}.rs")).expect("the source path must parse")
    }

    /// One distinct missing source path used as a projection cause.
    fn missing_path(stem: &str) -> RepositoryPath {
        RepositoryPath::parse(&format!("src/missing_{stem}.rs"))
            .expect("the missing path must parse")
    }

    /// One generated successful source acquisition.
    fn acquisition(stem: &str) -> AcquiredSource {
        AcquiredSource::unobserved(source_path(stem), Some(format!("pub fn {stem}() {{}}")))
    }

    /// One generated nested Cargo module-graph cause.
    fn cargo_cause(stem: &str) -> CargoError {
        CargoError::ModuleGraph {
            target: format!("alpha:lib:{stem}"),
            detail: format!("{stem} module refused"),
        }
    }

    /// One generated inactive or unsupported activity refusal.
    fn unavailable_activity(name: &str, unsupported: bool) -> CfgActivity {
        let predicate = PredicateEvidence::new(&format!("feature = \"{name}\""))
            .expect("the predicate evidence must build");
        if unsupported {
            CfgActivity::Unsupported { predicate }
        } else {
            CfgActivity::Inactive { predicate }
        }
    }

    mod error {
        mod class {
            use super::super::{Error, ErrorShape, error_shapes};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn matches_every_generated_refusal_shape(shapes in error_shapes()) {
                    let errors = shapes.iter().map(ErrorShape::error).collect::<Vec<_>>();
                    let expected = shapes
                        .iter()
                        .map(ErrorShape::expected_class)
                        .collect::<Vec<_>>();

                    let classes = errors.iter().map(Error::class).collect::<Vec<_>>();

                    prop_assert_eq!(classes, expected);
                }
            }
        }

        mod into_source_projection {
            use super::super::{Error, ErrorShape, error_shapes};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn separates_only_generated_source_projections(shapes in error_shapes()) {
                    let expected = shapes
                        .iter()
                        .map(ErrorShape::expected_projection)
                        .collect::<Vec<_>>();

                    let results = shapes
                        .iter()
                        .map(ErrorShape::error)
                        .map(Error::into_source_projection)
                        .collect::<Vec<_>>();

                    prop_assert_eq!(results, expected);
                }
            }
        }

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
                    use super::super::super::super::{ErrorShape, error_shapes};
                    use core::error::Error as _;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn exposes_only_generated_nested_causes(shapes in error_shapes()) {
                            let errors = shapes.iter().map(ErrorShape::error).collect::<Vec<_>>();
                            let expected = shapes
                                .iter()
                                .map(ErrorShape::expected_source)
                                .collect::<Vec<_>>();

                            let sources = errors
                                .iter()
                                .map(|error| error.source().map(ToString::to_string))
                                .collect::<Vec<_>>();

                            prop_assert_eq!(sources, expected);
                        }
                    }
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::{ErrorShape, error_shapes};
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_every_generated_refusal_exactly(shapes in error_shapes()) {
                            let errors = shapes.iter().map(ErrorShape::error).collect::<Vec<_>>();
                            let expected = shapes
                                .iter()
                                .map(ErrorShape::expected_display)
                                .collect::<Vec<_>>();

                            let rendered = errors.iter().map(ToString::to_string).collect::<Vec<_>>();

                            prop_assert_eq!(rendered, expected);
                        }
                    }
                }
            }
        }
    }

    proptest! {
        #[test]
        fn every_generated_unique_exact_query_resolves(
            name in "function_[a-z][a-z0-9_]{0,15}",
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
            present in "present_[a-z][a-z0-9_]{0,15}",
            missing in "missing_[a-z][a-z0-9_]{0,15}",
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

    mod inventory {
        use super::*;

        proptest! {
            #[test]
            fn catalogs_each_generated_supported_identity(
                name in "function_[a-z][a-z0-9_]{0,15}",
            ) {
                let source_text = format!("pub fn {name}() {{}}\n");
                let (index, sources, configurations) = fixture(
                    vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                    &[("src/lib.rs", &source_text)],
                );

                let current = inventory(&index, &sources, &configurations)
                    .expect("the generated supported identity must inventory");
                let functions = current
                    .module_functions()
                    .into_iter()
                    .map(|(key, _, _)| key.qualified())
                    .collect::<Vec<_>>();

                prop_assert_eq!(functions, [name]);
            }
        }
    }

    mod current_functions {
        mod select_all {
            use super::super::{Error, fixture, inventory, source};
            use crate::discover::current::CurrentFunctions;
            use crate::model::function::{ExplicitInputs, TargetKind, Visibility};
            use proptest::prelude::*;

            fn library(source_text: &str) -> CurrentFunctions {
                let (index, sources, configurations) = fixture(
                    vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                    &[("src/lib.rs", source_text)],
                );
                inventory(&index, &sources, &configurations)
                    .expect("the generated library must inventory")
            }

            proptest! {
                #[test]
                fn selects_each_generated_active_supported_identity(
                    name in "function_[a-z][a-z0-9_]{0,15}",
                    public in any::<bool>(),
                ) {
                    let visibility = if public { "pub " } else { "" };
                    let source_text = format!("{visibility}fn {name}() {{}}\n");
                    let (index, sources, configurations) = fixture(
                        vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                        &[("src/lib.rs", &source_text)],
                    );
                    let current = inventory(&index, &sources, &configurations)
                        .expect("the generated supported identity must inventory");
                    let selection = current
                        .select_all()
                        .expect("the generated active identity must select");
                    let selected = selection
                        .selected
                        .first()
                        .expect("one generated function must be selected");

                    prop_assert_eq!(selection.selected.len(), 1);
                    prop_assert_eq!(selected.key().qualified(), name);
                    prop_assert_eq!(
                        selected.visibility(),
                        if public {
                            Visibility::PublicContract
                        } else {
                            Visibility::PrivateImplementation
                        },
                    );
                    prop_assert!(selection.excluded.is_empty());
                }

                #[test]
                fn selects_each_generated_parser_confirmed_entrypoint(prefix in "\\n{0,8}") {
                    let source_text = format!("{prefix}fn main() {{}}\n");
                    let (index, sources, configurations) = fixture(
                        vec![source("alpha", "alpha", TargetKind::Binary, "src/main.rs")],
                        &[("src/main.rs", &source_text)],
                    );
                    let current = inventory(&index, &sources, &configurations)
                        .expect("the generated entrypoint must inventory");

                    let selection = current
                        .select_all()
                        .expect("the generated entrypoint must select");
                    let selected = selection
                        .selected
                        .first()
                        .expect("one generated entrypoint must be selected");

                    prop_assert_eq!(selection.selected.len(), 1);
                    prop_assert_eq!(selected.key().qualified(), "main");
                    prop_assert_eq!(selected.visibility(), Visibility::BinaryEntrypoint);
                    prop_assert_eq!(selected.explicit_inputs(), ExplicitInputs::None);
                }

                #[test]
                fn refuses_each_generated_input_bearing_entrypoint(
                    name in "input_[a-z][a-z0-9_]{0,15}",
                ) {
                    let source_text = format!("fn main({name}: String) {{ drop({name}); }}\n");
                    let (index, sources, configurations) = fixture(
                        vec![source("alpha", "alpha", TargetKind::Binary, "src/main.rs")],
                        &[("src/main.rs", &source_text)],
                    );
                    let current = inventory(&index, &sources, &configurations)
                        .expect("the generated unsupported entrypoint must inventory explicitly");

                    let error = current
                        .select_all()
                        .expect_err("a generated input-bearing entrypoint must refuse");

                    prop_assert!(
                        matches!(error, Error::UnsupportedFunction { detail, .. }
                            if detail.contains("accepts an explicit runtime input")),
                        "the generated entrypoint must remain an unsupported function",
                    );
                }

                #[test]
                fn refuses_each_generated_undecidable_activity(
                    name in "optional_[a-z][a-z0-9_]{0,15}",
                ) {
                    let source_text = format!("#[cfg(has_vendored_ssl)] pub fn {name}() {{}}\n");
                    let error = library(&source_text)
                        .select_all()
                        .expect_err("undecidable activity must refuse");

                    prop_assert_eq!(
                        error.to_string(),
                        format!(
                            "all-functions selection cannot decide whether alpha/lib:alpha/{name} is active: #[cfg(has_vendored_ssl)]"
                        ),
                    );

                    let refused = matches!(error, Error::UnsupportedActivity { function, predicate }
                        if function.ends_with(&format!("/{name}"))
                            && predicate == "#[cfg(has_vendored_ssl)]");
                    prop_assert!(refused);
                }

                #[test]
                fn refuses_each_generated_ambiguous_identity(
                    name in "repeated_[a-z][a-z0-9_]{0,15}",
                ) {
                    let source_text = format!("pub fn {name}() {{}}\npub fn {name}() {{}}\n");
                    let error = library(&source_text)
                        .select_all()
                        .expect_err("two active definitions must refuse");

                    let rendered = error.to_string();
                    let prefix = format!(
                        "all-functions selection found several active definitions of alpha/lib:alpha/{name}: "
                    );
                    prop_assert!(rendered.starts_with(&prefix));

                    let refused = matches!(error, Error::AmbiguousCurrentFunction { function, candidates }
                        if function.ends_with(&format!("/{name}")) && candidates.len() == 2);
                    prop_assert!(refused);
                }

                #[test]
                fn refuses_each_generated_invalid_target_projection(
                    name in "value_[a-z][a-z0-9_]{0,15}",
                ) {
                    let mut current = library(&format!("pub fn {name}() {{}}\n"));
                    let definition = current.functions.values_mut().next()
                        .and_then(|definitions| definitions.first_mut())
                        .expect("one active definition must exist");
                    definition.visibility = Visibility::BinaryEntrypoint;

                    let error = current.select_all()
                        .expect_err("an invalid target projection must refuse");
                    let refused = matches!(error, Error::UnavailableQuery { .. });
                    prop_assert!(refused);
                }

                #[test]
                fn orders_each_generated_pair_of_inactive_definitions(
                    name in "inactive_[a-z][a-z0-9_]{0,15}",
                ) {
                    let source_text = format!(
                        "#[cfg(windows)] fn {name}() {{}}\n\
                         #[cfg(target_os = \"windows\")] fn {name}() {{}}\n"
                    );
                    let selection = library(&source_text)
                        .select_all()
                        .expect("inactive definitions must be accounted for");
                    let starts = selection.excluded.iter()
                        .map(|excluded| excluded.function.id.span.start())
                        .collect::<Vec<_>>();

                    prop_assert_eq!(starts.len(), 2);
                    prop_assert!(starts.first() < starts.last());
                }
            }
        }

        mod module_functions {
            use super::super::{fixture, inventory, source};
            use crate::model::function::{ExplicitInputs, TargetKind};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn projects_each_generated_cfg_twin_only_when_proven_active(
                    name in "function_[a-z][a-z0-9_]{0,15}",
                    active_has_inputs in any::<bool>(),
                ) {
                    let no_inputs = "() {}";
                    let inputs = "(input: u8) { let _ = input; }";
                    let (active, inactive) = if active_has_inputs {
                        (inputs, no_inputs)
                    } else {
                        (no_inputs, inputs)
                    };
                    let source_text = format!(
                        "#[cfg(feature = \"extra\")] pub fn {name}{inactive}\n\
                         #[cfg(not(feature = \"extra\"))] pub fn {name}{active}\n"
                    );
                    let (index, sources, configurations) = fixture(
                        vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                        &[("src/lib.rs", &source_text)],
                    );
                    let current = inventory(&index, &sources, &configurations)
                        .expect("the generated cfg twins must inventory");

                    let functions = current
                        .module_functions()
                        .into_iter()
                        .map(|(key, visibility, explicit_inputs)| {
                            (key.qualified(), visibility.name(), explicit_inputs)
                        })
                        .collect::<Vec<_>>();
                    let expected_inputs = if active_has_inputs {
                        ExplicitInputs::Present
                    } else {
                        ExplicitInputs::None
                    };

                    prop_assert_eq!(
                        functions,
                        [(name, "public", expected_inputs)],
                        "only the proven-active cfg twin must define the contract",
                    );
                }
            }
        }

        mod resolve {
            use super::super::{
                Configurations, Error, PackageName, fixture, inventory, queries, source,
            };
            use crate::discover::current::CurrentFunctions;
            use crate::model::function::TargetKind;
            use crate::source::config::Configuration;
            use proptest::prelude::*;

            /// Inventories one generated library-root property fixture.
            fn library(text: &str) -> CurrentFunctions {
                let (index, sources, configurations) = fixture(
                    vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                    &[("src/lib.rs", text)],
                );
                inventory(&index, &sources, &configurations)
                    .expect("the generated library functions must inventory")
            }

            proptest! {
                #[test]
                fn cfg_exclusive_same_key_twins_select_the_proven_active_definition(
                    enabled in any::<bool>(),
                ) {
                    let features = enabled.then_some("extra").into_iter().collect::<Vec<_>>();
                    let configurations = Configurations::new(vec![(
                        PackageName::parse("alpha").expect("the package must parse"),
                        Configuration::new(&["unix"], &[], &features)
                            .expect("the configuration must build"),
                    )]);
                    let source_text = "#[cfg(feature = \"extra\")]\npub fn value() {}\n\
                                       #[cfg(not(feature = \"extra\"))]\npub fn value() {}\n";
                    let (index, sources, _default) = fixture(
                        vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                        &[("src/lib.rs", source_text)],
                    );
                    let current = inventory(&index, &sources, &configurations)
                        .expect("the exclusive definitions must inventory");
                    let expected_start = if enabled {
                        0
                    } else {
                        u32::try_from(
                            source_text
                                .find("#[cfg(not(feature")
                                .expect("the fallback declaration must exist"),
                        )
                        .expect("the fixture span must fit")
                    };

                    let resolved = current.resolve(&queries(&["value"]));

                    prop_assert_eq!(
                        resolved.map(|functions| {
                            functions
                                .targets()
                                .targets()
                                .next()
                                .expect("one active definition must remain")
                                .id()
                                .span
                                .start()
                        }),
                        Ok(expected_start),
                    );
                }

                #[test]
                fn generated_target_qualification_covers_every_match_shape(
                    name in "function_[a-z][a-z0-9_]{0,15}",
                ) {
                    let source_text = format!("pub fn {name}() {{}}\n");
                    let (index, sources, configurations) = fixture(
                        vec![
                            source("alpha", "alpha", TargetKind::Library, "src/lib.rs"),
                            source("alpha", "tool", TargetKind::Binary, "src/main.rs"),
                        ],
                        &[
                            ("src/lib.rs", &source_text),
                            ("src/main.rs", &source_text),
                        ],
                    );
                    let current = inventory(&index, &sources, &configurations)
                        .expect("both generated targets must inventory");
                    let exact_query = format!("alpha/bin:tool/{name}");
                    let mismatch_query = format!("alpha/bin:missing/{name}");
                    let absent = format!("missing_{name}");
                    let qualified_absent = format!("alpha/bin:missing/{absent}");

                    let exact = current.resolve(&queries(&[&exact_query])).map(|resolved| {
                        resolved
                            .targets()
                            .targets()
                            .next()
                            .expect("one exact target must remain")
                            .key()
                            .target
                            .name
                            .text()
                            .to_owned()
                    });
                    let ambiguous = current
                        .resolve(&queries(&[&name]))
                        .expect_err("the generated short query must remain ambiguous");
                    let mismatch = current
                        .resolve(&queries(&[&mismatch_query]))
                        .expect_err("the generated target mismatch must refuse");
                    let missing = current
                        .resolve(&queries(&[&absent]))
                        .expect_err("the generated short absence must refuse");
                    let qualified_missing = current
                        .resolve(&queries(&[&qualified_absent]))
                        .expect_err("the generated qualified absence must refuse");

                    prop_assert_eq!(exact, Ok("tool".to_owned()));
                    prop_assert_eq!(
                        ambiguous,
                        Error::AmbiguousQuery {
                            query: name.clone(),
                            candidates: vec![
                                format!("alpha/lib:alpha/{name}"),
                                format!("alpha/bin:tool/{name}"),
                            ],
                        }
                    );
                    prop_assert_eq!(
                        mismatch,
                        Error::TargetMismatchQuery {
                            query: mismatch_query,
                            candidates: vec![
                                format!("alpha/lib:alpha/{name}"),
                                format!("alpha/bin:tool/{name}"),
                            ],
                        }
                    );
                    prop_assert_eq!(missing, Error::MissingQuery { query: absent });
                    prop_assert_eq!(
                        qualified_missing,
                        Error::MissingQuery {
                            query: qualified_absent
                        }
                    );
                }

                #[test]
                fn generated_same_identity_ambiguity_deduplicates_only_equal_locations(
                    name in "function_[a-z][a-z0-9_]{0,15}",
                ) {
                    let distinct_source = format!(
                        "#[cfg(unix)] pub fn {name}() {{}}\n\
                         #[cfg(has_custom)] pub fn {name}() {{}}\n"
                    );
                    let distinct = library(&distinct_source);
                    let first_end = distinct_source
                        .find('\n')
                        .expect("the first generated declaration must end");
                    let second_start = first_end.wrapping_add(1);
                    let second_end = distinct_source.len().wrapping_sub(1);
                    let distinct_error = distinct
                        .resolve(&queries(&[&name]))
                        .expect_err("distinct viable definitions must refuse");

                    let mut duplicate = library(&format!("pub fn {name}() {{}}\n"));
                    let (key, definition) = duplicate
                        .functions
                        .iter()
                        .next()
                        .and_then(|(key, definitions)| {
                            definitions
                                .first()
                                .map(|definition| (key.clone(), definition.clone()))
                        })
                        .expect("one generated definition must exist");
                    duplicate
                        .functions
                        .get_mut(&key)
                        .expect("the generated identity group must exist")
                        .push(definition.clone());
                    let duplicate_error = duplicate
                        .resolve(&queries(&[&name]))
                        .expect_err("duplicate viable definitions must refuse");

                    prop_assert_eq!(
                        distinct_error,
                        Error::AmbiguousQuery {
                            query: name.clone(),
                            candidates: vec![
                                format!(
                                    "alpha/lib:alpha/{name} [src/lib.rs:0..{first_end}]"
                                ),
                                format!(
                                    "alpha/lib:alpha/{name} \
                                     [src/lib.rs:{second_start}..{second_end}]"
                                ),
                            ],
                        }
                    );
                    prop_assert_eq!(
                        duplicate_error,
                        Error::AmbiguousQuery {
                            query: name,
                            candidates: vec![format!(
                                "alpha/lib:alpha/{} [{}:{}]",
                                definition.id.key.name,
                                definition.id.file,
                                definition.id.span,
                            )],
                        }
                    );
                }

                #[test]
                fn generated_unavailable_and_empty_identity_groups_refuse(
                    name in "function_[a-z][a-z0-9_]{0,15}",
                ) {
                    let inactive_source = format!(
                        "#[cfg(feature = \"extra\")] pub fn {name}() {{}}\n"
                    );
                    let inactive = library(&inactive_source);
                    let unavailable_definition = inactive
                        .functions
                        .values()
                        .next()
                        .and_then(|definitions| definitions.first())
                        .expect("one inactive definition must exist");
                    let expected_unavailable = Error::UnavailableQuery {
                        query: name.clone(),
                        function: format!("alpha/lib:alpha/{name}"),
                        activity: unavailable_definition.activity.clone(),
                    };

                    let unavailable = inactive
                        .resolve(&queries(&[&name]))
                        .expect_err("the generated inactive definition must refuse");

                    let mut empty = library(&format!("pub fn {name}() {{}}\n"));
                    let key = empty
                        .functions
                        .keys()
                        .next()
                        .expect("one generated identity must exist")
                        .clone();
                    empty.functions.insert(key, Vec::new());
                    let empty_error = empty
                        .resolve(&queries(&[&name]))
                        .expect_err("the empty generated identity group must refuse");

                    prop_assert_eq!(unavailable, expected_unavailable);
                    prop_assert_eq!(empty_error, Error::MissingQuery { query: name });
                }
            }
        }
    }

    mod select_current {
        use super::{fixture, inventory, queries, source};
        use crate::discover::current::{FunctionDisposition, select_current};
        use crate::model::function::TargetKind;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn generated_function_only_selection_keeps_the_exact_target(
                name in "function_[a-z][a-z0-9_]{0,15}",
            ) {
                let source_text = format!("pub fn {name}() {{}}\n");
                let (index, sources, configurations) = fixture(
                    vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                    &[("src/lib.rs", &source_text)],
                );
                let current = inventory(&index, &sources, &configurations)
                    .expect("the generated current function must inventory");

                let selected = select_current(
                    &current,
                    current
                        .resolve(&queries(&[&name]))
                        .expect("the direct query must resolve"),
                );

                prop_assert_eq!(selected.discovery().targets().len(), 1);
                prop_assert!(selected.discovery().changes().is_empty());
                prop_assert_eq!(selected.entries().len(), 1);
                prop_assert_eq!(
                    selected
                        .entries()
                        .first()
                        .expect("one direct query must be retained")
                        .disposition(),
                    FunctionDisposition::Selected,
                );
            }
        }
    }

    mod intersect_changed {
        use super::{fixture, inventory, queries, source};
        use crate::discover::current::{FunctionDisposition, intersect_changed, select_current};
        use crate::discover::targets::Discovery;
        use crate::model::function::{TargetKind, TargetSet};
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn generated_change_membership_controls_only_the_disposition(
                name in "function_[a-z][a-z0-9_]{0,15}",
                changed in any::<bool>(),
            ) {
                let source_text = format!("pub fn {name}() {{}}\n");
                let (index, sources, configurations) = fixture(
                    vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                    &[("src/lib.rs", &source_text)],
                );
                let current = inventory(&index, &sources, &configurations)
                    .expect("the generated current function must inventory");
                let direct = select_current(
                    &current,
                    current
                        .resolve(&queries(&[&name]))
                        .expect("the direct query must resolve"),
                );
                let changed_targets = if changed {
                    direct.discovery().targets().clone()
                } else {
                    TargetSet::new(Vec::new()).expect("the empty target set must build")
                };
                let changed_discovery = Discovery::from_current(
                    changed_targets,
                    current.module_functions(),
                );

                let selected = intersect_changed(
                    &changed_discovery,
                    current
                        .resolve(&queries(&[&name]))
                        .expect("the intersected query must resolve"),
                );

                prop_assert_eq!(direct.discovery().targets().len(), 1);
                prop_assert_eq!(selected.discovery().targets().len(), usize::from(changed));
                prop_assert_eq!(
                    selected
                        .entries()
                        .first()
                        .expect("one query must be retained")
                        .disposition(),
                    if changed {
                        FunctionDisposition::Selected
                    } else {
                        FunctionDisposition::OutsideChange
                    },
                );
            }
        }
    }
}
