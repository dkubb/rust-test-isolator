//! Historical-to-current function mapping (ARCHITECTURE
//! Section 7.4).
//!
//! A change's before side names functions that may no longer sit
//! where they did. Each historical function a before-side hunk touches
//! is related to a current function by structured module, owner, and
//! item identity through the ratified Stage 0.4 mapper; line numbers
//! are corroborating evidence only and never decide.
//!
//! Git's rename information is retained as the choice of current file:
//! a function whose file moved is mapped against the current file the
//! rename names, so the file-level module path of its new home is the
//! one it acquires. Module renames *inside* a file have no Git record
//! at all, so the mapper is given no substitutions to apply; an
//! in-file move the supported identity cannot express is refused with
//! every candidate rather than guessed.
//!
//! Deleted functions and recognized non-targeting constructs remain
//! skipped historical evidence. Moves with competing candidates still
//! fail closed. The tool never verifies a nearby function as a
//! fallback.

#![expect(
    clippy::implicit_return,
    reason = "the mapper uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible mapping is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the mapping pipeline from historical hunk to current identity"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each mapping step is one named single-call helper so the rules stay reviewable"
)]

use crate::cargo::{self, ModuleIndex};
use crate::discover::classify::{self, Skipped, byte_range};
use crate::discover::spans::{self, FileIndex, FunctionProjection, IndexedFunction};
use crate::failure::FailureClass;
use crate::git::blob::SourceProjectionFailure;
use crate::model::function::CfgActivity;
use crate::model::repository::RepositoryPath;
use crate::model::selector::{ChangeKind, FileChange};
use crate::source::config::{Activity, Configuration};
use crate::source::index::{Entry, Function, Identity};
use crate::source::intersect::{Lines, selects, selects_function};
use crate::source::mapping::{ExactCarriers, Outcome as MappingOutcome, map_function};
use core::error;
use core::fmt;
use core::iter::once;
use core::ops::Range;

/// One failure while mapping a historical function.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the mapping refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The workspace context could not place the historical path.
    Location {
        /// The underlying workspace failure.
        source: cargo::Error,
    },
    /// The historical file did not lift into model identity.
    Spans {
        /// The underlying lifting failure.
        source: spans::Error,
    },
    /// A historical hunk names lines the historical source does not
    /// have.
    Hunk {
        /// The underlying conversion failure.
        source: Box<classify::Error>,
    },
    /// A changed historical function matches candidates that identity
    /// cannot select uniquely.
    Unmapped {
        /// The historical function's owner-qualified rendering.
        qualified: String,
        /// Every candidate's owner-qualified rendering.
        candidates: Vec<String>,
    },
    /// The before-side source of a change that has one was not
    /// supplied.
    MissingSource {
        /// The file whose historical source is missing.
        file: RepositoryPath,
    },
}

/// Which successfully acquired source sides causally contributed to one
/// historical-mapping refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CausalError {
    /// The refusal occurred while consuming only the historical source.
    Historical {
        /// The unchanged historical-mapping refusal.
        source: Error,
    },
    /// The refusal occurred while comparing historical and current source.
    CurrentAndHistorical {
        /// The unchanged historical-mapping refusal.
        source: Error,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Location { source } => source.class(),
            Self::Spans { source } => source.class(),
            Self::Hunk { source } => source.class(),
            Self::Unmapped { .. } | Self::MissingSource { .. } => FailureClass::Discovery,
        }
    }

    /// Separates successful source acquisitions retained by a later location
    /// refusal, or returns this ordinary mapping refusal unchanged.
    pub(crate) fn into_source_projection(self) -> Result<SourceProjectionFailure<Self>, Self> {
        match self {
            Self::Location { source } => match source.into_source_projection() {
                Ok(projection) => {
                    let (acquisitions, cause) = projection.into_parts();
                    Ok(acquisitions.refused(Self::Location { source: cause }))
                }
                Err(ordinary_source) => Err(Self::Location {
                    source: ordinary_source,
                }),
            },
            Self::Hunk { source } => match source.into_source_projection() {
                Ok(projection) => {
                    let (acquisitions, cause) = projection.into_parts();
                    Ok(acquisitions.refused(Self::Hunk {
                        source: Box::new(cause),
                    }))
                }
                Err(ordinary_source) => Err(Self::Hunk {
                    source: Box::new(ordinary_source),
                }),
            },
            ordinary
            @ (Self::Spans { .. } | Self::Unmapped { .. } | Self::MissingSource { .. }) => {
                Err(ordinary)
            }
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Location { source } => write!(f, "{source}"),
            Self::Spans { source } => write!(f, "{source}"),
            Self::Hunk { source } => write!(f, "{source}"),
            Self::Unmapped {
                qualified,
                candidates,
            } => write!(
                f,
                "historical function {qualified} maps ambiguously to: {}",
                candidates.join(", ")
            ),
            Self::MissingSource { file } => {
                write!(f, "the historical source of {file} was not supplied")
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
            Self::Location { source } => Some(source),
            Self::Spans { source } => Some(source),
            Self::Hunk { source } => Some(source.as_ref()),
            Self::Unmapped { .. } | Self::MissingSource { .. } => None,
        }
    }
}

impl From<cargo::Error> for Error {
    #[inline]
    fn from(source: cargo::Error) -> Self {
        Self::Location { source }
    }
}

impl From<spans::Error> for Error {
    #[inline]
    fn from(source: spans::Error) -> Self {
        Self::Spans { source }
    }
}

impl From<classify::Error> for Error {
    #[inline]
    fn from(source: classify::Error) -> Self {
        Self::Hunk {
            source: Box::new(source),
        }
    }
}

/// The mapped current functions and skipped historical constructs of
/// one file change.
#[expect(
    clippy::exhaustive_structs,
    reason = "historical mapping is exactly its current targets and skipped evidence"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    /// The mapped functions, in discovery order.
    pub functions: Vec<IndexedFunction>,
    /// The skipped constructs, in discovery order.
    pub skipped: Vec<Skipped>,
}

/// The current functions one change's historical side selects.
///
/// `before` is the before-side text of the path, or `None` when the
/// change has no before side; `current` is the parsed current file the
/// change's after side names, or `None` when the path has no current
/// version.
///
/// # Errors
///
/// Returns a refusal when the historical path cannot be placed, the
/// historical file does not index, a hunk names lines the historical
/// source does not have, a raw-to-projection correspondence is corrupt, or a
/// touched function maps ambiguously.
#[inline]
pub fn map(
    change: &FileChange,
    index: &ModuleIndex,
    before: Option<&str>,
    current: Option<&FileIndex>,
    configuration: &Configuration,
) -> Result<Mapping, Error> {
    map_causally(change, index, before, current, configuration).map_err(|failure| match failure {
        CausalError::Historical { source } | CausalError::CurrentAndHistorical { source } => source,
    })
}

/// Maps one historical side while retaining which acquired source sides caused
/// a refusal.
pub(crate) fn map_causally(
    change: &FileChange,
    index: &ModuleIndex,
    before: Option<&str>,
    current: Option<&FileIndex>,
    configuration: &Configuration,
) -> Result<Mapping, CausalError> {
    let Some(path) = historical_path(change) else {
        return Ok(Mapping {
            functions: Vec::new(),
            skipped: Vec::new(),
        });
    };
    let Some(location) = index
        .locate(path)
        .map_err(|source| CausalError::Historical {
            source: Error::from(source),
        })?
    else {
        return Ok(Mapping {
            functions: Vec::new(),
            skipped: Vec::new(),
        });
    };
    if change.hunks().is_empty() {
        return Ok(Mapping {
            functions: Vec::new(),
            skipped: Vec::new(),
        });
    }
    let text = before.ok_or_else(|| CausalError::Historical {
        source: Error::MissingSource { file: path.clone() },
    })?;
    let parsed =
        FileIndex::parse(text, path.clone(), location, configuration).map_err(|source| {
            CausalError::Historical {
                source: Error::from(source),
            }
        })?;
    map_hunks_causally(change, path, text, &parsed, current)
}

/// Maps every historical hunk through one already parsed file index.
#[cfg(test)]
fn map_hunks(
    change: &FileChange,
    path: &RepositoryPath,
    text: &str,
    parsed: &FileIndex,
    current: Option<&FileIndex>,
) -> Result<Mapping, Error> {
    map_hunks_causally(change, path, text, parsed, current).map_err(|failure| match failure {
        CausalError::Historical { source } | CausalError::CurrentAndHistorical { source } => source,
    })
}

/// Maps already parsed historical hunks while distinguishing failures before
/// and after the current file is consulted.
fn map_hunks_causally(
    change: &FileChange,
    path: &RepositoryPath,
    text: &str,
    parsed: &FileIndex,
    current: Option<&FileIndex>,
) -> Result<Mapping, CausalError> {
    let lines = Lines::new(text);
    let mut mapped: Vec<IndexedFunction> = Vec::new();
    let mut skipped: Vec<Skipped> = Vec::new();
    for hunk in change.hunks() {
        let range =
            byte_range(&lines, hunk.before(), path).map_err(|source| CausalError::Historical {
                source: Error::from(source),
            })?;
        let (functions, constructs) =
            touched(parsed, &range).map_err(|source| CausalError::Historical { source })?;
        for construct in constructs {
            if !skipped.contains(&construct) {
                skipped.push(construct);
            }
        }
        for historical in functions {
            match related(historical, current)
                .map_err(|source| CausalError::CurrentAndHistorical { source })?
            {
                Related::Mapped(function) => {
                    if !mapped.iter().any(|chosen| chosen.id.key == function.id.key) {
                        mapped.push(*function);
                    }
                }
                Related::Skipped(construct) => {
                    if !skipped.contains(&construct) {
                        skipped.push(construct);
                    }
                }
            }
        }
    }
    Ok(Mapping {
        functions: mapped,
        skipped,
    })
}

/// The path the change's before side names, or `None` for an addition,
/// which has no before side.
const fn historical_path(change: &FileChange) -> Option<&RepositoryPath> {
    match change.kind() {
        ChangeKind::Added(_) => None,
        ChangeKind::Deleted(path) | ChangeKind::Modified(path) => Some(path),
        ChangeKind::Renamed(rename) => Some(rename.from()),
    }
}

/// The historical functions and recognized non-targeting constructs
/// one changed byte range touches.
fn touched<'index>(
    parsed: &'index FileIndex,
    range: &Range<usize>,
) -> Result<(Vec<&'index Function>, Vec<Skipped>), Error> {
    let mut selected = Vec::new();
    let mut skipped = Vec::new();
    for entry in parsed.raw().entries() {
        match entry {
            Entry::Function(function) => {
                if selects_function(function, range) {
                    match parsed.projection(function)? {
                        FunctionProjection::Lifted(_) => selected.push(function),
                        FunctionProjection::Unsupported(unsupported) => {
                            skipped.push(Skipped {
                                description: unsupported.description.clone(),
                                span: unsupported.span.clone(),
                            });
                        }
                    }
                }
            }
            Entry::TestModule { .. } => {}
            Entry::ModuleIdentity { span, description }
            | Entry::ModuleLevel { span, description } => {
                if selects(span, range) {
                    skipped.push(Skipped {
                        description: description.clone(),
                        span: span.clone(),
                    });
                }
            }
            Entry::Macro { span } => {
                if selects(span, range) {
                    skipped.push(Skipped {
                        description: "macro definition or invocation".to_owned(),
                        span: span.clone(),
                    });
                }
            }
        }
    }
    Ok((selected, skipped))
}

/// One mapping result for a touched historical function.
enum Related {
    /// The historical function has one current target.
    Mapped(Box<IndexedFunction>),
    /// The historical function has no current target.
    Skipped(Skipped),
}

/// The current function one historical function maps to, or the skip
/// carried by a deleted or inactive function.
fn related(historical: &Function, current: Option<&FileIndex>) -> Result<Related, Error> {
    let skipped = || {
        Related::Skipped(Skipped {
            description: format!("deleted function {}", historical.identity.qualified()),
            span: historical.span.clone(),
        })
    };
    let Some(file) = current else {
        return Ok(skipped());
    };
    match map_function(historical, file.raw(), &[]) {
        MappingOutcome::Deleted { .. } => Ok(skipped()),
        MappingOutcome::Ambiguous { candidates, .. } => Err(Error::Unmapped {
            qualified: historical.identity.qualified(),
            candidates: candidates.iter().map(Identity::qualified).collect(),
        }),
        MappingOutcome::Mapped { carriers, .. } => mapped(file, historical, &carriers),
    }
}

/// Projects one mapping-proven current identity into its exact current state.
fn mapped(
    file: &FileIndex,
    historical: &Function,
    carriers: &ExactCarriers,
) -> Result<Related, Error> {
    let candidate = unique_candidate(historical, carriers)?;
    match file.projection(candidate)? {
        FunctionProjection::Lifted(found) => match found.activity {
            CfgActivity::Active => Ok(Related::Mapped(Box::new(found.clone()))),
            CfgActivity::Inactive { .. } | CfgActivity::Unsupported { .. } => {
                Ok(Related::Skipped(Skipped {
                    description: format!(
                        "function {} is {}",
                        found.id.key.qualified(),
                        found.activity.describe()
                    ),
                    span: historical.span.clone(),
                }))
            }
        },
        FunctionProjection::Unsupported(unsupported) => Ok(Related::Skipped(Skipped {
            description: unsupported.description.clone(),
            span: historical.span.clone(),
        })),
    }
}

/// Selects the sole raw carrier of a mapping-proven current identity.
///
/// A singleton is already structurally unique and retains downstream inactive
/// and unsupported skip behavior. When cfg-exclusive declarations share the
/// identity, only proven-inactive carriers are excluded; zero or several
/// remaining carriers refuse with every candidate's activity as evidence.
fn unique_candidate<'index>(
    historical: &Function,
    carriers: &'index ExactCarriers,
) -> Result<&'index Function, Error> {
    let (first, rest) = carriers.split();
    if rest.is_empty() {
        return Ok(first);
    }
    let candidates = once(first).chain(rest.iter());
    let viable: Vec<&Function> = candidates
        .clone()
        .filter(|candidate| candidate.activity != Activity::Inactive)
        .collect();
    if let [candidate] = viable.as_slice() {
        return Ok(candidate);
    }
    Err(Error::Unmapped {
        qualified: historical.identity.qualified(),
        candidates: candidates
            .map(|candidate| {
                let activity = match candidate.activity {
                    Activity::Active => "active",
                    Activity::Inactive => "inactive",
                    Activity::Unknown => "unknown",
                };
                format!("{} ({activity})", candidate.identity.qualified())
            })
            .collect(),
    })
}

#[cfg(test)]
/// Mapping tests: the current identity each historical change reaches
/// and the moves that fail closed, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::panic,
    reason = "let-else destructuring in tests refuses with a panic by design"
)]
mod tests {
    pub(in crate::discover::history) mod support {
        use crate::cargo::{ModuleIndex, SourceTarget};
        use crate::discover::spans::FileIndex;
        use crate::model::function::{CargoTarget, PackageName, TargetKind, TargetName};
        use crate::model::repository::RepositoryPath;
        use crate::model::selector::{ChangeKind, FileChange, Hunk, LineSpan};
        use crate::source::config::Configuration;
        use core::num::NonZeroU32;

        pub(in crate::discover::history) const HISTORICAL_PLATFORM: &str =
            "fn platform() -> u8 {\n    0\n}\n";
        pub(in crate::discover::history) const UNIX_PLATFORM: &str =
            "#[cfg(unix)]\nfn platform() -> u8 {\n    1\n}\n";
        pub(in crate::discover::history) const NON_UNIX_PLATFORM: &str =
            "#[cfg(not(unix))]\nfn platform() -> u8 {\n    2\n}\n";

        /// One canonical repository path.
        fn path(text: &str) -> RepositoryPath {
            RepositoryPath::parse(text).expect("the fixed path must parse")
        }

        /// An evaluation set choosing the requested side of `cfg(unix)`.
        pub(in crate::discover::history) fn platform_configuration(unix: bool) -> Configuration {
            let names: &[&str] = if unix { &["unix"] } else { &[] };
            Configuration::new(names, &[], &[]).expect("the platform configuration must build")
        }

        /// The library target owning the cfg-carrier fixture.
        pub(in crate::discover::history) fn targets(configuration: &Configuration) -> ModuleIndex {
            let target = SourceTarget {
                target: CargoTarget {
                    package: PackageName::parse("alpha").expect("the package must parse"),
                    name: TargetName::parse("alpha").expect("the target must parse"),
                    kind: TargetKind::Library,
                },
                root: path("src/lib.rs"),
            };
            let source = |file: &RepositoryPath| match file.to_string().as_str() {
                "src/lib.rs" => Some("mod model;".to_owned()),
                "src/model.rs" => Some(String::new()),
                _ => None,
            };
            let configured = |_package: &PackageName| Some(configuration);
            ModuleIndex::from_sources(vec![target], &source, &source, &configured)
                .expect("the fixture graph must resolve")
        }

        /// The parsed current file under one explicit cfg evaluation set.
        pub(in crate::discover::history) fn current_with_configuration(
            text: &str,
            configuration: &Configuration,
        ) -> FileIndex {
            let index = targets(configuration);
            let file = path("src/model.rs");
            FileIndex::parse(
                text,
                file.clone(),
                index
                    .locate(&file)
                    .expect("the path must locate")
                    .expect("the library must claim the path"),
                configuration,
            )
            .expect("the current file must index")
        }

        /// A current file whose parser-valid raw module path is outside the
        /// supported identity model.
        pub(in crate::discover::history) fn unsupported_current_with_configuration(
            text: &str,
            configuration: &Configuration,
        ) -> FileIndex {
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
            let configured = |_package: &PackageName| Some(configuration);
            let index = ModuleIndex::from_sources(vec![target], &source, &source, &configured)
                .expect("the extended module graph must resolve");
            let file = path("src/model.rs");
            FileIndex::parse(
                text,
                file.clone(),
                index
                    .locate(&file)
                    .expect("the path must locate")
                    .expect("the library must claim the path"),
                configuration,
            )
            .expect("the unsupported current file must index")
        }

        /// The cfg-exclusive current carriers in the requested source order.
        pub(in crate::discover::history) fn platform_twins(reverse: bool) -> String {
            if reverse {
                format!("{NON_UNIX_PLATFORM}{UNIX_PLATFORM}")
            } else {
                format!("{UNIX_PLATFORM}{NON_UNIX_PLATFORM}")
            }
        }

        /// The before-side body change used by every platform-carrier case.
        pub(in crate::discover::history) fn platform_change() -> FileChange {
            let side = LineSpan::Present {
                start: NonZeroU32::new(2).expect("the body line is positive"),
                count: NonZeroU32::new(1).expect("the hunk touches one line"),
            };
            FileChange::new(
                ChangeKind::Modified(path("src/model.rs")),
                vec![Hunk::new(side, side).expect("the hunk must build")],
            )
            .expect("the change must build")
        }
    }

    mod map {
        use crate::cargo::{self, ModuleIndex, SourceTarget};
        use crate::discover::classify::{self, Skipped};
        use crate::discover::history::tests::support::{
            HISTORICAL_PLATFORM, NON_UNIX_PLATFORM, UNIX_PLATFORM, current_with_configuration,
            platform_change, platform_configuration, platform_twins, targets as platform_targets,
        };
        use crate::discover::history::{Error, Mapping, map, map_hunks};
        use crate::discover::spans::{self, FileIndex};
        use crate::failure::FailureClass;
        use crate::model::function::{CargoTarget, PackageName, TargetKind, TargetName};
        use crate::model::repository::RepositoryPath;
        use crate::model::selector::{
            ChangeKind, FileChange, Hunk, LineSpan, Rename, SimilarityScore,
        };
        use crate::source::config::Configuration;
        use crate::source::index;
        use core::error::Error as _;
        use core::num::NonZeroU32;
        use core::ops::Range;
        use fixture_harness::source::{
            ALPHA_IMPL, API_MODULE, Assembly, CFG_WINDOWS_FUNCTION, FREE_FUNCTION,
            MACRO_DEFINITION, SERVICE_MODULE, TEST_MODULE, TYPE_ITEMS,
        };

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
                "src/lib.rs" => Some("mod model; mod old;".to_owned()),
                "src/model.rs" | "src/old.rs" => Some(String::new()),
                _ => None,
            };
            let configuration = configuration();
            let configured = |_package: &PackageName| Some(&configuration);
            ModuleIndex::from_sources(vec![target], &source, &source, &configured)
                .expect("the graph must resolve")
        }

        /// The evaluation set every test maps under.
        fn configuration() -> Configuration {
            Configuration::new(&["unix"], &[], &[]).expect("the configuration must build")
        }

        /// One canonical repository path.
        fn path(text: &str) -> RepositoryPath {
            RepositoryPath::parse(text).expect("the path must parse")
        }

        /// One hunk that changes `count` lines starting at `start` on
        /// both sides.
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

        /// The parsed current file at `src/model.rs`.
        fn current(text: &str) -> FileIndex {
            FileIndex::parse(
                text,
                path("src/model.rs"),
                targets()
                    .locate(&path("src/model.rs"))
                    .expect("the path must locate")
                    .expect("the library must claim the path"),
                &configuration(),
            )
            .expect("the current file must index")
        }

        /// One parsed current file owned by a parser-valid logical module
        /// outside the supported identity model.
        fn unsupported_current(text: &str) -> FileIndex {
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
            let configuration = configuration();
            let configured = |_package: &PackageName| Some(&configuration);
            let index = ModuleIndex::from_sources(vec![target], &source, &source, &configured)
                .expect("the extended module graph must resolve");
            let file = path("src/model.rs");
            FileIndex::parse(
                text,
                file.clone(),
                index
                    .locate(&file)
                    .expect("the path must locate")
                    .expect("the library must claim the path"),
                &configuration,
            )
            .expect("the current file must index")
        }

        /// One modification of `src/model.rs` carrying the given hunks.
        fn modified(hunks: Vec<Hunk>) -> FileChange {
            FileChange::new(ChangeKind::Modified(path("src/model.rs")), hunks)
                .expect("the change must build")
        }

        /// The qualified renderings of the mapped functions.
        fn qualified(mapped: &Mapping) -> Vec<String> {
            mapped
                .functions
                .iter()
                .map(|function| function.id.key.qualified())
                .collect()
        }

        #[test]
        fn error_variants_retain_their_classes_sources_and_renderings() {
            let errors = [
                Error::from(cargo::Error::DuplicateTarget {
                    target: "alpha".to_owned(),
                }),
                Error::from(spans::Error::Index {
                    file: path("src/model.rs"),
                    source: index::Error::Parse {
                        message: "broken".to_owned(),
                    },
                }),
                Error::from(classify::Error::MissingSource {
                    file: path("src/model.rs"),
                }),
                Error::Unmapped {
                    qualified: "model::run".to_owned(),
                    candidates: vec!["model::run".to_owned()],
                },
                Error::MissingSource {
                    file: path("src/model.rs"),
                },
            ];
            for (position, error) in errors.into_iter().enumerate() {
                assert_eq!(error.class(), FailureClass::Discovery);
                assert_eq!(error.source().is_some(), position < 3);
                assert!(!error.to_string().is_empty());
            }
        }

        #[test]
        fn impl_headers_map_siblings_without_widening_method_body_selection() {
            let source = "impl Convert<&Input> for Target {\n    fn first() -> u8 {\n        1\n    }\n    fn second() -> u8 {\n        2\n    }\n}\n";
            for (line, names) in [(1, vec!["first", "second"]), (3, vec!["first"])] {
                let result = map(
                    &modified(vec![hunk(line, 1)]),
                    &targets(),
                    Some(source),
                    Some(&current(source)),
                    &configuration(),
                )
                .expect("the historical impl change must map");
                let expected = names
                    .into_iter()
                    .map(|name| format!("model::<Convert<&Input> for Target>::{name}"))
                    .collect::<Vec<_>>();
                assert_eq!(qualified(&result), expected);
                assert!(result.skipped.is_empty());
            }
        }

        #[test]
        fn lifetime_header_changes_record_the_old_exact_owner_as_deleted() {
            let before =
                "impl Convert<&Input> for Target {\n    fn first() {}\n    fn second() {}\n}\n";
            let after = before.replace("impl Convert<&Input>", "impl<'a> Convert<&'a Input>");
            let result = map(
                &modified(vec![hunk(1, 1)]),
                &targets(),
                Some(before),
                Some(&current(&after)),
                &configuration(),
            )
            .expect("changed lifetime ownership must map explicitly");
            assert!(result.functions.is_empty());
            assert_eq!(
                result
                    .skipped
                    .iter()
                    .map(|skip| skip.description.as_str())
                    .collect::<Vec<_>>(),
                [
                    "deleted function <Convert<&Input> for Target>::first",
                    "deleted function <Convert<&Input> for Target>::second"
                ]
            );
        }

        #[test]
        fn maps_a_changed_function_onto_its_current_identity() {
            let before = Assembly::new().with(FREE_FUNCTION).text();
            let after = Assembly::new().with(TYPE_ITEMS).with(FREE_FUNCTION).text();
            let change = modified(vec![hunk(line_of(&before, "    value * 2"), 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(&before),
                Some(&current(&after)),
                &configuration(),
            )
            .expect("the historical function must map");

            assert_eq!(qualified(&mapped), vec!["model::double".to_owned()]);
        }

        #[test]
        fn cfg_exclusive_twins_select_the_current_platform_carrier() {
            let change = platform_change();
            for unix in [true, false] {
                let configuration = platform_configuration(unix);
                let after = platform_twins(false);

                let mapped = map(
                    &change,
                    &platform_targets(&configuration),
                    Some(HISTORICAL_PLATFORM),
                    Some(&current_with_configuration(&after, &configuration)),
                    &configuration,
                )
                .expect("the sole current-platform carrier must map");

                let [selected] = mapped.functions.as_slice() else {
                    panic!("exactly one platform carrier must map: {mapped:?}");
                };
                assert_eq!(selected.id.key.qualified(), "model::platform");
                assert_eq!(
                    after.get(selected.span.clone()),
                    Some(if unix {
                        UNIX_PLATFORM.trim_end()
                    } else {
                        NON_UNIX_PLATFORM.trim_end()
                    })
                );
            }
        }

        #[test]
        fn cfg_twins_with_no_viable_carrier_refuse_with_activity_evidence() {
            let configuration = platform_configuration(false);
            let after = "#[cfg(unix)]\nfn platform() -> u8 { 1 }\n\
                         #[cfg(windows)]\nfn platform() -> u8 { 2 }\n";
            let change = platform_change();

            let error = map(
                &change,
                &platform_targets(&configuration),
                Some(HISTORICAL_PLATFORM),
                Some(&current_with_configuration(after, &configuration)),
                &configuration,
            )
            .expect_err("two proven-inactive carriers must refuse");

            assert_eq!(
                error,
                Error::Unmapped {
                    qualified: "platform".to_owned(),
                    candidates: vec![
                        "platform (inactive)".to_owned(),
                        "platform (inactive)".to_owned(),
                    ],
                }
            );
        }

        #[test]
        fn cfg_twins_with_several_viable_carriers_refuse_with_activity_evidence() {
            let configuration = platform_configuration(true);
            let after = "fn platform() -> u8 { 1 }\nfn platform() -> u8 { 2 }\n";
            let change = platform_change();

            let error = map(
                &change,
                &platform_targets(&configuration),
                Some(HISTORICAL_PLATFORM),
                Some(&current_with_configuration(after, &configuration)),
                &configuration,
            )
            .expect_err("two active carriers must refuse");

            assert_eq!(
                error,
                Error::Unmapped {
                    qualified: "platform".to_owned(),
                    candidates: vec![
                        "platform (active)".to_owned(),
                        "platform (active)".to_owned(),
                    ],
                }
            );
        }

        #[test]
        fn an_unknown_cfg_carrier_remains_ambiguous_beside_an_active_carrier() {
            let configuration = platform_configuration(true);
            let after = "#[cfg(unix)]\nfn platform() -> u8 { 1 }\n\
                         #[cfg(has_vendored_ssl)]\nfn platform() -> u8 { 2 }\n";
            let change = platform_change();

            let error = map(
                &change,
                &platform_targets(&configuration),
                Some(HISTORICAL_PLATFORM),
                Some(&current_with_configuration(after, &configuration)),
                &configuration,
            )
            .expect_err("unknown remains viable and must preserve ambiguity");

            assert_eq!(
                error,
                Error::Unmapped {
                    qualified: "platform".to_owned(),
                    candidates: vec![
                        "platform (active)".to_owned(),
                        "platform (unknown)".to_owned(),
                    ],
                }
            );
        }

        #[test]
        fn a_sole_unknown_cfg_carrier_remains_a_non_targeting_skip() {
            let configuration = platform_configuration(false);
            let after = "#[cfg(windows)]\nfn platform() -> u8 { 1 }\n\
                         #[cfg(has_vendored_ssl)]\nfn platform() -> u8 { 2 }\n";

            let mapped = map(
                &platform_change(),
                &platform_targets(&configuration),
                Some(HISTORICAL_PLATFORM),
                Some(&current_with_configuration(after, &configuration)),
                &configuration,
            )
            .expect("the sole not-excluded unknown carrier remains non-targeting");

            assert_eq!(
                mapped,
                Mapping {
                    functions: Vec::new(),
                    skipped: vec![Skipped {
                        description: "function model::platform is of undecidable activity"
                            .to_owned(),
                        span: 0..HISTORICAL_PLATFORM.trim_end().len(),
                    }],
                }
            );
        }

        #[test]
        fn deduplicates_a_function_touched_by_several_hunks() {
            let source = Assembly::new().with(FREE_FUNCTION).text();
            let change = modified(vec![
                hunk(line_of(&source, "#[must_use]"), 1),
                hunk(line_of(&source, "    value * 2"), 1),
            ]);

            let mapped = map(
                &change,
                &targets(),
                Some(&source),
                Some(&current(&source)),
                &configuration(),
            )
            .expect("the repeated function must map once");

            assert_eq!(qualified(&mapped), vec!["model::double".to_owned()]);
        }

        #[test]
        fn maps_a_method_through_its_owner_identity() {
            let source = Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL).text();
            let change = modified(vec![hunk(line_of(&source, "        \"alpha\""), 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(&source),
                Some(&current(&source)),
                &configuration(),
            )
            .expect("the historical method must map");

            assert_eq!(qualified(&mapped), vec!["model::Alpha::name".to_owned()]);
        }

        #[test]
        fn maps_a_renamed_file_onto_the_current_files_module() {
            let source = Assembly::new().with(FREE_FUNCTION).text();
            let rename = Rename::new(
                path("src/old.rs"),
                path("src/model.rs"),
                SimilarityScore::new(90).expect("the score must build"),
            )
            .expect("the rename must build");
            let change = FileChange::new(
                ChangeKind::Renamed(rename),
                vec![hunk(line_of(&source, "    value * 2"), 1)],
            )
            .expect("the change must build");

            let mapped = map(
                &change,
                &targets(),
                Some(&source),
                Some(&current(&source)),
                &configuration(),
            )
            .expect("the moved function must map");

            assert_eq!(qualified(&mapped), vec!["model::double".to_owned()]);
        }

        #[test]
        fn skips_a_deleted_function() {
            let before = Assembly::new().with(FREE_FUNCTION).text();
            let after = Assembly::new().with(TYPE_ITEMS).text();
            let change = modified(vec![hunk(line_of(&before, "    value * 2"), 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(&before),
                Some(&current(&after)),
                &configuration(),
            )
            .expect("a deleted function must be admissible");

            assert_eq!(qualified(&mapped), Vec::<String>::new());
            assert_eq!(
                mapped.skipped,
                &[Skipped {
                    description: "deleted function double".to_owned(),
                    span: span_of(&before, FREE_FUNCTION),
                }]
            );
        }

        #[test]
        fn skips_a_function_inactive_in_current_source() {
            let source = Assembly::new().with(CFG_WINDOWS_FUNCTION).text();
            let change = modified(vec![hunk(line_of(&source, "    2"), 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(&source),
                Some(&current(&source)),
                &configuration(),
            )
            .expect("an inactive current function must be admissible");

            assert_eq!(
                mapped.skipped,
                &[Skipped {
                    description: "function model::when_windows is inactive".to_owned(),
                    span: span_of(&source, CFG_WINDOWS_FUNCTION),
                }]
            );
        }

        #[test]
        fn skips_a_function_with_no_current_file() {
            let before = Assembly::new().with(FREE_FUNCTION).text();
            let change = FileChange::new(
                ChangeKind::Deleted(path("src/model.rs")),
                vec![hunk(line_of(&before, "    value * 2"), 1)],
            )
            .expect("the change must build");

            let mapped = map(&change, &targets(), Some(&before), None, &configuration())
                .expect("a deleted file must be admissible");

            assert_eq!(qualified(&mapped), Vec::<String>::new());
            assert_eq!(
                mapped.skipped,
                &[Skipped {
                    description: "deleted function double".to_owned(),
                    span: span_of(&before, FREE_FUNCTION),
                }]
            );
        }

        #[test]
        fn deduplicates_a_deleted_function_touched_by_several_hunks() {
            let before = Assembly::new().with(FREE_FUNCTION).text();
            let change = modified(vec![
                hunk(line_of(&before, "#[must_use]"), 1),
                hunk(line_of(&before, "    value * 2"), 1),
            ]);

            let mapped = map(&change, &targets(), Some(&before), None, &configuration())
                .expect("the repeated deleted function must be skipped once");

            assert_eq!(mapped.skipped.len(), 1);
        }

        #[test]
        fn refuses_a_current_function_without_a_projection() {
            let source = Assembly::new().with(FREE_FUNCTION).text();
            let change = modified(vec![hunk(line_of(&source, "    value * 2"), 1)]);
            let historical = current(&source);
            let current = current(&source).without_lifted_functions();
            let file = path("src/model.rs");

            let error = map_hunks(&change, &file, &source, &historical, Some(&current))
                .expect_err("an inconsistent current index must refuse");

            assert!(matches!(error, Error::Spans { .. }));
        }

        #[test]
        fn refuses_a_corrupt_historical_projection() {
            let source = Assembly::new().with(FREE_FUNCTION).text();
            let change = modified(vec![hunk(line_of(&source, "    value * 2"), 1)]);
            let parsed = current(&source).without_lifted_functions();
            let file = path("src/model.rs");

            let result = map_hunks(&change, &file, &source, &parsed, None);

            assert_eq!(
                result,
                Err(Error::Spans {
                    source: spans::Error::Correspondence {
                        file,
                        span: span_of(&source, FREE_FUNCTION),
                        raw_matches: 1,
                        projected_matches: 0,
                    },
                })
            );
        }

        #[test]
        fn skips_a_supported_historical_function_in_an_unsupported_current_module() {
            let source = "fn run() {}\n";
            let change = modified(vec![hunk(1, 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(source),
                Some(&unsupported_current(source)),
                &configuration(),
            )
            .expect("an unsupported current logical module must be admissible");

            assert_eq!(qualified(&mapped), Vec::<String>::new());
            assert_eq!(
                mapped.skipped,
                vec![Skipped {
                    description: "logical module r#model has an unsupported identity".to_owned(),
                    span: span_of(source, "fn run() {}"),
                }]
            );
        }

        #[test]
        fn mapping_ambiguity_precedes_an_unsupported_current_projection() {
            let before = "fn run() {}\n";
            let after = "fn run() {}\nfn run() {}\n";
            let change = modified(vec![hunk(1, 1)]);

            let error = map(
                &change,
                &targets(),
                Some(before),
                Some(&unsupported_current(after)),
                &configuration(),
            )
            .expect_err("duplicate exact identities must remain ambiguous");

            assert!(matches!(error, Error::Unmapped { .. }));
        }

        #[test]
        fn skips_a_current_inactive_function() {
            let before = "fn gated() {}\n";
            let after = "#[cfg(windows)]\nfn gated() {}\n";
            let change = modified(vec![hunk(1, 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(before),
                Some(&current(after)),
                &configuration(),
            )
            .expect("an inactive current function must be skipped");

            assert_eq!(mapped.skipped.len(), 1);
            assert!(
                mapped
                    .skipped
                    .first()
                    .expect("one inactive function must be skipped")
                    .description
                    .contains("inactive")
            );
        }

        #[test]
        fn skips_a_current_function_with_an_unknown_gate() {
            let before = "fn gated() {}\n";
            let after = "#[cfg(custom)]\nfn gated() {}\n";
            let change = modified(vec![hunk(1, 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(before),
                Some(&current(after)),
                &configuration(),
            )
            .expect("an undecidable current function must be skipped");

            assert_eq!(mapped.skipped.len(), 1);
            assert!(
                mapped
                    .skipped
                    .first()
                    .expect("one undecidable function must be skipped")
                    .description
                    .contains("undecidable")
            );
        }

        #[test]
        fn refuses_an_in_file_module_move_identity_cannot_express() {
            let before = Assembly::new().with(API_MODULE).text();
            let after = Assembly::new().with(SERVICE_MODULE).text();
            let change = modified(vec![hunk(line_of(&before, "        11"), 1)]);

            let error = map(
                &change,
                &targets(),
                Some(&before),
                Some(&current(&after)),
                &configuration(),
            )
            .expect_err("an unexpressible move must fail closed");

            assert!(
                error.to_string().contains("maps ambiguously")
                    || error.to_string().contains("no current target"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn maps_nothing_for_an_addition() {
            let after = Assembly::new().with(FREE_FUNCTION).text();
            let change = FileChange::new(
                ChangeKind::Added(path("src/model.rs")),
                vec![hunk(line_of(&after, "    value * 2"), 1)],
            )
            .expect("the change must build");

            let mapped = map(
                &change,
                &targets(),
                None,
                Some(&current(&after)),
                &configuration(),
            )
            .expect("an addition has no historical side");

            assert_eq!(qualified(&mapped), Vec::<String>::new());
        }

        #[test]
        fn maps_nothing_for_a_path_no_target_compiles() {
            let change =
                FileChange::new(ChangeKind::Modified(path("docs/PLAN.md")), vec![hunk(1, 1)])
                    .expect("the change must build");

            let mapped = map(&change, &targets(), None, None, &configuration())
                .expect("a non-Rust path has no historical function");

            assert_eq!(qualified(&mapped), Vec::<String>::new());
        }

        #[test]
        fn maps_nothing_for_a_rust_change_with_no_hunks() {
            let change = modified(Vec::new());

            let mapped = map(&change, &targets(), None, None, &configuration())
                .expect("a mode-only Rust change has no historical selection");

            assert_eq!(
                mapped,
                Mapping {
                    functions: Vec::new(),
                    skipped: Vec::new(),
                }
            );
        }

        #[test]
        fn retains_an_ambiguous_path_location_failure() {
            let target = |name: &str| SourceTarget {
                target: CargoTarget {
                    package: PackageName::parse("alpha").expect("the package must parse"),
                    name: TargetName::parse(name).expect("the target must parse"),
                    kind: TargetKind::Binary,
                },
                root: path("src/model.rs"),
            };
            let index = ModuleIndex::new(vec![target("first"), target("second")])
                .expect("distinct targets must index");

            let error = map(
                &modified(vec![hunk(1, 1)]),
                &index,
                Some("fn run() {}\n"),
                None,
                &configuration(),
            )
            .expect_err("an ambiguous path must refuse");

            assert!(matches!(error, Error::Location { .. }));
        }

        #[test]
        fn refuses_missing_historical_source() {
            let error = map(
                &modified(vec![hunk(1, 1)]),
                &targets(),
                None,
                None,
                &configuration(),
            )
            .expect_err("a changed historical file needs its source");

            assert!(matches!(error, Error::MissingSource { .. }));
        }

        #[test]
        fn refuses_invalid_historical_source() {
            let error = map(
                &modified(vec![hunk(1, 1)]),
                &targets(),
                Some("fn {"),
                None,
                &configuration(),
            )
            .expect_err("invalid historical Rust must refuse");

            assert!(matches!(error, Error::Spans { .. }));
        }

        #[test]
        fn refuses_a_historical_hunk_outside_the_source() {
            let error = map(
                &modified(vec![hunk(99, 1)]),
                &targets(),
                Some("fn run() {}\n"),
                None,
                &configuration(),
            )
            .expect_err("an out-of-bounds historical hunk must refuse");

            assert!(matches!(error, Error::Hunk { .. }));
        }

        #[test]
        fn skips_a_historical_range_touching_a_module_level_item() {
            let source = Assembly::new().with(TYPE_ITEMS).text();
            let change = modified(vec![hunk(line_of(&source, "pub struct Alpha;"), 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(&source),
                Some(&current(&source)),
                &configuration(),
            )
            .expect("a module-level historical range must be admissible");

            assert_eq!(qualified(&mapped), Vec::<String>::new());
            assert_eq!(
                mapped.skipped,
                &[Skipped {
                    description: "struct definition".to_owned(),
                    span: span_of(&source, "pub struct Alpha;"),
                }]
            );
        }

        #[test]
        fn skips_a_historical_raw_identifier_function() {
            let source = "pub fn r#type() {}\n";
            let change = modified(vec![hunk(1, 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(source),
                Some(&current(source)),
                &configuration(),
            )
            .expect("a parser-confirmed historical raw identifier must be admissible");

            assert_eq!(qualified(&mapped), Vec::<String>::new());
            assert_eq!(
                mapped.skipped,
                vec![Skipped {
                    description: "function model::r#type has an unsupported identity: src/model.rs names an unusable function name r#type: identifier is malformed: character '#' is not allowed in an identifier".to_owned(),
                    span: span_of(source, "pub fn r#type() {}"),
                }]
            );
        }

        #[test]
        fn skips_a_historical_inline_module_identity_token() {
            let source = "mod r#type\n{\n    pub fn run() {}\n}\n";
            let change = modified(vec![hunk(1, 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(source),
                Some(&current(source)),
                &configuration(),
            )
            .expect("a parser-confirmed historical raw module must be admissible");

            assert_eq!(qualified(&mapped), Vec::<String>::new());
            assert_eq!(
                mapped.skipped,
                vec![Skipped {
                    description: "inline module r#type declaration".to_owned(),
                    span: span_of(source, "r#type"),
                }]
            );
        }

        #[test]
        fn deduplicates_a_module_level_item_touched_by_several_hunks() {
            let source = Assembly::new().with(TYPE_ITEMS).text();
            let line = line_of(&source, "pub struct Alpha;");
            let change = modified(vec![hunk(line, 1), hunk(line, 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(&source),
                Some(&current(&source)),
                &configuration(),
            )
            .expect("the repeated construct must be skipped once");

            assert_eq!(mapped.skipped.len(), 1);
        }

        #[test]
        fn ignores_a_historical_range_inside_a_test_module() {
            let source = Assembly::new().with(TEST_MODULE).text();
            let change = modified(vec![hunk(line_of(&source, "assert_eq!"), 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(&source),
                Some(&current(&source)),
                &configuration(),
            )
            .expect("test-only historical source is ignorable");

            assert_eq!(
                mapped,
                Mapping {
                    functions: Vec::new(),
                    skipped: Vec::new(),
                }
            );
        }

        #[test]
        fn skips_a_historical_macro() {
            let source = Assembly::new().with(MACRO_DEFINITION).text();
            let change = modified(vec![hunk(line_of(&source, "fn answer"), 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(&source),
                Some(&current(&source)),
                &configuration(),
            )
            .expect("historical macro source must be skipped");

            assert_eq!(
                mapped.skipped,
                vec![Skipped {
                    description: "macro definition or invocation".to_owned(),
                    span: span_of(&source, MACRO_DEFINITION),
                }]
            );
        }

        #[test]
        fn deduplicates_a_macro_touched_by_several_historical_hunks() {
            let source = Assembly::new().with(MACRO_DEFINITION).text();
            let change = modified(vec![
                hunk(line_of(&source, "        fn answer() -> u8 {"), 1),
                hunk(line_of(&source, "            42"), 1),
            ]);

            let mapped = map(
                &change,
                &targets(),
                Some(&source),
                Some(&current(&source)),
                &configuration(),
            )
            .expect("a historical macro change must be admissible");

            assert_eq!(
                mapped.skipped,
                &[Skipped {
                    description: "macro definition or invocation".to_owned(),
                    span: span_of(&source, MACRO_DEFINITION),
                }]
            );
        }

        #[test]
        fn ignores_an_untouched_historical_macro() {
            let source = Assembly::new()
                .with(MACRO_DEFINITION)
                .with(FREE_FUNCTION)
                .text();
            let change = modified(vec![hunk(line_of(&source, "    value * 2"), 1)]);

            let mapped = map(
                &change,
                &targets(),
                Some(&source),
                Some(&current(&source)),
                &configuration(),
            )
            .expect("an untouched historical macro must be ignored");

            assert!(mapped.skipped.is_empty());
            assert_eq!(qualified(&mapped), vec!["model::double".to_owned()]);
        }
    }
}

#[cfg(test)]
/// Property contracts for historical mapping, grouped by public function.
#[expect(
    clippy::expect_used,
    reason = "property fixtures fail by panicking; the harness reports the message"
)]
mod proptests {
    mod map {
        use crate::discover::classify::Skipped;
        use crate::discover::history::tests::support::{
            HISTORICAL_PLATFORM, NON_UNIX_PLATFORM, UNIX_PLATFORM, current_with_configuration,
            platform_change, platform_configuration, platform_twins, targets,
            unsupported_current_with_configuration,
        };
        use crate::discover::history::{Error, Mapping, map as map_history, map_hunks};
        use crate::discover::spans;
        use crate::model::repository::RepositoryPath;
        use core::fmt::Write as _;
        use core::ops::Range;
        use proptest::collection;
        use proptest::prelude::*;

        const MIN_SELECTION_CARRIERS: usize = 2;
        const MAX_SELECTION_CARRIERS: usize = 5;

        proptest! {
            #[test]
            fn lifetime_header_changes_preserve_exact_deleted_owners(suffix in "[a-z]{1,8}") {
                let configuration = platform_configuration(false);
                let before = format!("\nimpl Convert<&Input> for Target {{\n    fn first_{suffix}() {{}}\n    fn second_{suffix}() {{}}\n}}\n");
                let after = before.replace("impl Convert<&Input>", "impl<'life> Convert<&'life Input>");
                let current = current_with_configuration(&after, &configuration);
                let result = map_history(&platform_change(), &targets(&configuration), Some(&before), Some(&current), &configuration)
                    .expect("the changed lifetime header must map explicitly");
                prop_assert!(result.functions.is_empty());
                let expected = ["first", "second"].map(|name| format!("deleted function <Convert<&Input> for Target>::{name}_{suffix}"));
                prop_assert_eq!(result.skipped.iter().map(|skip| skip.description.clone()).collect::<Vec<_>>(), expected);
            }

            #[test]
            fn historical_constructs_preserve_precise_selection(suffix in "[a-z]{1,8}") {
                let configuration = platform_configuration(false);
                let retained = format!("fn retained_{suffix}() {{}}");
                let raw_name = format!("r#item_{suffix}");
                let module_name = format!("child_{suffix}");
                let cases = [
                    (format!("fn {raw_name}() {{}}"), Some(format!("function model::{raw_name} has an unsupported identity: src/model.rs names an unusable function name {raw_name}: identifier is malformed: character '#' is not allowed in an identifier")), None),
                    (format!("mod {module_name} {{}}"), Some(format!("inline module {module_name} declaration")), Some(module_name.as_str())),
                    (format!("struct Item_{suffix};"), Some("struct definition".to_owned()), None),
                    (format!("macro_rules! generated_{suffix} {{ () => {{}} }}"), Some("macro definition or invocation".to_owned()), None),
                    ("#[cfg(test)] mod tests { #[test] fn test_only() {} }".to_owned(), None, None),
                ];
                for (snippet, description, identity) in cases {
                    for select_construct in [true, false] {
                        let source = if select_construct {
                            format!("\n{snippet}\n{retained}\n")
                        } else {
                            format!("\n{retained}\n{snippet}\n")
                        };
                        let current = current_with_configuration(&source, &configuration);
                        let mapped = map_history(&platform_change(), &targets(&configuration), Some(&source), Some(&current), &configuration)
                            .expect("historical constructs must retain their explicit selection");
                        let expected_names = if select_construct { Vec::new() } else { vec![format!("model::retained_{suffix}")] };
                        prop_assert_eq!(mapped.functions.iter().map(|function| function.id.key.qualified()).collect::<Vec<_>>(), expected_names);
                        let expected_skips = if select_construct {
                            description.as_ref().map(|expected_description| {
                                let selected_text = identity.unwrap_or(&snippet);
                                let start = source.find(selected_text).expect("the selected construct must occur");
                                Skipped { description: expected_description.clone(), span: start..start.checked_add(selected_text.len()).expect("the span must fit") }
                            }).into_iter().collect::<Vec<_>>()
                        } else { Vec::new() };
                        prop_assert_eq!(mapped.skipped, expected_skips);
                    }
                }
            }

            #[test]
            fn one_active_carrier_preserves_platform_mapping(unix in any::<bool>()) {
                let configuration = platform_configuration(unix);
                let current_source = if unix {
                    UNIX_PLATFORM
                } else {
                    NON_UNIX_PLATFORM
                };
                let current = current_with_configuration(current_source, &configuration);

                let mapped = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    Some(HISTORICAL_PLATFORM),
                    Some(&current),
                    &configuration,
                )
                .expect("one exact active carrier must map");

                let [selected] = mapped.functions.as_slice() else {
                    return Err(TestCaseError::fail(format!(
                        "exactly one carrier must map: {mapped:?}"
                    )));
                };
                prop_assert_eq!(selected.id.key.qualified(), "model::platform");
                prop_assert_eq!(
                    current_source.get(selected.span.clone()),
                    Some(current_source.trim_end())
                );
            }

            #[test]
            fn deleted_functions_skip_with_or_without_a_current_file(
                suffix in "[a-z]{1,8}",
                has_current_file in any::<bool>(),
            ) {
                let configuration = platform_configuration(false);
                let historical_source = format!(
                    "fn removed_{suffix}() -> u8 {{\n    0\n}}\n"
                );
                let current_source = format!(
                    "fn retained_{suffix}() -> u8 {{\n    1\n}}\n"
                );
                let current = has_current_file.then(|| {
                    current_with_configuration(&current_source, &configuration)
                });

                let mapped = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    Some(&historical_source),
                    current.as_ref(),
                    &configuration,
                )
                .expect("a missing current identity must be a deletion skip");

                prop_assert_eq!(
                    mapped,
                    Mapping {
                        functions: Vec::new(),
                        skipped: vec![Skipped {
                            description: format!("deleted function removed_{suffix}"),
                            span: 0..historical_source.trim_end().len(),
                        }],
                    }
                );
            }

            #[test]
            fn in_file_module_moves_refuse_with_candidate_evidence(
                suffix in "[a-z]{1,8}",
            ) {
                let configuration = platform_configuration(false);
                let before = format!(
                    "mod old_{suffix} {{\n    fn run() {{}}\n}}\n"
                );
                let after = format!(
                    "mod new_{suffix} {{\n    fn run() {{}}\n}}\n"
                );
                let current = current_with_configuration(&after, &configuration);

                let moved = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    Some(&before),
                    Some(&current),
                    &configuration,
                );

                prop_assert_eq!(
                    moved,
                    Err(Error::Unmapped {
                        qualified: format!("old_{suffix}::run"),
                        candidates: vec![format!("new_{suffix}::run")],
                    })
                );
            }

            #[test]
            fn one_inactive_current_carrier_remains_nontargeting(unix in any::<bool>()) {
                let configuration = platform_configuration(false);
                let gate = if unix { "unix" } else { "windows" };
                let current_source = format!(
                    "#[cfg({gate})]\nfn platform() -> u8 {{\n    1\n}}\n"
                );
                let current = current_with_configuration(&current_source, &configuration);

                let mapped = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    Some(HISTORICAL_PLATFORM),
                    Some(&current),
                    &configuration,
                )
                .expect("one inactive current carrier must be a skip");

                prop_assert_eq!(
                    mapped,
                    Mapping {
                        functions: Vec::new(),
                        skipped: vec![Skipped {
                            description: "function model::platform is inactive".to_owned(),
                            span: 0..HISTORICAL_PLATFORM.trim_end().len(),
                        }],
                    }
                );
            }

            #[test]
            fn an_unsupported_current_module_remains_nontargeting(
                suffix in "[a-z]{1,8}",
            ) {
                let configuration = platform_configuration(false);
                let source = format!("fn run_{suffix}() {{\n}}\n");
                let current =
                    unsupported_current_with_configuration(&source, &configuration);

                let mapped = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    Some(&source),
                    Some(&current),
                    &configuration,
                )
                .expect("an unsupported current module must be a skip");

                prop_assert_eq!(
                    mapped,
                    Mapping {
                        functions: Vec::new(),
                        skipped: vec![Skipped {
                            description:
                                "logical module r#model has an unsupported identity".to_owned(),
                            span: 0..source.trim_end().len(),
                        }],
                    }
                );
            }

            #[test]
            fn projection_corruption_refuses_with_exact_evidence(
                suffix in "[a-z]{1,8}",
            ) {
                let configuration = platform_configuration(false);
                let source = format!("fn corrupt_{suffix}() {{\n}}\n");
                let current = current_with_configuration(&source, &configuration)
                    .without_lifted_functions();

                let corrupt = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    Some(&source),
                    Some(&current),
                    &configuration,
                );

                let historical_corrupt = map_hunks(
                    &platform_change(),
                    &RepositoryPath::parse("src/model.rs").expect("the fixed path must parse"),
                    &source,
                    &current,
                    None,
                );
                prop_assert_eq!(&historical_corrupt, &corrupt);
                prop_assert_eq!(
                    corrupt,
                    Err(Error::Spans {
                        source: spans::Error::Correspondence {
                            file: RepositoryPath::parse("src/model.rs")
                                .expect("the fixed path must parse"),
                            span: 0..source.trim_end().len(),
                            raw_matches: 1,
                            projected_matches: 0,
                        },
                    })
                );
            }

            #[test]
            fn cfg_carrier_selection_is_platform_and_order_invariant(
                unix in any::<bool>(),
                reverse in any::<bool>(),
            ) {
                let configuration = platform_configuration(unix);
                let current_source = platform_twins(reverse);
                let current = current_with_configuration(&current_source, &configuration);

                let mapped = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    Some(HISTORICAL_PLATFORM),
                    Some(&current),
                    &configuration,
                )
                .expect("the sole viable carrier must map");

                let [selected] = mapped.functions.as_slice() else {
                    return Err(TestCaseError::fail(format!(
                        "exactly one carrier must map: {mapped:?}"
                    )));
                };
                prop_assert_eq!(selected.id.key.qualified(), "model::platform");
                prop_assert_eq!(
                    current_source.get(selected.span.clone()),
                    Some(if unix {
                        UNIX_PLATFORM.trim_end()
                    } else {
                        NON_UNIX_PLATFORM.trim_end()
                    })
                );
            }

            #[test]
            fn cfg_carrier_selection_accounts_for_every_carrier(
                viability in collection::vec(
                    any::<bool>(),
                    MIN_SELECTION_CARRIERS..=MAX_SELECTION_CARRIERS,
                ),
            ) {
                let configuration = platform_configuration(true);
                let (current_source, spans) = viability.iter().enumerate().fold(
                    (String::new(), Vec::<Range<usize>>::new()),
                    |(mut source, mut spans), (position, active)| {
                        let start = source.len();
                        let gate = if *active { "unix" } else { "windows" };
                        writeln!(
                            source,
                            "#[cfg({gate})]\nfn platform() -> u8 {{\n    {position}\n}}"
                        )
                        .expect("writing to a String cannot fail");
                        let end = source
                            .len()
                            .checked_sub(1)
                            .expect("the generated carrier ends before its newline");
                        spans.push(start..end);
                        (source, spans)
                    },
                );
                let current = current_with_configuration(&current_source, &configuration);

                let selection = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    Some(HISTORICAL_PLATFORM),
                    Some(&current),
                    &configuration,
                );

                let active_positions: Vec<usize> = viability
                    .iter()
                    .enumerate()
                    .filter_map(|(position, active)| active.then_some(position))
                    .collect();
                if let [position] = active_positions.as_slice() {
                    let mapped = selection.map_err(|error| {
                        TestCaseError::fail(format!(
                            "the sole active carrier must map: {error:?}"
                        ))
                    })?;
                    let [selected] = mapped.functions.as_slice() else {
                        return Err(TestCaseError::fail(format!(
                            "exactly one carrier must map: {mapped:?}"
                        )));
                    };
                    let expected_span = spans
                        .get(*position)
                        .expect("the active position must name a generated carrier");
                    prop_assert!(mapped.skipped.is_empty());
                    prop_assert_eq!(selected.id.key.qualified(), "model::platform");
                    prop_assert_eq!(&selected.span, expected_span);
                } else {
                    let candidates = viability
                        .iter()
                        .map(|active| {
                            if *active {
                                "platform (active)".to_owned()
                            } else {
                                "platform (inactive)".to_owned()
                            }
                        })
                        .collect();
                    prop_assert_eq!(
                        selection,
                        Err(Error::Unmapped {
                            qualified: "platform".to_owned(),
                            candidates,
                        })
                    );
                }
            }

            #[test]
            fn all_inactive_carriers_refuse_independent_of_order(reverse in any::<bool>()) {
                let configuration = platform_configuration(false);
                let unix = "#[cfg(unix)]\nfn platform() -> u8 { 1 }\n";
                let windows = "#[cfg(windows)]\nfn platform() -> u8 { 2 }\n";
                let current_source = if reverse {
                    format!("{windows}{unix}")
                } else {
                    format!("{unix}{windows}")
                };
                let current = current_with_configuration(&current_source, &configuration);

                let inactive = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    Some(HISTORICAL_PLATFORM),
                    Some(&current),
                    &configuration,
                );

                prop_assert_eq!(
                    inactive,
                    Err(Error::Unmapped {
                        qualified: "platform".to_owned(),
                        candidates: vec![
                            "platform (inactive)".to_owned(),
                            "platform (inactive)".to_owned(),
                        ],
                    })
                );
            }

            #[test]
            fn missing_historical_source_refuses_for_every_platform(unix in any::<bool>()) {
                let configuration = platform_configuration(unix);

                let missing = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    None,
                    None,
                    &configuration,
                );

                prop_assert!(
                    matches!(missing, Err(Error::MissingSource { .. })),
                    "missing source must retain its refusal"
                );
            }

            #[test]
            fn active_and_unknown_carriers_refuse_independent_of_order(
                reverse in any::<bool>(),
            ) {
                let configuration = platform_configuration(true);
                let active = "#[cfg(unix)]\nfn platform() -> u8 { 1 }\n";
                let unknown =
                    "#[cfg(has_vendored_ssl)]\nfn platform() -> u8 { 2 }\n";
                let current_source = if reverse {
                    format!("{unknown}{active}")
                } else {
                    format!("{active}{unknown}")
                };
                let current = current_with_configuration(&current_source, &configuration);

                let ambiguous = map_history(
                    &platform_change(),
                    &targets(&configuration),
                    Some(HISTORICAL_PLATFORM),
                    Some(&current),
                    &configuration,
                );

                prop_assert_eq!(
                    ambiguous,
                    Err(Error::Unmapped {
                        qualified: "platform".to_owned(),
                        candidates: if reverse {
                            vec![
                                "platform (unknown)".to_owned(),
                                "platform (active)".to_owned(),
                            ]
                        } else {
                            vec![
                                "platform (active)".to_owned(),
                                "platform (unknown)".to_owned(),
                            ]
                        },
                    })
                );
            }
        }
    }
}
