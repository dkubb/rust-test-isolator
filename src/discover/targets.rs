//! Target deduplication and provenance (IDEA Section 5.1;
//! ARCHITECTURE Section 4.2).
//!
//! One invocation walks every normalized change, classifies its
//! current side, maps its historical side, and folds the result into
//! one deduplicated target set. A function touched by several hunks,
//! by both sides of one change, or by several files is verified once:
//! the structured identity is the key, so a span that shifted or a
//! file that moved cannot defeat deduplication.
//!
//! Deduplication keeps provenance rather than discarding it. Every
//! target records each change that contributed to it, with the path,
//! the change kind, and which side of the diff selected it, so a
//! target can always answer why it is being verified.
//!
//! Recognized non-targeting constructs are retained canonically by
//! path, side, range, and description. A change set whose changes are
//! all unowned, ignorable, or skipped produces the honest empty
//! selection of IDEA Section 5.4 rather than a silent success: the run
//! states that it performed no function verification.
//!
//! Reading the two source sides is a seam. Discovery is pure over the
//! text it is handed, and the impure shell that reads Git objects and
//! the working tree implements the seam (ARCHITECTURE Section 5).
//!
//! Configuration activity is evaluated per package, because
//! ARCHITECTURE Section 7.2 combines the compiler's target
//! configuration with *the owning package's* resolved features: one
//! workspace-wide feature set would evaluate a feature-gated function
//! against another package's features. A path whose package has no
//! recorded configuration refuses rather than falling back to one,
//! because a wrong configuration turns a compiled function into a
//! false refusal.
//!
//! Discovery also reports the functions each changed module declares,
//! not only the ones it targets. Contract mapping needs the whole
//! module to scope a private target through its module's public
//! contracts and to detect two functions that share one contract
//! prefix; re-parsing the same files later to recover what discovery
//! already knew would be both slower and a second source of truth.

#![expect(
    clippy::implicit_return,
    reason = "the driver uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible discovery is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the discovery pipeline from source seam to target set"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each discovery step is one named single-call helper so the pipeline stays reviewable"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::cargo::ModuleIndex;
use crate::discover::classify::{self, Outcome, Skipped, classify};
use crate::discover::history::{self, CausalError, map_causally};
use crate::discover::spans::{self, FileIndex, IndexedFunction};
use crate::failure::FailureClass;
use crate::git::blob::{AcquiredSource, AcquiredSources, SourceProjectionFailure};
use crate::model::function::{
    self, ExplicitInputs, FunctionKey, PackageName, TargetFunction, TargetSet, Visibility,
};
use crate::model::repository::RepositoryPath;
use crate::model::selector::{ChangeKind, ChangeSet, FileChange};
use crate::source::config::Configuration;
use core::error;
use core::fmt;
use core::ops::Range;
use std::collections::BTreeMap;

/// One failure while discovering targets.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the discovery refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// One source side could not be read from its authoritative snapshot.
    SourceRead {
        /// The exact source-boundary refusal.
        source: SourceReadError,
    },
    /// A successful path-specific source acquisition was rejected later.
    SourceProjection {
        /// The exact acquisition and later discovery refusal.
        source: Box<SourceProjectionFailure<Self>>,
    },
    /// A change's current side did not classify.
    Classify {
        /// The underlying classification failure.
        source: Box<classify::Error>,
    },
    /// A change's historical side did not map.
    History {
        /// The underlying mapping failure.
        source: Box<history::Error>,
    },
    /// A current file did not lift into model identity.
    Spans {
        /// The underlying lifting failure.
        source: spans::Error,
    },
    /// A selected function cannot become a verification target.
    Target {
        /// The underlying model failure.
        source: Box<function::Error>,
    },
    /// A changed path belongs to a package with no recorded
    /// configuration, so its gates cannot be evaluated.
    UnconfiguredPackage {
        /// The package with no configuration.
        package: String,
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
            Self::Classify { source } => source.class(),
            Self::History { source } => source.class(),
            Self::Spans { source } => source.class(),
            Self::Target { .. } | Self::UnconfiguredPackage { .. } => FailureClass::Discovery,
        }
    }

    /// Separates an exact path-specific acquisition from its later discovery
    /// refusal, or returns an ordinary refusal unchanged.
    ///
    /// # Errors
    ///
    /// Returns this ordinary refusal unchanged when it has no successful
    /// source acquisition to separate.
    #[inline]
    pub fn into_source_projection(self) -> Result<SourceProjectionFailure<Self>, Self> {
        match self {
            Self::SourceProjection { source } => Ok(*source),
            Self::Classify { source } => match source.into_source_projection() {
                Ok(projection) => {
                    let (acquisitions, cause) = projection.into_parts();
                    Ok(acquisitions.refused(Self::Classify {
                        source: Box::new(cause),
                    }))
                }
                Err(ordinary_source) => Err(Self::Classify {
                    source: Box::new(ordinary_source),
                }),
            },
            Self::History { source } => match source.into_source_projection() {
                Ok(projection) => {
                    let (acquisitions, cause) = projection.into_parts();
                    Ok(acquisitions.refused(Self::History {
                        source: Box::new(cause),
                    }))
                }
                Err(ordinary_source) => Err(Self::History {
                    source: Box::new(ordinary_source),
                }),
            },
            ordinary @ (Self::SourceRead { .. }
            | Self::Spans { .. }
            | Self::Target { .. }
            | Self::UnconfiguredPackage { .. }) => Err(ordinary),
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceRead { source } => write!(f, "{source}"),
            Self::SourceProjection { source } => write!(f, "{}", source.cause()),
            Self::Classify { source } => write!(f, "{source}"),
            Self::History { source } => write!(f, "{source}"),
            Self::Spans { source } => write!(f, "{source}"),
            Self::Target { source } => write!(f, "{source}"),
            Self::UnconfiguredPackage { package } => {
                write!(f, "package {package} has no recorded build configuration")
            }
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
            Self::Classify { source } => Some(source.as_ref()),
            Self::History { source } => Some(source.as_ref()),
            Self::Spans { source } => Some(source),
            Self::Target { source } => Some(source.as_ref()),
            Self::UnconfiguredPackage { .. } => None,
        }
    }
}

/// One typed refusal from the source-reading seam.
///
/// The Git implementation retains exact completed-child evidence separately;
/// this ordinary value preserves the source-read cause through discovery's
/// typed error path rather than weakening it to an absent blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceReadError {
    /// The exact source-owned diagnostic.
    detail: String,
}

impl SourceReadError {
    /// Adapts one source implementation refusal at the discovery seam.
    #[inline]
    #[must_use]
    pub(crate) const fn new(detail: String) -> Self {
        Self { detail }
    }

    /// Source acquisition failures are external-tool failures.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        FailureClass::Tooling
    }
}

impl fmt::Display for SourceReadError {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided Error defaults are correct for this source-owned leaf refusal"
)]
impl error::Error for SourceReadError {}

impl From<classify::Error> for Error {
    #[inline]
    fn from(source: classify::Error) -> Self {
        Self::Classify {
            source: Box::new(source),
        }
    }
}

impl From<history::Error> for Error {
    #[inline]
    fn from(source: history::Error) -> Self {
        Self::History {
            source: Box::new(source),
        }
    }
}

impl From<spans::Error> for Error {
    #[inline]
    fn from(source: spans::Error) -> Self {
        Self::Spans { source }
    }
}

impl From<function::Error> for Error {
    #[inline]
    fn from(source: function::Error) -> Self {
        Self::Target {
            source: Box::new(source),
        }
    }
}

/// The effective configuration of every package under discovery
/// (ARCHITECTURE Section 7.2).
///
/// The table is keyed by package because a feature set belongs to one
/// package; a lookup that finds nothing refuses rather than guessing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configurations(BTreeMap<PackageName, Configuration>);

impl Configurations {
    /// Records one configuration per package.
    #[inline]
    #[must_use]
    pub fn new(entries: Vec<(PackageName, Configuration)>) -> Self {
        Self(entries.into_iter().collect())
    }

    /// The configuration of one package.
    ///
    /// # Errors
    ///
    /// Returns an error when the package has no recorded
    /// configuration.
    #[inline]
    pub fn require(&self, package: &PackageName) -> Result<&Configuration, Error> {
        self.0
            .get(package)
            .ok_or_else(|| Error::UnconfiguredPackage {
                package: package.to_string(),
            })
    }

    /// The configuration of one package, when recorded.
    #[inline]
    #[must_use]
    pub fn get(&self, package: &PackageName) -> Option<&Configuration> {
        self.0.get(package)
    }
}

/// The two source sides discovery reads.
///
/// The implementation supplies the historical bytes of the before
/// snapshot and the current bytes of the after snapshot; `None` means
/// the path does not exist on that side.
pub trait Sources {
    /// The historical text of one path.
    ///
    /// # Errors
    ///
    /// Returns the exact source-boundary refusal instead of weakening it to
    /// an absent historical path.
    fn before(&self, path: &RepositoryPath) -> Result<Option<String>, SourceReadError>;

    /// The historical source constructively paired with its exact path and
    /// successful acquisition evidence when the implementation owns it.
    ///
    /// # Errors
    ///
    /// Returns the exact source-boundary refusal instead of weakening it to
    /// an absent historical path.
    #[inline]
    fn acquire_before(&self, path: &RepositoryPath) -> Result<AcquiredSource, SourceReadError> {
        self.before(path)
            .map(|text| AcquiredSource::unobserved(path.clone(), text))
    }

    /// The current text of one path.
    ///
    /// # Errors
    ///
    /// Returns the exact source-boundary refusal instead of weakening it to
    /// an absent current path.
    fn after(&self, path: &RepositoryPath) -> Result<Option<String>, SourceReadError>;

    /// The current source constructively paired with its exact path and
    /// successful acquisition evidence when the implementation owns it.
    ///
    /// # Errors
    ///
    /// Returns the exact source-boundary refusal instead of weakening it to
    /// an absent current path.
    #[inline]
    fn acquire_after(&self, path: &RepositoryPath) -> Result<AcquiredSource, SourceReadError> {
        self.after(path)
            .map(|text| AcquiredSource::unobserved(path.clone(), text))
    }
}

/// Which side of one change selected a target.
#[expect(
    clippy::exhaustive_enums,
    reason = "a diff has exactly two sides: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Side {
    /// The current side selected the function directly.
    Current,
    /// The historical side selected it and mapping carried it forward.
    Historical,
}

impl Side {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Historical => "historical",
        }
    }
}

/// One recognized source construct that changed without selecting a
/// verification target (ARCHITECTURE Section 4.2).
#[expect(
    clippy::exhaustive_structs,
    reason = "skipped evidence is exactly its path, side, description, and owned range"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedConstruct {
    /// The canonical path carrying the construct.
    pub path: RepositoryPath,
    /// The source side carrying the construct.
    pub side: Side,
    /// The stable source-index description.
    pub description: String,
    /// The construct's owned byte range.
    pub span: Range<usize>,
}

/// One change that contributed to one target.
#[expect(
    clippy::exhaustive_structs,
    reason = "a contribution is exactly its path, kind, and side: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Contribution {
    /// The canonical path of the contributing change.
    pub path: RepositoryPath,
    /// The contributing change's kind name.
    pub kind: &'static str,
    /// The side that selected the function.
    pub side: Side,
}

/// One target function with every change that selected it
/// (ARCHITECTURE Section 4.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionChange {
    /// The verification target.
    target: TargetFunction,
    /// Every contributing change, in discovery order.
    contributions: Vec<Contribution>,
}

impl FunctionChange {
    /// The verification target.
    #[inline]
    #[must_use]
    pub const fn target(&self) -> &TargetFunction {
        &self.target
    }

    /// Every contributing change, in discovery order.
    #[inline]
    #[must_use]
    pub fn contributions(&self) -> &[Contribution] {
        &self.contributions
    }
}

/// The discovered targets of one change set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    /// The deduplicated targets in canonical identity order.
    targets: TargetSet,
    /// Every target's provenance, in canonical identity order.
    changes: Vec<FunctionChange>,
    /// Every function the changed modules declare, with its
    /// visibility, in canonical identity order.
    functions: Vec<(FunctionKey, Visibility, ExplicitInputs)>,
    /// Every recognized non-targeting construct, in canonical order.
    skipped: Vec<SkippedConstruct>,
}

impl Discovery {
    /// Builds a function-only discovery from exact current targets and the
    /// complete current contract-mapping surface.
    #[inline]
    #[must_use]
    pub(crate) const fn from_current(
        targets: TargetSet,
        functions: Vec<(FunctionKey, Visibility, ExplicitInputs)>,
    ) -> Self {
        Self {
            targets,
            changes: Vec::new(),
            functions,
            skipped: Vec::new(),
        }
    }

    /// Retains only targets selected by a second exact target set while
    /// preserving the changed-module contract and skip context.
    #[inline]
    #[must_use]
    pub(crate) fn retain_targets(&self, selected: &TargetSet) -> Self {
        let targets = TargetSet::from_keyed(
            self.targets
                .targets()
                .filter(|target| selected.contains(target.key()))
                .map(|target| (target.key().clone(), target.clone()))
                .collect(),
        );
        Self {
            targets,
            changes: self
                .changes
                .iter()
                .filter(|change| selected.contains(change.target().key()))
                .cloned()
                .collect(),
            functions: self.functions.clone(),
            skipped: self.skipped.clone(),
        }
    }

    /// The deduplicated targets in canonical identity order.
    #[inline]
    #[must_use]
    pub const fn targets(&self) -> &TargetSet {
        &self.targets
    }

    /// Every target's provenance, in canonical identity order.
    #[inline]
    #[must_use]
    pub fn changes(&self) -> &[FunctionChange] {
        &self.changes
    }

    /// Every function the changed modules declare, with its
    /// visibility, in canonical identity order.
    ///
    /// Contract mapping reads this to scope a private target through
    /// its module's public contracts and to detect two functions that
    /// share one contract prefix.
    #[inline]
    #[must_use]
    pub fn module_functions(&self) -> &[(FunctionKey, Visibility, ExplicitInputs)] {
        &self.functions
    }

    /// Every recognized non-targeting construct, ordered by path,
    /// side, byte range, and description.
    #[inline]
    #[must_use]
    pub fn skipped(&self) -> &[SkippedConstruct] {
        &self.skipped
    }

    /// Whether the change set selected no function at all, which IDEA
    /// Section 5.4 reports as an empty selection.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }
}

/// Discovers every verification target one change set selects.
///
/// # Errors
///
/// Returns a refusal when any change fails to classify, map, or become
/// a verification target.
#[inline]
pub fn discover(
    changes: &ChangeSet,
    index: &ModuleIndex,
    sources: &dyn Sources,
    configurations: &Configurations,
) -> Result<Discovery, Error> {
    discover_with(changes, index, sources, configurations, &mut record)
}

/// One target-recording strategy used by discovery and its
/// invariant-boundary tests.
type Recorder<'record> = dyn FnMut(
        &mut BTreeMap<FunctionKey, FunctionChange>,
        &IndexedFunction,
        &FileChange,
        Side,
    ) -> Result<(), Error>
    + 'record;

/// Discovery with an injectable target recorder for invariant-boundary
/// tests.
#[expect(
    clippy::too_many_lines,
    reason = "the single discovery traversal keeps each path-specific acquisition beside its projection"
)]
fn discover_with(
    changes: &ChangeSet,
    index: &ModuleIndex,
    sources: &dyn Sources,
    configurations: &Configurations,
    recorder: &mut Recorder<'_>,
) -> Result<Discovery, Error> {
    let mut collected: BTreeMap<FunctionKey, FunctionChange> = BTreeMap::new();
    let mut declared: BTreeMap<FunctionKey, (Visibility, ExplicitInputs)> = BTreeMap::new();
    let mut skipped: Vec<SkippedConstruct> = Vec::new();
    for change in changes.changes() {
        let path = change.kind().key();
        let Some(location) = index.locate(path).map_err(classify::Error::from)? else {
            continue;
        };
        let configuration = configurations.require(&location.target.package)?;
        let after = sources
            .acquire_after(path)
            .map_err(|source| Error::SourceRead { source })?;
        let outcome = projected(
            &after,
            classify(change, index, after.text(), configuration).map_err(Error::from),
        )?;
        let parsed = projected(
            &after,
            current_index(&outcome, change, index, after.text(), configuration),
        )?;
        if let Some(file) = parsed.as_ref() {
            for function in file.functions() {
                declared.insert(
                    function.id.key.clone(),
                    (function.visibility, function.explicit_inputs),
                );
            }
        }
        if let Outcome::Selected { functions, .. } = &outcome {
            for function in functions {
                projected(
                    &after,
                    recorder(&mut collected, function, change, Side::Current),
                )?;
            }
        }
        match &outcome {
            Outcome::Skipped { constructs, .. } => {
                record_skipped(&mut skipped, path, Side::Current, constructs);
            }
            Outcome::Selected {
                skipped: constructs,
                ..
            } => record_skipped(&mut skipped, path, Side::Current, constructs),
            Outcome::Unowned | Outcome::Historical | Outcome::Ignorable => {}
        }
        let historical_path = historical(change);
        let before_configuration = match index
            .locate(historical_path)
            .map_err(classify::Error::from)?
        {
            Some(before_location) => configurations.require(&before_location.target.package)?,
            None => configuration,
        };
        let before = sources
            .acquire_before(historical_path)
            .map_err(|source| Error::SourceRead { source })?;
        let historical = match map_causally(
            change,
            index,
            before.text(),
            parsed.as_ref(),
            before_configuration,
        ) {
            Ok(mapping) => mapping,
            Err(CausalError::Historical { source }) => {
                return Err(source_projection(
                    AcquiredSources::one(before),
                    Error::from(source),
                ));
            }
            Err(CausalError::CurrentAndHistorical { source }) => {
                return Err(joint_source_projection(
                    &after,
                    &before,
                    Error::from(source),
                ));
            }
        };
        record_skipped(
            &mut skipped,
            historical_path,
            Side::Historical,
            &historical.skipped,
        );
        for function in historical.functions {
            recorder(&mut collected, &function, change, Side::Historical)
                .map_err(|cause| joint_source_projection(&after, &before, cause))?;
        }
    }
    let targets = TargetSet::from_keyed(
        collected
            .iter()
            .map(|(key, found)| (key.clone(), found.target.clone()))
            .collect(),
    );
    let discovered: Vec<FunctionChange> = collected.into_values().collect();
    skipped.sort_by(|left, right| {
        (
            &left.path,
            left.side,
            left.span.start,
            left.span.end,
            &left.description,
        )
            .cmp(&(
                &right.path,
                right.side,
                right.span.start,
                right.span.end,
                &right.description,
            ))
    });
    skipped.dedup();
    Ok(Discovery {
        targets,
        changes: discovered,
        functions: declared
            .into_iter()
            .map(|(key, (visibility, explicit_inputs))| (key, visibility, explicit_inputs))
            .collect(),
        skipped,
    })
}

/// Attaches one later discovery projection refusal to the exact source
/// acquisition it rejected.
fn projected<Value>(
    acquisition: &AcquiredSource,
    result: Result<Value, Error>,
) -> Result<Value, Error> {
    result.map_err(|cause| source_projection(AcquiredSources::one(acquisition.clone()), cause))
}

/// Attaches one later discovery refusal to current and historical acquisitions
/// in issue order.
fn joint_source_projection(
    current: &AcquiredSource,
    historical: &AcquiredSource,
    cause: Error,
) -> Error {
    let mut acquisitions = AcquiredSources::one(current.clone());
    acquisitions.push(historical.clone());
    source_projection(acquisitions, cause)
}

/// Closes one discovery refusal around its exact non-empty source acquisitions.
fn source_projection(acquisitions: AcquiredSources, cause: Error) -> Error {
    Error::SourceProjection {
        source: Box::new(acquisitions.refused(cause)),
    }
}

/// Records one side's skipped constructs for canonicalization after
/// every change has been visited.
fn record_skipped(
    collected: &mut Vec<SkippedConstruct>,
    path: &RepositoryPath,
    side: Side,
    constructs: &[Skipped],
) {
    collected.extend(constructs.iter().map(|construct| SkippedConstruct {
        path: path.clone(),
        side,
        description: construct.description.clone(),
        span: construct.span.clone(),
    }));
}

/// The parsed current file the historical mapper compares against.
///
/// A classified selection already parsed it; an ignorable current side
/// still needs it, because a historical hunk may map into a file whose
/// current side changed nothing this run selects.
fn current_index(
    outcome: &Outcome,
    change: &FileChange,
    index: &ModuleIndex,
    after: Option<&str>,
    configuration: &Configuration,
) -> Result<Option<FileIndex>, Error> {
    if let Outcome::Selected { index: parsed, .. } = outcome {
        return Ok(Some(parsed.clone()));
    }
    let path = change.kind().key();
    let (Some(text), Some(location)) = (after, index.locate(path).map_err(classify::Error::from)?)
    else {
        return Ok(None);
    };
    Ok(Some(FileIndex::parse(
        text,
        path.clone(),
        location,
        configuration,
    )?))
}

/// The path whose historical text one change reads.
const fn historical(change: &FileChange) -> &RepositoryPath {
    match change.kind() {
        ChangeKind::Renamed(rename) => rename.from(),
        kind @ (ChangeKind::Added(_) | ChangeKind::Deleted(_) | ChangeKind::Modified(_)) => {
            kind.key()
        }
    }
}

/// Folds one selected function into the collected targets, merging
/// provenance when the identity is already present.
fn record(
    collected: &mut BTreeMap<FunctionKey, FunctionChange>,
    function: &IndexedFunction,
    change: &FileChange,
    side: Side,
) -> Result<(), Error> {
    let contribution = Contribution {
        path: change.kind().key().clone(),
        kind: change.kind().name(),
        side,
    };
    if let Some(existing) = collected.get_mut(&function.id.key) {
        if !existing.contributions.contains(&contribution) {
            existing.contributions.push(contribution);
        }
        return Ok(());
    }
    let target = function.target()?;
    collected.insert(
        function.id.key.clone(),
        FunctionChange {
            target,
            contributions: vec![contribution],
        },
    );
    Ok(())
}

#[cfg(test)]
/// Discovery tests: the deduplicated targets and provenance one change
/// set produces, and the honest empty selection, grouped by contract
/// function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    mod boundary_contract {
        use crate::cargo;
        use crate::discover::{classify, history, spans, targets};
        use crate::failure::FailureClass;
        use crate::git::blob::AcquiredSource;
        use crate::model::function::{self, PackageName};
        use crate::model::repository::RepositoryPath;
        use crate::source::config::Configuration;
        use core::error::Error as _;
        use proptest::prelude::*;

        fn path() -> RepositoryPath {
            RepositoryPath::parse("src/model.rs").expect("the path must parse")
        }

        fn projected_location() -> cargo::Error {
            let acquisition = AcquiredSource::unobserved(path(), Some("fn value() {}".to_owned()));
            cargo::Error::SourceProjection {
                source: Box::new(acquisition.refused(cargo::Error::ModuleGraph {
                    target: "alpha/lib".to_owned(),
                    detail: "ambiguous source ownership".to_owned(),
                })),
            }
        }

        #[test]
        fn error_variants_retain_their_classes_sources_and_renderings() {
            let errors = [
                targets::Error::from(classify::Error::MissingSource { file: path() }),
                targets::Error::from(history::Error::MissingSource { file: path() }),
                targets::Error::from(spans::Error::Span {
                    file: path(),
                    span: 1..1,
                }),
                targets::Error::from(function::Error::Empty { domain: "function" }),
                targets::Error::UnconfiguredPackage {
                    package: "alpha".to_owned(),
                },
            ];
            for (position, error) in errors.into_iter().enumerate() {
                assert_eq!(error.class(), FailureClass::Discovery);
                assert_eq!(error.source().is_some(), position < 4);
                assert!(!error.to_string().is_empty());
                assert_eq!(error.clone().into_source_projection(), Err(error));
            }
        }

        #[test]
        fn configurations_expose_recorded_entries() {
            let package = PackageName::parse("alpha").expect("the package must parse");
            let configuration =
                Configuration::new(&["unix"], &[], &[]).expect("the configuration must build");
            let configurations =
                targets::Configurations::new(vec![(package.clone(), configuration.clone())]);

            assert_eq!(configurations.get(&package), Some(&configuration));
        }

        #[test]
        fn source_projection_delegates_its_class_and_error_source_to_the_exact_cause() {
            let acquisition = AcquiredSource::unobserved(path(), Some("fn value() {}".to_owned()));
            let cause = targets::Error::UnconfiguredPackage {
                package: "alpha".to_owned(),
            };
            let error = targets::Error::SourceProjection {
                source: Box::new(acquisition.refused(cause.clone())),
            };

            let observed = (error.class(), error.source().map(ToString::to_string));

            assert_eq!(observed, (FailureClass::Discovery, Some(cause.to_string())));
        }

        #[test]
        fn separates_a_classification_location_projection_through_the_target_boundary() {
            let error = targets::Error::from(classify::Error::Location {
                source: projected_location(),
            });

            let projection = error
                .into_source_projection()
                .expect("the classification location must retain its acquisition");

            assert_eq!(
                projection
                    .acquisitions()
                    .as_single()
                    .expect("the classification has one acquisition")
                    .path(),
                &path()
            );
            assert!(matches!(
                projection.cause(),
                targets::Error::Classify { .. }
            ));
        }

        #[test]
        fn separates_a_mapping_location_projection_through_the_target_boundary() {
            let error = targets::Error::from(history::Error::Location {
                source: projected_location(),
            });

            let projection = error
                .into_source_projection()
                .expect("the mapping location must retain its acquisition");

            assert_eq!(projection.acquisitions().iter().count(), 1);
            assert!(matches!(projection.cause(), targets::Error::History { .. }));
        }

        #[test]
        fn separates_a_mapping_hunk_projection() {
            let error = history::Error::Hunk {
                source: Box::new(classify::Error::Location {
                    source: projected_location(),
                }),
            };

            let projection = error
                .into_source_projection()
                .expect("the mapped hunk must retain its acquisition");

            assert_eq!(projection.acquisitions().iter().count(), 1);
            assert!(matches!(projection.cause(), history::Error::Hunk { .. }));
        }

        #[test]
        fn preserves_an_ordinary_classification_location() {
            let error = classify::Error::Location {
                source: cargo::Error::DuplicateTarget {
                    target: "alpha/lib".to_owned(),
                },
            };

            let ordinary = error
                .into_source_projection()
                .expect_err("an unobserved classification location stays ordinary");

            assert!(matches!(ordinary, classify::Error::Location { .. }));
        }

        #[test]
        fn preserves_an_ordinary_mapping_location() {
            let error = history::Error::Location {
                source: cargo::Error::DuplicateTarget {
                    target: "alpha/lib".to_owned(),
                },
            };

            let ordinary = error
                .into_source_projection()
                .expect_err("an unobserved mapping location stays ordinary");

            assert!(matches!(ordinary, history::Error::Location { .. }));
        }

        #[test]
        fn preserves_an_ordinary_mapping_hunk() {
            let error = history::Error::Hunk {
                source: Box::new(classify::Error::Location {
                    source: cargo::Error::DuplicateTarget {
                        target: "alpha/lib".to_owned(),
                    },
                }),
            };

            let ordinary = error
                .into_source_projection()
                .expect_err("an unobserved mapped hunk stays ordinary");

            assert!(matches!(ordinary, history::Error::Hunk { .. }));
        }

        proptest! {
            #[test]
            fn source_read_errors_preserve_generated_diagnostics(detail in ".{0,96}") {
                let source = targets::SourceReadError::new(detail.clone());
                let error = targets::Error::SourceRead {
                    source: source.clone(),
                };

                prop_assert_eq!(source.class(), FailureClass::Tooling);
                prop_assert_eq!(source.to_string(), detail.as_str());
                prop_assert_eq!(error.class(), FailureClass::Tooling);
                prop_assert_eq!(error.to_string(), detail.as_str());
                prop_assert!(error.source().is_some());
            }
        }
    }

    mod discover {
        use super::super::{current_index, discover_with, record};
        use crate::cargo::{ModuleIndex, SourceTarget};
        use crate::discover::classify::Outcome;
        use crate::discover::history;
        use crate::discover::spans::FileIndex;
        use crate::discover::targets::{
            Configurations, Discovery, Error, Side, SkippedConstruct, SourceReadError, Sources,
            discover,
        };
        use crate::failure::FailureClass;
        use crate::git::blob::AcquiredSourceCalls;
        use crate::model::function::{
            CargoTarget, ExplicitInputs, PackageName, TargetKind, TargetName, TargetSet, Visibility,
        };
        use crate::model::repository::RepositoryPath;
        use crate::model::selector::{
            ChangeKind, ChangeSet, FileChange, Hunk, LineSpan, Rename, SimilarityScore,
        };
        use crate::source::config::Configuration;
        use core::num::NonZeroU32;
        use core::ops::Range;
        use fixture_harness::source::{
            ALPHA_IMPL, Assembly, CFG_FEATURE_FUNCTION, CFG_WINDOWS_FUNCTION, FREE_FUNCTION,
            NESTED_MODULE, TEST_MODULE, TYPE_ITEMS,
        };
        use std::collections::BTreeMap;

        /// One non-targeting struct whose field can change.
        const RECORD_STRUCT: &str = "pub struct Alpha {\n    pub value: u8,\n}";

        /// A source seam backed by fixed text per path and side.
        #[derive(Debug, Default)]
        struct Fixed {
            /// The historical text of each path.
            before: BTreeMap<String, String>,
            /// The current text of each path.
            after: BTreeMap<String, String>,
            /// An injected historical source-boundary refusal.
            before_failure: Option<SourceReadError>,
            /// An injected current source-boundary refusal.
            after_failure: Option<SourceReadError>,
        }

        #[expect(
            clippy::missing_trait_methods,
            reason = "the fixture intentionally exercises the default acquisition adapters"
        )]
        impl Sources for Fixed {
            fn before(
                &self,
                path: &RepositoryPath,
            ) -> Result<Option<String>, super::super::SourceReadError> {
                self.before_failure
                    .clone()
                    .map_or_else(|| Ok(self.before.get(&path.to_string()).cloned()), Err)
            }

            fn after(
                &self,
                path: &RepositoryPath,
            ) -> Result<Option<String>, super::super::SourceReadError> {
                self.after_failure
                    .clone()
                    .map_or_else(|| Ok(self.after.get(&path.to_string()).cloned()), Err)
            }
        }

        /// The library target every fixture file belongs to.
        fn targets() -> ModuleIndex {
            let target = SourceTarget {
                target: CargoTarget {
                    package: PackageName::parse("alpha").expect("the package must parse"),
                    name: TargetName::parse("alpha").expect("the target must parse"),
                    kind: TargetKind::Library,
                },
                root: path("src/lib.rs"),
            };
            let source = |file: &RepositoryPath| match file.to_string().as_str() {
                "src/lib.rs" => Some("mod alpha; mod model;".to_owned()),
                "src/alpha.rs" | "src/model.rs" => Some(String::new()),
                _ => None,
            };
            let configuration =
                Configuration::new(&["unix"], &[], &["extra"]).expect("the set must build");
            let configured = |_package: &PackageName| Some(&configuration);
            ModuleIndex::from_sources(vec![target], &source, &source, &configured)
                .expect("the graph must resolve")
        }

        /// The library graph whose child file has parser-valid logical
        /// ownership outside the supported identity model.
        fn unsupported_targets(text: &str) -> ModuleIndex {
            let target = SourceTarget {
                target: CargoTarget {
                    package: PackageName::parse("alpha").expect("the package must parse"),
                    name: TargetName::parse("alpha").expect("the target must parse"),
                    kind: TargetKind::Library,
                },
                root: path("src/lib.rs"),
            };
            let source = |file: &RepositoryPath| match file.to_string().as_str() {
                "src/lib.rs" => Some("mod r#model;".to_owned()),
                "src/model.rs" => Some(text.to_owned()),
                _ => None,
            };
            let configuration = effective_configuration();
            let configured = |_package: &PackageName| Some(&configuration);
            ModuleIndex::from_sources(vec![target], &source, &source, &configured)
                .expect("the extended module graph must resolve")
        }

        /// One standalone target rooted at `root`.
        fn target(package: &str, name: &str, root: &str) -> SourceTarget {
            SourceTarget {
                target: CargoTarget {
                    package: PackageName::parse(package).expect("the package must parse"),
                    name: TargetName::parse(name).expect("the target must parse"),
                    kind: TargetKind::Binary,
                },
                root: path(root),
            }
        }

        /// One exact rename between two paths.
        fn renamed(from: &str, to: &str) -> FileChange {
            let rename = Rename::new(
                path(from),
                path(to),
                SimilarityScore::new(100).expect("the score must build"),
            )
            .expect("the rename must build");
            FileChange::new(ChangeKind::Renamed(rename), Vec::new()).expect("the change must build")
        }

        /// The evaluation set every test discovers under: one entry
        /// for the only package the fixtures name.
        fn configuration() -> Configurations {
            Configurations::new(vec![(
                PackageName::parse("alpha").expect("the package must parse"),
                effective_configuration(),
            )])
        }

        /// The raw configuration of the fixture package.
        fn effective_configuration() -> Configuration {
            Configuration::new(&["unix"], &[], &["extra"]).expect("the set must build")
        }

        /// One canonical repository path.
        fn path(text: &str) -> RepositoryPath {
            RepositoryPath::parse(text).expect("the path must parse")
        }

        /// One hunk changing `count` lines from `start` on both sides.
        fn hunk(start: u32, count: u32) -> Hunk {
            let side = LineSpan::Present {
                start: NonZeroU32::new(start).expect("a hunk starts at a positive line"),
                count: NonZeroU32::new(count).expect("a hunk names at least one line"),
            };
            Hunk::new(side, side).expect("the hunk must build")
        }

        /// The one-based line the given snippet starts on.
        fn line_of(text: &str, snippet: &str) -> u32 {
            let offset = text.find(snippet).expect("the snippet must appear");
            let before = text.get(..offset).expect("the prefix must slice");
            let counted = before
                .matches('\n')
                .count()
                .checked_add(1)
                .expect("the line count must not overflow");
            u32::try_from(counted).expect("the line must convert")
        }

        /// The exact byte range of one fixture snippet.
        fn span_of(text: &str, snippet: &str) -> Range<usize> {
            let start = text.find(snippet).expect("the snippet must appear");
            let end = start
                .checked_add(snippet.len())
                .expect("the snippet end must not overflow");
            start..end
        }

        /// One modification of `file` carrying the given hunks.
        fn modified(file: &str, hunks: Vec<Hunk>) -> FileChange {
            FileChange::new(ChangeKind::Modified(path(file)), hunks).expect("the change must build")
        }

        /// A seam serving one text as both sides of one path.
        fn both(file: &str, text: &str) -> Fixed {
            let mut sources = Fixed::default();
            sources.before.insert(file.to_owned(), text.to_owned());
            sources.after.insert(file.to_owned(), text.to_owned());
            sources
        }

        /// One parsed fixture file at `src/model.rs`.
        fn indexed(text: &str) -> FileIndex {
            let file = path("src/model.rs");
            let index = targets();
            let location = index
                .locate(&file)
                .expect("the path must locate")
                .expect("the target must own the path");
            FileIndex::parse(text, file, location, &effective_configuration())
                .expect("the file must index")
        }

        /// Every discovered target's qualified rendering.
        fn qualified(discovery: &Discovery) -> Vec<String> {
            discovery
                .targets()
                .targets()
                .map(|target| target.key().qualified())
                .collect()
        }

        /// The current and historical skip records for one unchanged
        /// struct spanning both sides of a modification.
        fn structural_skips(span: Range<usize>) -> Vec<SkippedConstruct> {
            vec![
                SkippedConstruct {
                    path: path("src/model.rs"),
                    side: Side::Current,
                    description: "struct definition".to_owned(),
                    span: span.clone(),
                },
                SkippedConstruct {
                    path: path("src/model.rs"),
                    side: Side::Historical,
                    description: "struct definition".to_owned(),
                    span,
                },
            ]
        }

        #[test]
        fn verifies_a_function_touched_by_several_hunks_once() {
            let text = Assembly::new().with(FREE_FUNCTION).text();
            let change = modified(
                "src/model.rs",
                vec![
                    hunk(line_of(&text, "#[must_use]"), 1),
                    hunk(line_of(&text, "    value * 2"), 1),
                ],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", &text),
                &configuration(),
            )
            .expect("the change set must discover");

            assert_eq!(qualified(&discovery), vec!["model::double".to_owned()]);
        }

        #[test]
        fn retaining_targets_keeps_only_matching_change_provenance() {
            let text = "pub fn alpha() {}\npub fn beta() {}\n";
            let change = modified("src/model.rs", vec![hunk(1, 2)]);
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");
            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", text),
                &configuration(),
            )
            .expect("both changed functions must discover");
            let alpha = discovery
                .targets()
                .targets()
                .find(|target| target.key().qualified() == "model::alpha")
                .expect("the alpha target must exist")
                .clone();
            let selected = TargetSet::new(vec![alpha]).expect("one target must build");

            let retained = discovery.retain_targets(&selected);

            assert_eq!(qualified(&retained), ["model::alpha"]);
            assert_eq!(retained.changes().len(), 1);
            assert_eq!(
                retained
                    .changes()
                    .first()
                    .expect("one change remains")
                    .target()
                    .key()
                    .qualified(),
                "model::alpha"
            );
            assert_eq!(retained.module_functions().len(), 2);
            assert_eq!(retained.skipped(), discovery.skipped());
        }

        #[test]
        fn preserves_current_and_historical_source_boundary_refusals() {
            let text = Assembly::new().with(FREE_FUNCTION).text();
            let change = modified(
                "src/model.rs",
                vec![hunk(line_of(&text, "    value * 2"), 1)],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            for (current, detail) in [(true, "current refused"), (false, "historical refused")] {
                let mut sources = both("src/model.rs", &text);
                if current {
                    sources.after_failure = Some(SourceReadError::new(detail.to_owned()));
                } else {
                    sources.before_failure = Some(SourceReadError::new(detail.to_owned()));
                }

                let error = discover(&changes, &targets(), &sources, &configuration())
                    .expect_err("a source boundary refusal must remain typed");

                assert!(matches!(error, Error::SourceRead { .. }));
                assert_eq!(error.class(), FailureClass::Tooling);
                assert_eq!(error.to_string(), detail);
            }
        }

        #[test]
        fn retains_the_exact_malformed_current_source_acquisition() {
            let change = modified("src/model.rs", vec![hunk(1, 1)]);
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");
            let mut sources = both("src/model.rs", "pub fn value() {}");
            sources
                .after
                .insert("src/model.rs".to_owned(), "fn {".to_owned());

            let error = discover(&changes, &targets(), &sources, &configuration())
                .expect_err("a malformed current source must refuse");
            let projection = error
                .into_source_projection()
                .expect("classification must retain its exact current acquisition");
            let acquisition = projection
                .acquisitions()
                .as_single()
                .expect("current classification has one acquisition");

            assert_eq!(acquisition.path(), &path("src/model.rs"));
            assert_eq!(acquisition.text(), Some("fn {"));
            assert!(matches!(
                acquisition.calls(),
                AcquiredSourceCalls::Unobserved
            ));
            assert!(matches!(projection.cause(), Error::Classify { .. }));
        }

        #[test]
        fn retains_the_exact_malformed_historical_source_acquisition() {
            let current = "pub fn value() {}";
            let change = modified("src/model.rs", vec![hunk(1, 1)]);
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");
            let mut sources = both("src/model.rs", current);
            sources
                .before
                .insert("src/model.rs".to_owned(), "fn {".to_owned());

            let error = discover(&changes, &targets(), &sources, &configuration())
                .expect_err("a malformed historical source must refuse");
            let projection = error
                .into_source_projection()
                .expect("mapping must retain its exact historical acquisition");
            let acquisition = projection
                .acquisitions()
                .as_single()
                .expect("historical mapping has one acquisition");

            assert_eq!(acquisition.path(), &path("src/model.rs"));
            assert_eq!(acquisition.text(), Some("fn {"));
            assert!(matches!(
                acquisition.calls(),
                AcquiredSourceCalls::Unobserved
            ));
            assert!(matches!(projection.cause(), Error::History { .. }));
        }

        #[test]
        fn retains_current_then_historical_acquisitions_for_mapping_ambiguity() {
            let before = "pub fn run() {}\n";
            let after = "pub fn run() {}\npub fn run() {}\n";
            let change = modified("src/model.rs", vec![hunk(1, 1)]);
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");
            let mut sources = Fixed::default();
            sources
                .before
                .insert("src/model.rs".to_owned(), before.to_owned());
            sources
                .after
                .insert("src/model.rs".to_owned(), after.to_owned());

            let error = discover(&changes, &targets(), &sources, &configuration())
                .expect_err("ambiguous historical mapping must refuse");
            let projection = error
                .into_source_projection()
                .expect("mapping ambiguity must retain both source acquisitions");
            let observed = projection
                .acquisitions()
                .iter()
                .map(|acquisition| (acquisition.path().clone(), acquisition.text()))
                .collect::<Vec<_>>();

            assert_eq!(
                observed,
                [
                    (path("src/model.rs"), Some(after)),
                    (path("src/model.rs"), Some(before)),
                ]
            );
            assert!(matches!(
                projection.cause(),
                Error::History { source }
                    if matches!(source.as_ref(), history::Error::Unmapped { .. })
            ));
        }

        #[test]
        fn keeps_every_contributing_change_as_provenance() {
            let text = Assembly::new().with(FREE_FUNCTION).text();
            let change = modified(
                "src/model.rs",
                vec![
                    hunk(line_of(&text, "#[must_use]"), 1),
                    hunk(line_of(&text, "    value * 2"), 1),
                ],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", &text),
                &configuration(),
            )
            .expect("the change set must discover");

            let sides: Vec<&str> = discovery
                .changes()
                .first()
                .expect("one target must be discovered")
                .contributions()
                .iter()
                .map(|contribution| contribution.side.name())
                .collect();
            assert_eq!(sides, vec!["current", "historical"]);
            let found = discovery
                .changes()
                .first()
                .expect("one target must be discovered");
            let target = discovery
                .targets()
                .targets()
                .next()
                .expect("one target must be selected");
            assert_eq!(found.target(), target);
        }

        #[test]
        fn orders_targets_from_several_files_by_canonical_identity() {
            let free = Assembly::new().with(FREE_FUNCTION).text();
            let methods = Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL).text();
            let mut sources = Fixed::default();
            sources
                .after
                .insert("src/model.rs".to_owned(), free.clone());
            sources
                .before
                .insert("src/model.rs".to_owned(), free.clone());
            sources
                .after
                .insert("src/alpha.rs".to_owned(), methods.clone());
            sources
                .before
                .insert("src/alpha.rs".to_owned(), methods.clone());
            let changes = ChangeSet::new(vec![
                modified(
                    "src/model.rs",
                    vec![hunk(line_of(&free, "    value * 2"), 1)],
                ),
                modified(
                    "src/alpha.rs",
                    vec![hunk(line_of(&methods, "        \"alpha\""), 1)],
                ),
            ])
            .expect("the change set must build");

            let discovery = discover(&changes, &targets(), &sources, &configuration())
                .expect("the change set must discover");

            assert_eq!(
                qualified(&discovery),
                vec!["alpha::Alpha::name".to_owned(), "model::double".to_owned()]
            );
        }

        #[test]
        fn reports_an_honest_empty_selection_for_a_non_rust_change() {
            let changes = ChangeSet::new(vec![modified("docs/PLAN.md", vec![hunk(1, 1)])])
                .expect("the change set must build");

            let discovery = discover(&changes, &targets(), &Fixed::default(), &configuration())
                .expect("a non-Rust change must discover nothing");

            assert!(discovery.is_empty(), "the selection must be empty");
        }

        #[test]
        fn reports_an_empty_selection_for_a_deleted_rust_file_without_hunks() {
            let change = FileChange::new(ChangeKind::Deleted(path("src/model.rs")), Vec::new())
                .expect("the change must build");
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(&changes, &targets(), &Fixed::default(), &configuration())
                .expect("a mode-only deletion must discover nothing");

            assert!(discovery.is_empty());
        }

        #[test]
        fn refuses_an_ambiguous_current_path() {
            let index = ModuleIndex::new(vec![
                target("alpha", "first", "src/model.rs"),
                target("alpha", "second", "src/model.rs"),
            ])
            .expect("distinct targets must index");
            let changes = ChangeSet::new(vec![modified("src/model.rs", vec![hunk(1, 1)])])
                .expect("the change set must build");

            let error = discover(&changes, &index, &Fixed::default(), &configuration())
                .expect_err("an ambiguous current path must refuse");

            assert!(matches!(error, Error::Classify { .. }));
        }

        #[test]
        fn refuses_missing_current_source() {
            let changes = ChangeSet::new(vec![modified("src/model.rs", vec![hunk(1, 1)])])
                .expect("the change set must build");

            let error = discover(&changes, &targets(), &Fixed::default(), &configuration())
                .expect_err("missing current source must refuse");
            let projection = error
                .into_source_projection()
                .expect("missing current source must retain its acquisition");
            let acquisition = projection
                .acquisitions()
                .as_single()
                .expect("missing current source has one acquisition");

            assert_eq!(acquisition.path(), &path("src/model.rs"));
            assert_eq!(acquisition.text(), None);
            assert!(matches!(projection.cause(), Error::Classify { .. }));
        }

        #[test]
        fn refuses_invalid_current_source_for_an_exact_rename() {
            let changes = ChangeSet::new(vec![renamed("src/old.rs", "src/model.rs")])
                .expect("the change set must build");
            let mut sources = Fixed::default();
            sources
                .after
                .insert("src/model.rs".to_owned(), "fn {".to_owned());

            let error = discover(&changes, &targets(), &sources, &configuration())
                .expect_err("invalid current source must refuse");
            let projection = error
                .into_source_projection()
                .expect("invalid current source must retain its acquisition");
            let acquisition = projection
                .acquisitions()
                .as_single()
                .expect("invalid current source has one acquisition");

            assert_eq!(acquisition.path(), &path("src/model.rs"));
            assert_eq!(acquisition.text(), Some("fn {"));
            assert!(matches!(projection.cause(), Error::Spans { .. }));
        }

        #[test]
        fn refuses_an_ambiguous_historical_path() {
            let index = ModuleIndex::new(vec![
                target("alpha", "current", "src/model.rs"),
                target("beta", "old-first", "src/old.rs"),
                target("beta", "old-second", "src/old.rs"),
            ])
            .expect("distinct targets must index");
            let changes = ChangeSet::new(vec![renamed("src/old.rs", "src/model.rs")])
                .expect("the change set must build");

            let error = discover(&changes, &index, &Fixed::default(), &configuration())
                .expect_err("an ambiguous historical path must refuse");

            assert!(matches!(error, Error::Classify { .. }));
        }

        #[test]
        fn uses_the_current_configuration_for_an_unowned_historical_path() {
            let index = ModuleIndex::new(vec![target("alpha", "current", "src/model.rs")])
                .expect("the target must index");
            let changes = ChangeSet::new(vec![renamed("docs/old.rs", "src/model.rs")])
                .expect("the change set must build");

            let discovery = discover(&changes, &index, &Fixed::default(), &configuration())
                .expect("an unowned historical path must use the current configuration");

            assert!(discovery.is_empty());
        }

        #[test]
        fn uses_the_historical_packages_configuration() {
            let index = ModuleIndex::new(vec![
                target("alpha", "current", "src/model.rs"),
                target("beta", "old", "src/old.rs"),
            ])
            .expect("the targets must index");
            let configurations = Configurations::new(vec![
                (
                    PackageName::parse("alpha").expect("the package must parse"),
                    Configuration::new(&["unix"], &[], &[]).expect("the configuration must build"),
                ),
                (
                    PackageName::parse("beta").expect("the package must parse"),
                    Configuration::new(&["windows"], &[], &[])
                        .expect("the configuration must build"),
                ),
            ]);
            let changes = ChangeSet::new(vec![renamed("src/old.rs", "src/model.rs")])
                .expect("the change set must build");

            let discovery = discover(&changes, &index, &Fixed::default(), &configurations)
                .expect("the historical package must use its own configuration");

            assert!(discovery.is_empty());
        }

        #[test]
        fn refuses_a_historical_package_without_a_configuration() {
            let index = ModuleIndex::new(vec![
                target("alpha", "current", "src/model.rs"),
                target("beta", "old", "src/old.rs"),
            ])
            .expect("the targets must index");
            let changes = ChangeSet::new(vec![renamed("src/old.rs", "src/model.rs")])
                .expect("the change set must build");

            let error = discover(&changes, &index, &Fixed::default(), &configuration())
                .expect_err("an unconfigured historical package must refuse");

            assert!(matches!(error, Error::UnconfiguredPackage { .. }));
        }

        #[test]
        fn current_index_retains_a_late_location_failure() {
            let index = ModuleIndex::new(vec![
                target("alpha", "first", "src/model.rs"),
                target("alpha", "second", "src/model.rs"),
            ])
            .expect("distinct targets must index");
            let change = modified("src/model.rs", Vec::new());

            let error = current_index(
                &Outcome::Ignorable,
                &change,
                &index,
                Some("fn run() {}\n"),
                &effective_configuration(),
            )
            .expect_err("a late ambiguous location must refuse");

            assert!(matches!(error, Error::Classify { .. }));
        }

        #[test]
        fn record_deduplicates_one_contribution() {
            let parsed = indexed(&Assembly::new().with(FREE_FUNCTION).text());
            let function = parsed.functions().first().expect("one function must index");
            let change = modified("src/model.rs", vec![hunk(1, 1)]);
            let mut collected = BTreeMap::new();

            record(&mut collected, function, &change, Side::Current)
                .expect("the first contribution must record");
            record(&mut collected, function, &change, Side::Current)
                .expect("the duplicate contribution must deduplicate");

            let contributions = collected
                .values()
                .next()
                .expect("one target must be recorded")
                .contributions();
            assert_eq!(contributions.len(), 1);
        }

        #[test]
        fn record_refuses_an_inactive_target() {
            let parsed = indexed(&Assembly::new().with(CFG_WINDOWS_FUNCTION).text());
            let function = parsed.functions().first().expect("one function must index");
            let change = modified("src/model.rs", vec![hunk(1, 1)]);

            let error = record(&mut BTreeMap::new(), function, &change, Side::Current)
                .expect_err("an inactive target must refuse");

            assert!(matches!(error, Error::Target { .. }));
        }

        #[test]
        fn discovery_retains_a_current_recorder_failure() {
            let text = Assembly::new().with(FREE_FUNCTION).text();
            let change = modified(
                "src/model.rs",
                vec![hunk(line_of(&text, "    value * 2"), 1)],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");
            let mut refuse = |_collected: &mut _, _function: &_, _change: &_, _side: Side| {
                Err(Error::UnconfiguredPackage {
                    package: "injected".to_owned(),
                })
            };

            let error = discover_with(
                &changes,
                &targets(),
                &both("src/model.rs", &text),
                &configuration(),
                &mut refuse,
            )
            .expect_err("a current recorder failure must propagate");

            let projection = error
                .into_source_projection()
                .expect("the current recorder failure must retain its acquisition");
            let acquisition = projection
                .acquisitions()
                .as_single()
                .expect("the current recorder has one acquisition");
            assert_eq!(acquisition.path(), &path("src/model.rs"));
            assert_eq!(acquisition.text(), Some(text.as_str()));
            assert!(matches!(
                projection.cause(),
                Error::UnconfiguredPackage { .. }
            ));
        }

        #[test]
        fn discovery_retains_a_historical_recorder_failure() {
            let before = Assembly::new().with(FREE_FUNCTION).text();
            let after = Assembly::new().with(TYPE_ITEMS).with(FREE_FUNCTION).text();
            let change = modified(
                "src/model.rs",
                vec![hunk(line_of(&before, "    value * 2"), 1)],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");
            let mut sources = Fixed::default();
            sources
                .before
                .insert("src/model.rs".to_owned(), before.clone());
            sources
                .after
                .insert("src/model.rs".to_owned(), after.clone());
            let mut refuse_historical =
                |collected: &mut _, function: &_, selected_change: &_, side| {
                    if side == Side::Historical {
                        return Err(Error::UnconfiguredPackage {
                            package: "injected".to_owned(),
                        });
                    }
                    record(collected, function, selected_change, side)
                };

            let error = discover_with(
                &changes,
                &targets(),
                &sources,
                &configuration(),
                &mut refuse_historical,
            )
            .expect_err("a historical recorder failure must propagate");

            let projection = error
                .into_source_projection()
                .expect("the historical recorder failure must retain both acquisitions");
            let acquisitions = projection
                .acquisitions()
                .iter()
                .map(|acquisition| (acquisition.path().clone(), acquisition.text()))
                .collect::<Vec<_>>();
            assert_eq!(
                acquisitions,
                [
                    (path("src/model.rs"), Some(after.as_str())),
                    (path("src/model.rs"), Some(before.as_str())),
                ]
            );
            assert!(matches!(
                projection.cause(),
                Error::UnconfiguredPackage { .. }
            ));
        }

        #[test]
        fn reports_an_honest_empty_selection_for_a_test_only_change() {
            let text = Assembly::new().with(FREE_FUNCTION).with(TEST_MODULE).text();
            let change = modified(
                "src/model.rs",
                vec![hunk(
                    line_of(&text, "        assert_eq!(super::double(2), 4);"),
                    1,
                )],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", &text),
                &configuration(),
            )
            .expect("a test-only change must discover nothing");

            assert!(discovery.is_empty(), "the selection must be empty");
        }

        #[test]
        fn reports_every_function_the_changed_module_declares() {
            let text = Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL).text();
            let change = modified(
                "src/model.rs",
                vec![hunk(line_of(&text, "        \"alpha\""), 1)],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", &text),
                &configuration(),
            )
            .expect("the change set must discover");

            let declared: Vec<String> = discovery
                .module_functions()
                .iter()
                .map(|entry| entry.0.qualified())
                .collect();
            assert_eq!(
                declared,
                vec![
                    "model::Alpha::helper".to_owned(),
                    "model::Alpha::name".to_owned()
                ],
                "the whole module is reported, not only the target"
            );
        }

        #[test]
        fn records_each_declared_functions_visibility() {
            let text = Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL).text();
            let change = modified(
                "src/model.rs",
                vec![hunk(line_of(&text, "        \"alpha\""), 1)],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", &text),
                &configuration(),
            )
            .expect("the change set must discover");

            let private = discovery
                .module_functions()
                .iter()
                .filter(|entry| entry.1 == Visibility::PrivateImplementation)
                .map(|entry| entry.0.qualified())
                .collect::<Vec<String>>();
            assert_eq!(private, vec!["model::Alpha::helper".to_owned()]);
        }

        #[test]
        fn admits_a_changed_root_binary_entrypoint() {
            let text = "fn main() {\n    let changed = 1;\n}\n";
            let file = "src/main.rs";
            let source =
                |path: &RepositoryPath| (path.to_string() == file).then(|| text.to_owned());
            let effective = effective_configuration();
            let configured = |_package: &PackageName| Some(&effective);
            let index = ModuleIndex::from_sources(
                vec![target("alpha", "alpha", file)],
                &source,
                &source,
                &configured,
            )
            .expect("the binary graph must resolve");
            let changes = ChangeSet::new(vec![modified(file, vec![hunk(2, 1)])])
                .expect("the changed body must be valid");

            let discovery = discover(&changes, &index, &both(file, text), &configuration())
                .expect("a changed root main must retain its parser proof");

            let selected = discovery.targets().targets().collect::<Vec<_>>();
            assert_eq!(selected.len(), 1);
            assert_eq!(
                selected.first().map(|target| target.visibility()),
                Some(Visibility::BinaryEntrypoint)
            );
        }

        #[test]
        fn records_each_declared_functions_explicit_input_shape() {
            let text = Assembly::new().with(NESTED_MODULE).text();
            let change = modified(
                "src/model.rs",
                vec![hunk(line_of(&text, "            3"), 1)],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", &text),
                &configuration(),
            )
            .expect("the change set must discover");

            assert_eq!(
                discovery.module_functions().first().map(|entry| entry.2),
                Some(ExplicitInputs::None)
            );
        }

        #[test]
        fn refuses_a_path_whose_package_has_no_configuration() {
            let text = Assembly::new().with(FREE_FUNCTION).text();
            let change = modified(
                "src/model.rs",
                vec![hunk(line_of(&text, "    value * 2"), 1)],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");
            let empty = Configurations::new(Vec::new());

            let error = discover(&changes, &targets(), &both("src/model.rs", &text), &empty)
                .expect_err("an unconfigured package must fail closed");

            assert!(
                error
                    .to_string()
                    .contains("no recorded build configuration"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_change_whose_historical_source_is_missing() {
            let text = Assembly::new().with(FREE_FUNCTION).text();
            let change = modified(
                "src/model.rs",
                vec![hunk(line_of(&text, "    value * 2"), 1)],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");
            let mut sources = Fixed::default();
            sources.after.insert("src/model.rs".to_owned(), text);

            let error = discover(&changes, &targets(), &sources, &configuration())
                .expect_err("missing historical source must fail closed");

            assert!(
                error.to_string().contains("historical source"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn discovers_a_function_gated_on_an_enabled_default_feature() {
            let text = Assembly::new().with(CFG_FEATURE_FUNCTION).text();
            let change = modified("src/model.rs", vec![hunk(line_of(&text, "    3"), 1)]);
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", &text),
                &configuration(),
            )
            .expect("an enabled feature must not refuse");

            assert_eq!(qualified(&discovery), vec!["model::when_extra".to_owned()]);
        }

        #[test]
        fn reports_both_sides_of_a_changed_raw_identifier_as_skipped() {
            let text = "pub fn r#type() {}\n";
            let change = modified("src/model.rs", vec![hunk(1, 1)]);
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", text),
                &configuration(),
            )
            .expect("a parser-confirmed raw identifier must be admissible");

            let description = "function model::r#type has an unsupported identity: src/model.rs names an unusable function name r#type: identifier is malformed: character '#' is not allowed in an identifier".to_owned();
            let span = span_of(text, "pub fn r#type() {}");
            assert!(discovery.is_empty());
            assert!(discovery.module_functions().is_empty());
            assert_eq!(
                discovery.skipped(),
                [
                    SkippedConstruct {
                        path: path("src/model.rs"),
                        side: Side::Current,
                        description: description.clone(),
                        span: span.clone(),
                    },
                    SkippedConstruct {
                        path: path("src/model.rs"),
                        side: Side::Historical,
                        description,
                        span,
                    },
                ]
            );
        }

        #[test]
        fn selects_a_supported_sibling_beside_a_non_ascii_function() {
            let text = "pub fn caf\u{e9}() {}\npub fn run() {}\n";
            let change = modified("src/model.rs", vec![hunk(1, 2)]);
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", text),
                &configuration(),
            )
            .expect("one unsupported identity must not hide its supported sibling");

            let description = "function model::caf\u{e9} has an unsupported identity: src/model.rs names an unusable function name caf\u{e9}: identifier is malformed: character '\u{e9}' is not allowed in an identifier".to_owned();
            let span = span_of(text, "pub fn caf\u{e9}() {}");
            let declared: Vec<String> = discovery
                .module_functions()
                .iter()
                .map(|entry| entry.0.qualified())
                .collect();
            assert_eq!(qualified(&discovery), vec!["model::run".to_owned()]);
            assert_eq!(declared, vec!["model::run".to_owned()]);
            assert_eq!(
                discovery.skipped(),
                [
                    SkippedConstruct {
                        path: path("src/model.rs"),
                        side: Side::Current,
                        description: description.clone(),
                        span: span.clone(),
                    },
                    SkippedConstruct {
                        path: path("src/model.rs"),
                        side: Side::Historical,
                        description,
                        span,
                    },
                ]
            );
        }

        #[test]
        fn reports_both_sides_of_an_unsupported_logical_module_as_skipped() {
            let text = "pub fn run() {}\n";
            let change = modified("src/model.rs", vec![hunk(1, 1)]);
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &unsupported_targets(text),
                &both("src/model.rs", text),
                &configuration(),
            )
            .expect("an unsupported logical module must be admissible");

            let description = "logical module r#model has an unsupported identity".to_owned();
            let span = span_of(text, "pub fn run() {}");
            assert!(discovery.is_empty());
            assert!(discovery.module_functions().is_empty());
            assert_eq!(
                discovery.skipped(),
                [
                    SkippedConstruct {
                        path: path("src/model.rs"),
                        side: Side::Current,
                        description: description.clone(),
                        span: span.clone(),
                    },
                    SkippedConstruct {
                        path: path("src/model.rs"),
                        side: Side::Historical,
                        description,
                        span,
                    },
                ]
            );
        }

        #[test]
        fn reports_a_function_in_a_raw_inline_module_as_skipped_on_both_sides() {
            let text = "mod r#type {\n    pub fn run() {}\n}\n";
            let change = modified("src/model.rs", vec![hunk(2, 1)]);
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", text),
                &configuration(),
            )
            .expect("a function in a parser-confirmed raw module must be admissible");

            let description = "function model::r#type::run has an unsupported identity: src/model.rs names an unusable module component r#type: identifier is malformed: character '#' is not allowed in an identifier".to_owned();
            let span = span_of(text, "pub fn run() {}");
            assert!(discovery.is_empty());
            assert!(discovery.module_functions().is_empty());
            assert_eq!(
                discovery.skipped(),
                [
                    SkippedConstruct {
                        path: path("src/model.rs"),
                        side: Side::Current,
                        description: description.clone(),
                        span: span.clone(),
                    },
                    SkippedConstruct {
                        path: path("src/model.rs"),
                        side: Side::Historical,
                        description,
                        span,
                    },
                ]
            );
        }

        #[test]
        fn reports_an_empty_selection_for_a_struct_only_change() {
            let text = Assembly::new().with(RECORD_STRUCT).text();
            let change = modified(
                "src/model.rs",
                vec![hunk(line_of(&text, "    pub value: u8,"), 1)],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", &text),
                &configuration(),
            )
            .expect("a struct-only change must be admissible");

            assert!(discovery.is_empty(), "the selection must be empty");
            assert_eq!(
                discovery.skipped(),
                structural_skips(span_of(&text, RECORD_STRUCT))
            );
        }

        #[test]
        fn selects_only_the_function_in_a_mixed_struct_and_function_change() {
            let text = Assembly::new()
                .with(RECORD_STRUCT)
                .with(FREE_FUNCTION)
                .text();
            let change = modified(
                "src/model.rs",
                vec![
                    hunk(line_of(&text, "    pub value: u8,"), 1),
                    hunk(line_of(&text, "    value * 2"), 1),
                ],
            );
            let changes = ChangeSet::new(vec![change]).expect("the change set must build");

            let discovery = discover(
                &changes,
                &targets(),
                &both("src/model.rs", &text),
                &configuration(),
            )
            .expect("a mixed change must be admissible");

            assert_eq!(qualified(&discovery), vec!["model::double".to_owned()]);
            assert_eq!(
                discovery.skipped(),
                structural_skips(span_of(&text, RECORD_STRUCT))
            );
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "generated valid source and model identities must remain constructible"
)]
mod proptests {
    mod discover {
        use super::super::{Error, Side, record};
        use crate::cargo::Location;
        use crate::discover::spans::FileIndex;
        use crate::model::function::{
            CargoTarget, ModulePath, PackageName, TargetKind, TargetName, Visibility,
        };
        use crate::model::repository::RepositoryPath;
        use crate::model::selector::{ChangeKind, FileChange, Hunk, LineSpan};
        use crate::source::config::Configuration;
        use core::num::NonZeroU32;
        use proptest::prelude::*;
        use std::collections::BTreeMap;

        proptest! {
            #[test]
            fn changed_root_main_keeps_its_parser_proof(value in any::<u8>()) {
                let file = RepositoryPath::parse("src/main.rs")
                    .expect("the root binary path must parse");
                let source = format!("fn main() {{ let value = {value}; }}\n");
                let location = Location {
                    target: CargoTarget {
                        package: PackageName::parse("alpha").expect("the package must parse"),
                        name: TargetName::parse("alpha").expect("the target must parse"),
                        kind: TargetKind::Binary,
                    },
                    module: ModulePath::default().into(),
                };
                let configuration = Configuration::new(&["unix"], &[], &[])
                    .expect("the configuration must build");
                let index = FileIndex::parse(&source, file.clone(), location.clone(), &configuration)
                    .expect("the root binary must index");
                let function = index.functions().first().expect("main must be indexed");
                let line = LineSpan::Present {
                    start: NonZeroU32::MIN,
                    count: NonZeroU32::MIN,
                };
                let hunk = Hunk::new(line, line).expect("the changed line must be valid");
                let change = FileChange::new(ChangeKind::Modified(file), vec![hunk])
                    .expect("the binary change must be valid");
                let mut collected = BTreeMap::new();

                record(&mut collected, function, &change, Side::Current)
                    .expect("parser-proven root main must be admitted");
                record(&mut collected, function, &change, Side::Current)
                    .expect("the repeated contribution must deduplicate");
                record(&mut collected, function, &change, Side::Historical)
                    .expect("the other side must retain distinct provenance");

                let target = collected
                    .get(&function.id.key)
                    .expect("the changed function must be collected")
                    .target();
                prop_assert_eq!(target.visibility(), Visibility::BinaryEntrypoint);
                prop_assert_eq!(
                    collected.get(&function.id.key)
                        .expect("the changed function must remain collected")
                        .contributions().len(),
                    2,
                );

                let inactive_source = format!(
                    "#[cfg(windows)] fn helper() {{ let value = {value}; }}\n"
                );
                let inactive_index = FileIndex::parse(
                    &inactive_source,
                    RepositoryPath::parse("src/main.rs").expect("the path must parse"),
                    location,
                    &configuration,
                ).expect("the inactive function must index");
                let inactive = inactive_index.functions().first()
                    .expect("the inactive function must be indexed");
                let error = record(&mut BTreeMap::new(), inactive, &change, Side::Current)
                    .expect_err("an inactive target must refuse");
                let refused = matches!(error, Error::Target { .. });
                prop_assert!(refused);
            }
        }
    }
}
