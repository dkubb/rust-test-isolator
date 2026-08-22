//! Current-checkout function inventory.
//!
//! Function-only selection must not pretend that a Git change exists. This
//! module walks the resolved module graph of the captured checkout, parses
//! each claimed Rust source once, and retains active, inactive, and
//! undecidable supported identities.

#![expect(
    clippy::implicit_return,
    reason = "the current-function pipeline uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible inventory is intentionally expressed with `?`"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the current inventory lifecycle from refusal to projection"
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
    reason = "named projection helpers keep source provenance explicit"
)]

use crate::cargo::{Error as CargoError, ModuleIndex};
use crate::discover::spans::{self, FileIndex, IndexedFunction};
use crate::discover::targets::{Configurations, SourceReadError, Sources};
use crate::failure::FailureClass;
use crate::git::blob::{AcquiredSource, AcquiredSources, SourceProjectionFailure};
use crate::model::function::{ExplicitInputs, FunctionKey, Visibility};
use crate::model::repository::RepositoryPath;
use alloc::collections::BTreeMap;
use core::error;
use core::fmt;

/// One failure while inventorying current functions.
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
    /// Two current source records disagree about one structured identity.
    IdentityConflict {
        /// The conflicting owner-qualified identity.
        function: String,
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
            | Self::IdentityConflict { .. } => FailureClass::Discovery,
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
            | Self::IdentityConflict { .. }) => Err(ordinary),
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
            Self::IdentityConflict { function } => {
                write!(
                    f,
                    "current function {function} has conflicting source records"
                )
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
            Self::Location { source } => Some(source.as_ref()),
            Self::Spans { source } => Some(source),
            Self::MissingSource { .. }
            | Self::UnconfiguredPackage { .. }
            | Self::IdentityConflict { .. } => None,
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
    /// Supported functions keyed by canonical structured identity.
    functions: BTreeMap<FunctionKey, IndexedFunction>,
}

impl CurrentFunctions {
    /// Every current function required by later contract mapping.
    #[inline]
    #[must_use]
    pub fn module_functions(&self) -> Vec<(FunctionKey, Visibility, ExplicitInputs)> {
        self.functions
            .values()
            .map(|function| {
                (
                    function.id.key.clone(),
                    function.visibility,
                    function.explicit_inputs,
                )
            })
            .collect()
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
    let mut functions = BTreeMap::new();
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
            if functions.insert(key.clone(), function.clone()).is_some() {
                return Err(source_refusal(
                    &acquisition,
                    Error::IdentityConflict {
                        function: key.qualified(),
                    },
                ));
            }
        }
    }
    Ok(CurrentFunctions { functions })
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
/// Current inventory examples grouped by the public inventory contract.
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
        fn retains_a_duplicate_current_identity() {
            let duplicate = "pub fn value() {}\npub fn value() {}\n";
            let (index, sources, configurations) = fixture(
                vec![source("alpha", "alpha", TargetKind::Library, "src/lib.rs")],
                &[("src/lib.rs", duplicate)],
            );

            let error = inventory(&index, &sources, &configurations)
                .expect_err("a duplicate structured identity must refuse");
            let projection = error
                .into_source_projection()
                .expect("the duplicate must retain its source");

            assert!(matches!(
                projection.cause(),
                Error::IdentityConflict { function } if function == "value"
            ));
            assert_eq!(
                projection.cause().to_string(),
                "current function value has conflicting source records"
            );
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
}
