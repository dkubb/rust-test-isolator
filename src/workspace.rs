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
mod path;

use graph::{normalize_relative, source_targets_from, workspace_relative};
pub use path::{PathError, SourcePath, SourcePathError};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(crate) use graph::all_production_targets_at;
pub use graph::{Target, TargetKind, source_targets_at};

/// Reject any symlink component or non-directory parent traversed by a workspace-relative path.
fn verify_regular_path(canonical: &Path, raw: &Path) -> Result<(), String> {
    use std::path::Component;
    let mut cursor: PathBuf = canonical.to_owned();
    let mut is_dir = true;
    for component in raw.components() {
        match component {
            Component::Normal(part) => {
                cursor.push(part);
                let metadata = fs::symlink_metadata(&cursor).map_err(|error| error.to_string())?;
                if metadata.file_type().is_symlink() {
                    return Err(format!(
                        "expected a regular source path: {}",
                        cursor.display()
                    ));
                }
                is_dir = metadata.is_dir();
            }
            Component::ParentDir => {
                if !is_dir {
                    return Err(format!(
                        "expected a regular source path: {}",
                        cursor.display()
                    ));
                }
                cursor.pop();
            }
            Component::CurDir | Component::Prefix(_) | Component::RootDir => {}
        }
    }
    fs::symlink_metadata(canonical.join(raw))
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Canonicalize the checkout root and validate a live workspace-relative source path.
pub(crate) fn regular_relative_path(
    root: &Path,
    path: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    let canonical = fs::canonicalize(root).map_err(|error| error.to_string())?;
    let raw = workspace_relative(root, &canonical, path)?;
    let requested = normalize_relative(raw, true, path)?;
    verify_regular_path(&canonical, raw)?;
    Ok((canonical, requested))
}

/// Resolve an input source against workspace library and binary module declarations.
///
/// # Errors
///
/// Returns an error for an unowned file or an unreadable or ambiguous module tree.
#[inline]
pub fn source_targets(root: &Path, path: &Path, metadata: &Value) -> Result<Vec<Target>, String> {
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
                return Err(format!(
                    "expected a regular source path: {}",
                    source_file.display()
                ));
            }
            match source_file.canonicalize() {
                Ok(real) if real == source_file => {
                    fs::read(&real).map(Some).map_err(|error| error.to_string())
                }
                Ok(_) => Err(format!(
                    "expected a regular source path: {}",
                    source_file.display()
                )),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.to_string()),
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
}
