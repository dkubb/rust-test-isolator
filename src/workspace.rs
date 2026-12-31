//! Resolve Cargo targets for Rust source files.

#![expect(
    clippy::question_mark_used,
    reason = "discovery propagates source and metadata errors to the caller"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "matching borrowed syntax trees uses Rust match ergonomics"
)]
#![expect(
    clippy::single_call_fn,
    reason = "named helpers isolate Cargo target and module resolution"
)]
#![expect(
    clippy::self_named_module_files,
    reason = "the binary uses the source-named module layout"
)]
#![expect(
    clippy::pub_use,
    reason = "callers use a single source selection interface"
)]

extern crate alloc;

pub(crate) mod graph;
mod identity;
mod path;

use crate::ParseError;
use alloc::boxed::Box;
use core::{error::Error, str::Utf8Error};
use graph::{normalize_relative, source_targets_from, workspace_relative};
pub use path::{PathError, SourcePath, SourcePathError};
use serde_json::Value;
use std::{
    fs, io,
    path::{Path, PathBuf, StripPrefixError},
};

pub(crate) use graph::all_production_targets_at;
pub use graph::{NonProductionReason, Target, TargetKind, source_targets_at};
pub(crate) use identity::ExternalTestTargets;
pub use identity::{
    BadPackageName, BadTargetName, ExternalTestTarget, PackageName, PackageNameError, TargetKey,
    TargetName, TargetNameError, ValidPackageName, ValidTargetName,
};

/// Failure resolving Cargo workspace targets or Rust module graphs.
#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::module_name_repetitions,
    reason = "WorkspaceError is the public module error type"
)]
pub enum WorkspaceError {
    /// Multiple or annotated `#[path = "..."]` attributes on one module declaration.
    #[error("ambiguous module path on {name}")]
    AmbiguousModulePath {
        /// Module identifier carrying ambiguous path attributes.
        name: String,
    },
    /// Snapshot source query contained a `..` component.
    #[error("captured source path cannot contain a parent component: {}", path.display())]
    CapturedParentComponent {
        /// Requested path containing `..`.
        path: PathBuf,
    },
    /// Module declared a `#[cfg_attr(..., path = "...")]` attribute.
    #[error("conditional module path on {name} is ambiguous")]
    ConditionalModulePath {
        /// Module identifier carrying a conditional path attribute.
        name: String,
    },
    /// Cargo metadata field had an unexpected JSON shape.
    #[error("invalid Cargo metadata {field}")]
    InvalidMetadataField {
        /// Name of the malformed Cargo metadata field.
        field: &'static str,
    },
    /// Module `#[path]` attribute did not use `#[path = "..."]` form.
    #[error("invalid module path attribute")]
    InvalidModulePathAttribute,
    /// Cargo metadata contained an invalid package name.
    #[error("invalid Cargo package name {value:?}")]
    InvalidPackageName {
        /// Underlying [`PackageNameError`] explaining the violation.
        #[source]
        source: PackageNameError,
        /// Rejected package name value.
        value: String,
    },
    /// Cargo metadata contained an invalid target name.
    #[error("invalid Cargo target name {value:?}")]
    InvalidTargetName {
        /// Underlying [`TargetNameError`] explaining the violation.
        #[source]
        source: TargetNameError,
        /// Rejected target name value.
        value: String,
    },
    /// Filesystem I/O failure while resolving workspace paths or reading sources.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Declared Cargo target source file was absent from the snapshot.
    #[error("missing Cargo source {}", path.display())]
    MissingCargoSource {
        /// Expected source path inside the checkout.
        path: PathBuf,
    },
    /// Required string key was absent from Cargo metadata.
    #[error("Cargo metadata missing {key}")]
    MissingMetadataField {
        /// Name of the missing JSON key.
        key: String,
    },
    /// Resolved module file path had no parent directory.
    #[error("module file has no directory")]
    ModuleFileNoDirectory,
    /// Parsed module file had no parent directory for sibling resolution.
    #[error("module has no parent directory")]
    ModuleNoParentDirectory,
    /// Relative `#[path = "..."]` traversed above the filesystem root.
    #[error("module path escapes filesystem root")]
    ModulePathEscapesRoot,
    /// Literal value of `#[path = ...]` was not a string.
    #[error("module path must be a string")]
    ModulePathNotString,
    /// One source file was reached via multiple module paths inside one Cargo target.
    #[error("multiple module paths to {} in {target}", path.display())]
    MultipleModulePaths {
        /// Source file reached along multiple paths.
        path: PathBuf,
        /// Cargo target name containing the ambiguity.
        target: String,
    },
    /// Both `<name>.rs` and `<name>/mod.rs` existed for one module declaration.
    #[error("multiple source files for module {module}")]
    MultipleModuleSources {
        /// Qualified module path with competing source files.
        module: String,
    },
    /// Workspace path traversed a symlink or non-directory parent component.
    #[error("expected a regular source path: {}", path.display())]
    NonRegularPath {
        /// Path that failed regular-file validation.
        path: PathBuf,
    },
    /// Relative `#[path = "..."]` stepped back up through a child directory.
    #[error("cannot resolve a parent step through a child module directory: {path}")]
    ParentThroughChildDir {
        /// Raw `#[path = "..."]` string.
        path: String,
    },
    /// Parsing a Rust or Verus module file failed.
    #[error("{}", path.display())]
    Parse {
        /// Module file path that failed to parse.
        path: PathBuf,
        /// Underlying parser error.
        #[source]
        source: ParseError,
    },
    /// Module graph contained a `#[path = "..."]` include cycle.
    #[error("recursive module includes {}", path.display())]
    RecursiveModule {
        /// Repeated module file path in the include chain.
        path: PathBuf,
    },
    /// Requested source path escaped the workspace root.
    #[error("source path {} is outside the workspace", path.display())]
    SourceOutsideWorkspace {
        /// Requested path outside the workspace.
        path: PathBuf,
    },
    /// Absolute source path could not be stripped relative to the workspace root.
    #[error("source path {} is outside the workspace", path.display())]
    SourceOutsideWorkspacePrefix {
        /// Requested absolute path outside the workspace.
        path: PathBuf,
        /// Underlying prefix-strip error.
        #[source]
        source: StripPrefixError,
    },
    /// Caller-supplied snapshot reader failed while loading a source file.
    #[error(transparent)]
    SourceRead(Box<dyn Error + Send + Sync>),
    /// Stripping the workspace root prefix from an internal module path failed.
    #[error(transparent)]
    StripPrefix(#[from] StripPrefixError),
    /// Owning Cargo target disables unit tests (`test = false`).
    #[error("Cargo target {name} disables unit tests (test = false)")]
    TargetDisablesTests {
        /// Name of the untestable Cargo target.
        name: String,
    },
    /// Declared Cargo target `src_path` lay outside the workspace root.
    #[error("Cargo target {} is outside the workspace", path.display())]
    TargetOutsideWorkspace {
        /// Declared target `src_path`.
        path: PathBuf,
        /// Underlying strip-prefix or normalization error.
        #[source]
        source: Box<Self>,
    },
    /// Owning Cargo target requires features not enabled by `default`.
    #[error("Cargo target {name} requires non-default features")]
    TargetRequiresNonDefaultFeatures {
        /// Name of the feature-gated Cargo target.
        name: String,
    },
    /// Cargo target `src_path` had no parent directory.
    #[error("target source has no directory")]
    TargetSourceNoDirectory,
    /// No active, testable workspace library or binary declared the requested source file.
    #[error("no library or binary declares source {}", path.display())]
    UnownedSource {
        /// Unclaimed source file path.
        path: PathBuf,
    },
    /// Value expression of `#[path = ...]` was not a literal.
    #[error("unsupported module path attribute")]
    UnsupportedModulePathAttribute,
    /// Module source bytes were not valid UTF-8.
    #[error("{}", path.display())]
    Utf8 {
        /// Module file path containing invalid UTF-8.
        path: PathBuf,
        /// Underlying UTF-8 decoding error.
        #[source]
        source: Utf8Error,
    },
    /// Parsing a `verus!` wrapper macro body while walking modules failed.
    #[error("Verus module parse")]
    VerusModuleParse(#[source] verus_syn::Error),
}

impl WorkspaceError {
    /// Whether this error indicates a Rust file is unclaimed by any active, testable production target.
    #[inline]
    #[must_use]
    #[expect(
        clippy::rest_pattern_accessible_field,
        reason = "only the error variant kind matters for unclaimed-target classification"
    )]
    pub const fn is_unclaimed_target(&self) -> bool {
        matches!(
            *self,
            Self::UnownedSource { .. }
                | Self::TargetRequiresNonDefaultFeatures { .. }
                | Self::TargetDisablesTests { .. }
        )
    }

    /// Wrap a caller-supplied snapshot reader error into [`WorkspaceError::SourceRead`].
    #[inline]
    pub fn source_read<E>(error: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::SourceRead(Box::new(error))
    }
}

/// Reject any symlink component or non-directory parent traversed by a workspace-relative path.
fn verify_regular_path(canonical: &Path, raw: &Path) -> Result<(), WorkspaceError> {
    use std::path::Component;
    let mut cursor: PathBuf = canonical.to_owned();
    let mut is_dir = true;
    for component in raw.components() {
        match component {
            Component::Normal(part) => {
                cursor.push(part);
                let metadata = fs::symlink_metadata(&cursor)?;
                if metadata.file_type().is_symlink() {
                    return Err(WorkspaceError::NonRegularPath { path: cursor });
                }
                is_dir = metadata.is_dir();
            }
            Component::ParentDir => {
                if !is_dir {
                    return Err(WorkspaceError::NonRegularPath { path: cursor });
                }
                cursor.pop();
            }
            Component::CurDir | Component::Prefix(_) | Component::RootDir => {}
        }
    }
    let _metadata = fs::symlink_metadata(canonical.join(raw))?;
    Ok(())
}

/// Canonicalize the checkout root and validate a live workspace-relative source path.
pub(crate) fn regular_relative_path(
    root: &Path,
    path: &Path,
) -> Result<(PathBuf, PathBuf), WorkspaceError> {
    let canonical = fs::canonicalize(root)?;
    let raw = workspace_relative(root, &canonical, path)?;
    let requested = normalize_relative(raw, true, path)?;
    verify_regular_path(&canonical, raw)?;
    Ok((canonical, requested))
}

/// Resolve an input source against workspace library and binary module declarations.
///
/// # Errors
///
/// Returns [`WorkspaceError`] for an unowned file or an unreadable or ambiguous module tree.
#[inline]
pub fn source_targets(
    root: &Path,
    path: &Path,
    metadata: &Value,
) -> Result<Vec<Target>, WorkspaceError> {
    let (canonical, requested) = regular_relative_path(root, path)?;
    source_targets_from(
        root,
        &canonical,
        &requested,
        path,
        metadata,
        &|declared| verify_regular_path(&canonical, declared),
        &|relative| {
            use std::io::ErrorKind;
            let source_file = canonical.join(relative);
            if fs::symlink_metadata(&source_file).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return Err(WorkspaceError::NonRegularPath { path: source_file });
            }
            match source_file.canonicalize() {
                Ok(real) if real == source_file => Ok(Some(fs::read(&real)?)),
                Ok(_) => Err(WorkspaceError::NonRegularPath { path: source_file }),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(WorkspaceError::Io(error)),
            }
        },
    )
}

#[cfg(test)]
mod tests {
    mod regular_relative_path {
        #[test]
        fn rejects_symlinks_and_out_of_workspace_paths() {
            super::super::graph::test_support::path_controls::live_path_controls("worker");
        }
    }

    mod source_targets {
        #[test]
        fn finds_only_workspace_targets_that_declare_the_source() {
            super::super::graph::test_support::target_graph("worker");
        }

        #[test]
        fn accepts_regular_parent_steps_and_rejects_symlinks() {
            super::super::graph::test_support::path_controls::live_path_controls("worker");
        }
    }

    mod workspace_error {
        mod source_read {
            use crate::workspace::WorkspaceError;
            use std::io;

            #[test]
            fn wraps_snapshot_error_preserving_display_and_downcast() {
                let err = WorkspaceError::source_read(io::Error::other("snapshot gone"));
                assert_eq!(err.to_string(), "snapshot gone");
                assert!(matches!(
                    err,
                    WorkspaceError::SourceRead(inner)
                        if inner.downcast_ref::<io::Error>().is_some()
                ));
            }
        }

        mod is_unclaimed_target {
            use crate::workspace::WorkspaceError;
            use std::path::PathBuf;

            #[test]
            fn matches_only_unowned_feature_gated_and_test_disabled_targets() {
                assert!(
                    WorkspaceError::UnownedSource {
                        path: PathBuf::from("src/orphan.rs"),
                    }
                    .is_unclaimed_target()
                );
                assert!(
                    WorkspaceError::TargetRequiresNonDefaultFeatures {
                        name: String::from("feat"),
                    }
                    .is_unclaimed_target()
                );
                assert!(
                    WorkspaceError::TargetDisablesTests {
                        name: String::from("notest"),
                    }
                    .is_unclaimed_target()
                );
                assert!(
                    !WorkspaceError::SourceOutsideWorkspace {
                        path: PathBuf::from("../out.rs"),
                    }
                    .is_unclaimed_target()
                );
                assert!(
                    !WorkspaceError::NonRegularPath {
                        path: PathBuf::from("src/link.rs"),
                    }
                    .is_unclaimed_target()
                );
            }
        }

        use super::super::{ParseError, WorkspaceError};
        use core::error::Error as _;
        use proc_macro2::Span;
        use std::{io, path::PathBuf};

        #[test]
        fn preserves_boxed_sources_and_avoids_chain_duplication() {
            let io_wrapped = WorkspaceError::from(io::Error::other("disk unreadable"));
            assert_eq!(io_wrapped.to_string(), "disk unreadable");
            let io_chain = crate::format_error_chain(&io_wrapped);
            assert_eq!(io_chain, "disk unreadable");

            let read_err = WorkspaceError::source_read(io::Error::other("snapshot missing"));
            assert_eq!(read_err.to_string(), "snapshot missing");
            let read_chain = crate::format_error_chain(&read_err);
            assert_eq!(read_chain, "snapshot missing");
            let boxed_err = WorkspaceError::source_read(io::Error::other("snapshot missing"));
            assert!(matches!(
                boxed_err,
                WorkspaceError::SourceRead(inner)
                    if inner.downcast_ref::<io::Error>().is_some()
            ));

            let parse_err = WorkspaceError::Parse {
                path: PathBuf::from("src/lib.rs"),
                source: ParseError::Conversion(verus_syn::Error::new(
                    Span::call_site(),
                    "bad token",
                )),
            };
            assert_eq!(parse_err.to_string(), "src/lib.rs");
            let parse_chain = crate::format_error_chain(&parse_err);
            assert_eq!(
                parse_chain,
                "src/lib.rs: ordinary Rust conversion failed: bad token"
            );
            assert_eq!(parse_chain.matches("bad token").count(), 1);

            let target_err = WorkspaceError::TargetOutsideWorkspace {
                path: PathBuf::from("/outside/lib.rs"),
                source: Box::new(WorkspaceError::SourceOutsideWorkspace {
                    path: PathBuf::from("/outside/lib.rs"),
                }),
            };
            assert_eq!(
                target_err.to_string(),
                "Cargo target /outside/lib.rs is outside the workspace"
            );
            assert!(target_err.source().is_some());
            let target_chain = crate::format_error_chain(&target_err);
            assert_eq!(
                target_chain,
                "Cargo target /outside/lib.rs is outside the workspace: source path /outside/lib.rs is outside the workspace"
            );
        }
    }
}

#[cfg(test)]
mod proptests {
    mod regular_relative_path {
        use super::super::graph::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn enforces_regular_paths_for_each_name(owner in "x[a-z]{1,8}") {
                super::super::graph::test_support::path_controls::live_path_controls(&owner);
            }
        }
    }

    mod source_targets {
        use super::super::graph::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn resolves_each_declared_module_name(owner in "x[a-z]{1,8}") {
                super::super::graph::test_support::target_graph(&owner);
                super::super::graph::test_support::path_controls::live_path_controls(&owner);
            }
        }
    }

    mod workspace_error {
        mod is_unclaimed_target {
            use crate::workspace::WorkspaceError;
            use crate::workspace::graph::test_support::cases;
            use proptest::prelude::*;
            use std::path::PathBuf;

            proptest! {
                #![proptest_config(cases())]
                #[test]
                fn classifies_unclaimed_variants_independently_of_path_and_target(
                    name in "[a-z]{1,10}",
                ) {
                    let path = PathBuf::from(format!("src/{name}.rs"));
                    let unowned = WorkspaceError::UnownedSource { path: path.clone() };
                    let gated = WorkspaceError::TargetRequiresNonDefaultFeatures {
                        name: name.clone(),
                    };
                    let disabled = WorkspaceError::TargetDisablesTests { name };
                    let outside = WorkspaceError::SourceOutsideWorkspace { path };
                    prop_assert!(unowned.is_unclaimed_target());
                    prop_assert!(gated.is_unclaimed_target());
                    prop_assert!(disabled.is_unclaimed_target());
                    prop_assert!(!outside.is_unclaimed_target());
                }
            }
        }

        mod source_read {
            use crate::workspace::WorkspaceError;
            use crate::workspace::graph::test_support::cases;
            use proptest::prelude::*;
            use std::io;

            proptest! {
                #![proptest_config(cases())]
                #[test]
                fn preserves_arbitrary_error_messages(message in "[a-z0-9 _:-]{1,32}") {
                    let err = WorkspaceError::source_read(io::Error::other(message.clone()));
                    prop_assert_eq!(err.to_string(), message);
                    prop_assert!(matches!(
                        err,
                        WorkspaceError::SourceRead(inner)
                            if inner.downcast_ref::<io::Error>().is_some()
                    ));
                }
            }
        }
    }
}
