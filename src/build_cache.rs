//! Private copies of Cargo build artifacts; never copies verification results.

#![expect(
    clippy::implicit_return,
    reason = "fallible filesystem composition uses expression tails"
)]
#![expect(
    clippy::question_mark_used,
    reason = "filesystem errors retain their original cause"
)]

use crate::dependency_seed;
#[cfg(test)]
use crate::dependency_seed::fixture_unit;
use crate::model::digest::Encoder;
use crate::model::repository::{BuildConfiguration, CargoExecutionInputs};
use crate::model::repository::{ToolName, ToolVersions};
#[cfg(unix)]
use rustix::process::geteuid;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::path::{Component, Path};
#[cfg(test)]
use tempfile::TempDir;
use tempfile::tempdir_in;

/// Estimated retained-byte ceiling; excess work falls back to a cold build.
const MAX_RETAINED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Estimated directory ceiling, including incomplete and older snapshots.
const MAX_SNAPSHOTS: u64 = 8;

/// One immutable pristine Cargo artifact seed, never a verification result.
#[derive(Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "only the pipeline consumes this private cache authority"
)]
pub(crate) struct Seed {
    /// Canonical immutable source roots resolved from captured Cargo home.
    immutable_roots: Vec<PathBuf>,
    /// The validated private cache root.
    root: PathBuf,
    /// The immutable snapshot for these exact Cargo inputs.
    snapshot: PathBuf,
    /// The canonical workspace whose own units must never be cached.
    workspace: PathBuf,
}

/// A bounded manifest whose regular-file sizes were checked at admission.
#[derive(serde::Serialize)]
#[serde(transparent)]
struct SeedManifest {
    /// Non-empty normal-path entries; every reuse rechecks filesystem observations.
    files: Vec<(PathBuf, u64)>,
}

impl SeedManifest {
    /// Admits producer and decoded entries using current filesystem observations.
    ///
    /// Serialize or discard the value immediately; later reuse must admit it again.
    fn try_new(root: &Path, files: Vec<(PathBuf, u64)>) -> io::Result<Self> {
        if files.is_empty() {
            return Err(io::Error::other(
                "seed manifest contains no dependency artifacts",
            ));
        }
        for file in &files {
            let path = &file.0;
            let length = file.1;
            if path
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
            {
                return Err(io::Error::other(
                    "seed manifest contains an invalid relative path",
                ));
            }
            let metadata = fs::symlink_metadata(root.join(path))?;
            if !metadata.is_file() || metadata.len() != length {
                return Err(io::Error::other(
                    "seed manifest no longer matches artifact sizes",
                ));
            }
        }
        serde_json::to_vec(&files)
            .map_err(io::Error::other)
            .and_then(dependency_seed::bounded_control_bytes)
            .map(|_bytes| Self { files })
    }
}

#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "methods follow admission, restoration, and publication"
)]
impl Seed {
    /// Admits a private persistent seed keyed by the effective Cargo inputs.
    #[cfg_attr(
        not(test),
        expect(clippy::single_call_fn, reason = "the pipeline owns seed admission")
    )]
    pub(crate) fn try_new(
        root: &Path,
        workspace: &Path,
        lockfile: &Path,
        configuration: &BuildConfiguration,
        tools: &ToolVersions,
        inputs: CargoExecutionInputs,
        immutable_roots: &[PathBuf],
    ) -> io::Result<Self> {
        let canonical = fs::canonicalize(workspace)?;
        let mut key = Encoder::new();
        key.field("rti/pristine-dependencies/v6")
            .field_bytes(canonical.as_os_str().as_encoded_bytes())
            .field(&inputs.configuration_graph().to_string())
            .field(&inputs.inherited_environment().to_string())
            .field_bytes(&dependency_seed::read_control_file(lockfile)?)
            .field(configuration.target.text())
            .field(configuration.profile.name())
            .field(configuration.features.name());
        for (tool, version) in tools.pins() {
            if !matches!(
                tool,
                ToolName::Cargo | ToolName::Rustc | ToolName::CargoNextest
            ) {
                continue;
            }
            key.field(tool.name()).field(&version.to_string());
            if let Some(exact) = tools.exact(tool) {
                key.field("exact")
                    .field(exact.reported_name())
                    .field(exact.build().unwrap_or(""));
            } else {
                key.field("declared");
            }
        }
        Ok(Self {
            snapshot: root.join(key.finish().to_string()),
            root: root.to_path_buf(),
            workspace: canonical,
            immutable_roots: immutable_roots.to_vec(),
        })
    }

    /// Restores independent bytes; Cargo checks each retained unit's fingerprint.
    #[expect(
        clippy::return_and_then,
        reason = "the chain holds the shared lock through validation and copying"
    )]
    pub(crate) fn restore(&self, target: &Path) -> io::Result<()> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join("publication.lock"))
            .and_then(|publication| {
                publication
                    .try_lock_shared()
                    .map_err(io::Error::other)
                    .and_then(|()| {
                        validate_manifest(&self.snapshot).and_then(|()| {
                            dependency_seed::seed(
                                &self.snapshot,
                                target,
                                &self.workspace,
                                &self.immutable_roots,
                            )
                        })
                    })
            })
    }

    /// Restores opportunistically without changing an existing destination.
    pub(crate) fn prepare(&self, target: &Path) -> io::Result<()> {
        match fs::symlink_metadata(target) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "cache target must be fresh",
                ));
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => (),
            Err(source) => return Err(source),
        }
        let _restored = self.restore(target);
        Ok(())
    }

    /// Publishes once through an atomic directory rename after a pristine build.
    #[expect(
        clippy::return_and_then,
        reason = "the exclusive lock stays alive through staged publication"
    )]
    pub(crate) fn publish(&self, target: &Path) -> io::Result<()> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join("publication.lock"))
            .and_then(|publication| {
                publication
                    .try_lock()
                    .map_err(io::Error::other)
                    .and_then(|()| self.publish_locked(target))
            })
    }

    /// Stages and replaces one snapshot while the caller holds the exclusive lock.
    #[expect(
        clippy::return_and_then,
        reason = "staged filesystem operations delegate errors without race-dependent branches"
    )]
    fn publish_locked(&self, target: &Path) -> io::Result<()> {
        target.try_exists().and_then(|present| {
            if !present || validate_manifest(&self.snapshot).is_ok() {
                return Ok(());
            }
            tempdir_in(&self.root).and_then(|staging| {
                let candidate = staging.path().join("artifacts");
                publication_budget(&self.root, staging.path(), &self.snapshot)
                    .and_then(|()| {
                        dependency_seed::seed(
                            target,
                            &candidate,
                            &self.workspace,
                            &self.immutable_roots,
                        )
                    })
                    .and_then(|()| manifest(&candidate))
                    .and_then(|files| SeedManifest::try_new(&candidate, files))
                    .and_then(|manifest| {
                        serde_json::to_vec(&manifest)
                            .map_err(io::Error::other)
                            .and_then(|bytes| {
                                fs::write(candidate.join("rti-seed-manifest.json"), bytes)
                            })
                    })
                    .and_then(|()| publication_budget(&self.root, staging.path(), &self.snapshot))
                    .and_then(|()| self.snapshot.try_exists())
                    .and_then(|replacing| {
                        let displaced = if replacing {
                            fs::rename(&self.snapshot, staging.path().join("invalid-snapshot"))
                        } else {
                            Ok(())
                        };
                        displaced.and_then(|()| fs::rename(&candidate, &self.snapshot))
                    })
            })
        })
    }
}

/// Bounds persistent snapshots without deleting existing cache or failure evidence.
#[expect(
    clippy::manual_saturating_arithmetic,
    reason = "the repository requires checked arithmetic; overflow remains beyond the publication ceiling"
)]
#[expect(
    clippy::return_and_then,
    reason = "fallible snapshot accounting delegates filesystem errors without race-dependent branches"
)]
fn publication_budget(root: &Path, staging: &Path, replacing: &Path) -> io::Result<()> {
    let empty: (u64, u64) = (0, 0);
    fs::read_dir(root)
        .and_then(|mut entries| {
            entries.try_fold(empty, |(snapshots, bytes), item| {
                item.and_then(|entry| {
                    let path = entry.path();
                    if path == staging || path == replacing {
                        return Ok((snapshots, bytes));
                    }
                    entry.file_type().and_then(|kind| {
                        if !kind.is_dir() {
                            return Ok((snapshots, bytes));
                        }
                        manifest(&path).map(|files| {
                            let retained = files.into_iter().fold(bytes, |total, (_, length)| {
                                total.checked_add(length).unwrap_or(u64::MAX)
                            });
                            (snapshots.checked_add(1).unwrap_or(u64::MAX), retained)
                        })
                    })
                })
            })
        })
        .and_then(|(snapshots, bytes)| {
            manifest(staging).map(|files| {
                let retained = files.into_iter().fold(bytes, |total, (_, length)| {
                    total.checked_add(length).unwrap_or(u64::MAX)
                });
                (snapshots, retained)
            })
        })
        .and_then(|(snapshots, bytes)| {
            if snapshots >= MAX_SNAPSHOTS || bytes > MAX_RETAINED_BYTES {
                return Err(io::Error::other(
                    "dependency cache publication budget exhausted",
                ));
            }
            Ok(())
        })
}

/// Records every copied regular artifact before an immutable seed is published.
#[expect(
    clippy::return_and_then,
    reason = "the directory boundary composes a fallible collection"
)]
fn manifest(directory: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    fs::read_dir(directory).and_then(|entries| {
        entries
            .map(|entry| entry.and_then(|item| manifest_entry(&item)))
            .collect::<io::Result<Vec<_>>>()
            .map(|groups| groups.into_iter().flatten().collect())
    })
}

/// Keeps every manifest path relative while refusing non-regular payloads.
#[expect(
    clippy::filetype_is_file,
    clippy::return_and_then,
    reason = "links and special files cannot become build seeds"
)]
#[expect(
    clippy::single_call_fn,
    reason = "manifest traversal owns entry admission"
)]
fn manifest_entry(entry: &fs::DirEntry) -> io::Result<Vec<(PathBuf, u64)>> {
    let name = PathBuf::from(entry.file_name());
    entry.file_type().and_then(|kind| {
        if kind.is_dir() {
            manifest(&entry.path()).map(|children| {
                children
                    .into_iter()
                    .map(|(path, length)| (name.join(path), length))
                    .collect()
            })
        } else if kind.is_file() {
            entry
                .metadata()
                .map(|metadata| vec![(name, metadata.len())])
        } else {
            Err(io::Error::other(
                "seed manifest cannot admit links or special files",
            ))
        }
    })
}

/// A partially reaped or corrupted snapshot is a cold cache miss.
fn validate_manifest(root: &Path) -> io::Result<()> {
    let bytes = dependency_seed::read_control_file(&root.join("rti-seed-manifest.json"))?;
    let wire = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    SeedManifest::try_new(root, wire).map(|_manifest| ())
}

/// Creates or admits an owner-only persistent root.
#[cfg(unix)]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the pipeline owns cache-root admission"
    )
)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "the pipeline owns cache admission and cold fallback"
)]
#[expect(
    clippy::return_and_then,
    reason = "metadata lookup composes directory validation without changing its cause"
)]
pub(crate) fn private_root(parent: &Path) -> io::Result<PathBuf> {
    let owner = geteuid();
    let root = fs::canonicalize(parent)?
        .join(format!("rust-test-isolator-build-cache-{}", owner.as_raw()));
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    match builder.create(&root) {
        Ok(()) => (),
        Err(source) if source.kind() == io::ErrorKind::AlreadyExists => (),
        Err(source) => return Err(source),
    }
    fs::symlink_metadata(&root)
        .and_then(|metadata| validate_private_directory(&metadata, owner.as_raw()).map(|()| root))
}

/// Checks the directory's actual type, owner, and sharing permissions together.
#[cfg(unix)]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "cache admission owns directory validation"
    )
)]
fn validate_private_directory(metadata: &fs::Metadata, owner: u32) -> io::Result<()> {
    if !metadata.is_dir() || metadata.uid() != owner || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "build cache must be an owner-only real directory",
        ));
    }
    Ok(())
}

/// Unsupported ownership models retain cold-build behavior at admission.
#[cfg(not(unix))]
#[expect(
    clippy::redundant_pub_crate,
    reason = "the pipeline owns cache admission and cold fallback"
)]
pub(crate) fn private_root(_parent: &Path) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "private persistent cache ownership unavailable",
    ))
}

/// Builds repeated regular-file entries with an exact canonical JSON length.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::integer_division,
    clippy::integer_division_remainder_used,
    clippy::arithmetic_side_effects,
    reason = "fixture lengths stay within two bytes of 8 MiB; division sizes repeated entries"
)]
fn fixture_manifest_bytes(root: &Path, bytes: usize) -> Vec<(PathBuf, u64)> {
    let long = "a".repeat(248);
    let count = (bytes - 1) / 255;
    let short = "b".repeat(bytes - (count * 255 + 1) - 7);
    fs::write(root.join(&long), []).expect("long artifact");
    fs::write(root.join(&short), []).expect("short artifact");
    let mut files = vec![(PathBuf::from(long), 0); count];
    files.push((PathBuf::from(short), 0));
    files
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "fixture workspace exists before admission"
)]
fn fixture_seed(root: &Path, immutable: &Path) -> Seed {
    fs::create_dir_all(root.join("workspace")).expect("workspace");
    Seed {
        root: root.to_path_buf(),
        snapshot: root.join("snapshot"),
        workspace: root.join("workspace"),
        immutable_roots: vec![immutable.to_path_buf()],
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "fixtures fail loudly")]
fn fixture_dependency(target: &Path, bytes: &[u8]) -> TempDir {
    let source = fixture_unit(target, "dependency", "000000000000abcd", &[], false);
    fs::write(
        target.join("debug/deps/libdependency-000000000000abcd.rlib"),
        bytes,
    )
    .expect("artifact");
    source
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::inline_modules,
    reason = "inline contracts fail loudly on fixture setup errors"
)]
mod tests {

    #[cfg(unix)]
    mod private_root {
        use super::super::{private_root, validate_private_directory};
        use std::fs;
        use std::io::ErrorKind;
        use std::os::unix::fs::symlink;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        use tempfile::tempdir;

        #[test]
        fn admits_one_real_owner_only_directory_for_successive_runs() {
            let parent = tempdir().expect("parent");
            let first = private_root(parent.path()).expect("root");
            let metadata = fs::symlink_metadata(&first).expect("metadata");
            assert!(metadata.is_dir());
            assert!(!metadata.file_type().is_symlink());
            assert_eq!(metadata.permissions().mode() & 0o077, 0);
            assert_eq!(private_root(parent.path()).expect("same root"), first);
        }

        #[test]
        fn refuses_a_shared_directory_without_changing_its_contents() {
            let parent = tempdir().expect("parent");
            let root = private_root(parent.path()).expect("private root");
            fs::write(root.join("preserved"), b"existing bytes").expect("marker");
            fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).expect("shared mode");
            assert_eq!(
                private_root(parent.path())
                    .expect_err("shared directory refused")
                    .to_string(),
                "build cache must be an owner-only real directory"
            );
            assert_eq!(
                fs::read(root.join("preserved")).expect("marker"),
                b"existing bytes"
            );
            assert_eq!(
                fs::metadata(root).expect("metadata").permissions().mode() & 0o777,
                0o755
            );
        }

        #[test]
        fn preserves_a_file_parent_on_creation_failure() {
            let parent = tempdir().expect("parent");
            let file = parent.path().join("file");
            fs::write(&file, b"parent bytes").expect("file");
            assert_eq!(
                private_root(&file).expect_err("file parent").kind(),
                ErrorKind::NotADirectory,
            );
            assert_eq!(fs::read(file).expect("file"), b"parent bytes");
        }

        #[test]
        fn refuses_a_missing_parent_without_creating_it() {
            let parent = tempdir().expect("parent");
            let missing = parent.path().join("missing");
            assert_eq!(
                private_root(&missing).expect_err("missing parent").kind(),
                ErrorKind::NotFound,
            );
            assert!(!missing.exists());
        }

        #[test]
        fn preserves_an_existing_file_without_admitting_it() {
            let parent = tempdir().expect("parent");
            let root = private_root(parent.path()).expect("root");
            fs::remove_dir(&root).expect("remove directory");
            fs::write(&root, b"foreign bytes").expect("file");
            assert_eq!(
                private_root(parent.path())
                    .expect_err("file refused")
                    .to_string(),
                "build cache must be an owner-only real directory",
            );
            assert_eq!(fs::read(root).expect("file"), b"foreign bytes");
        }

        #[test]
        fn preserves_an_existing_link_without_admitting_its_destination() {
            let parent = tempdir().expect("parent");
            let destination = parent.path().join("destination");
            fs::create_dir_all(&destination).expect("destination");
            fs::write(destination.join("marker"), b"foreign bytes").expect("marker");
            let root = private_root(parent.path()).expect("root");
            fs::remove_dir(&root).expect("remove directory");
            symlink(&destination, &root).expect("link");
            assert_eq!(
                private_root(parent.path())
                    .expect_err("link refused")
                    .to_string(),
                "build cache must be an owner-only real directory",
            );
            assert_eq!(fs::read_link(root).expect("link"), destination);
            assert_eq!(
                fs::read(destination.join("marker")).expect("marker"),
                b"foreign bytes"
            );
        }
        #[test]
        fn metadata_validation_rejects_a_different_expected_owner() {
            let root = tempdir().expect("root");
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("mode");
            let metadata = fs::symlink_metadata(root.path()).expect("metadata");
            let other = metadata.uid() ^ 1;
            assert_eq!(
                validate_private_directory(&metadata, other)
                    .expect_err("different owner")
                    .to_string(),
                "build cache must be an owner-only real directory",
            );
        }
    }

    mod manifest {
        use super::super::manifest;
        use std::fs;
        use tempfile::tempdir;

        #[test]
        fn records_nested_artifact_sizes_as_relative_paths() {
            let root = tempdir().expect("root");
            fs::create_dir_all(root.path().join("debug/deps")).expect("dirs");
            fs::write(root.path().join("debug/deps/a"), b"abc").expect("artifact");
            assert_eq!(
                manifest(root.path()).expect("manifest"),
                vec![("debug/deps/a".into(), 3)]
            );
        }
    }

    mod seed {
        mod try_new {
            use super::super::super::Seed;
            use crate::model::digest::Digest;
            use crate::model::repository::{
                BuildConfiguration, CargoExecutionInputs, ConfigurationGraphFingerprint,
                FeatureSelection, InheritedEnvironmentFingerprint, Profile, TargetTriple, ToolName,
                ToolProbe, ToolVersions, Version, fixture_cargo_execution_inputs,
            };
            use std::fs;
            use std::io::ErrorKind;
            use tempfile::tempdir;

            #[test]
            fn refuses_a_missing_workspace_without_creating_a_cache() {
                let root = tempdir().expect("root");
                let lock = root.path().join("Cargo.lock");
                fs::write(&lock, b"locked resolution").expect("lockfile");
                let cache_root = root.path().join("cache");
                let configuration = BuildConfiguration {
                    target: TargetTriple::parse("aarch64-apple-darwin").expect("target"),
                    profile: Profile::Test,
                    features: FeatureSelection::Default,
                };
                let tools = ToolVersions::new(vec![(
                    ToolName::Rustc,
                    Version::parse("1.98.1").expect("version"),
                )])
                .expect("tools");
                let error = Seed::try_new(
                    &cache_root,
                    &root.path().join("missing"),
                    &lock,
                    &configuration,
                    &tools,
                    fixture_cargo_execution_inputs(),
                    &[],
                )
                .expect_err("missing workspace");
                assert_eq!(error.kind(), ErrorKind::NotFound);
                assert!(!cache_root.exists());
                assert_eq!(
                    fs::read(lock).expect("preserved lock"),
                    b"locked resolution"
                );
            }

            #[test]
            fn refuses_a_missing_lockfile_without_creating_a_cache() {
                let root = tempdir().expect("root");
                let cache_root = root.path().join("cache");
                let lock = root.path().join("missing.lock");
                let configuration = BuildConfiguration {
                    target: TargetTriple::parse("aarch64-apple-darwin").expect("target"),
                    profile: Profile::Test,
                    features: FeatureSelection::Default,
                };
                let tools = ToolVersions::new(vec![(
                    ToolName::Rustc,
                    Version::parse("1.98.1").expect("version"),
                )])
                .expect("tools");
                let error = Seed::try_new(
                    &cache_root,
                    root.path(),
                    &lock,
                    &configuration,
                    &tools,
                    fixture_cargo_execution_inputs(),
                    &[],
                )
                .expect_err("missing lockfile");
                assert_eq!(error.kind(), ErrorKind::NotFound);
                assert!(!cache_root.exists());
                assert!(!lock.exists());
            }

            #[test]
            fn separates_build_axes_without_keying_by_source_revision() {
                let root = tempdir().expect("root");
                let workspace = root.path().join("workspace");
                fs::create_dir_all(&workspace).expect("workspace");
                let lock = root.path().join("Cargo.lock");
                fs::write(&lock, b"lock one").expect("lock");
                let configuration = BuildConfiguration {
                    target: TargetTriple::parse("aarch64-apple-darwin").expect("target"),
                    profile: Profile::Test,
                    features: FeatureSelection::Default,
                };
                let tools = ToolVersions::new(vec![(
                    ToolName::Rustc,
                    Version::parse("1.98.1").expect("version"),
                )])
                .expect("tools");
                let original = Seed::try_new(
                    root.path(),
                    &workspace,
                    &lock,
                    &configuration,
                    &tools,
                    fixture_cargo_execution_inputs(),
                    &[],
                )
                .expect("cache");
                fs::write(workspace.join("source.rs"), b"changed source").expect("source");
                let changed_source = Seed::try_new(
                    root.path(),
                    &workspace,
                    &lock,
                    &configuration,
                    &tools,
                    fixture_cargo_execution_inputs(),
                    &[],
                )
                .expect("cache");
                assert_eq!(original.snapshot, changed_source.snapshot);
                let other = BuildConfiguration {
                    target: TargetTriple::parse("x86_64-apple-darwin").expect("other target"),
                    ..configuration
                };
                assert_ne!(
                    original.snapshot,
                    Seed::try_new(
                        root.path(),
                        &workspace,
                        &lock,
                        &other,
                        &tools,
                        fixture_cargo_execution_inputs(),
                        &[],
                    )
                    .expect("cache")
                    .snapshot
                );
                fs::write(&lock, b"lock two").expect("new lock");
                assert_ne!(
                    original.snapshot,
                    Seed::try_new(
                        root.path(),
                        &workspace,
                        &lock,
                        &configuration,
                        &tools,
                        fixture_cargo_execution_inputs(),
                        &[],
                    )
                    .expect("cache")
                    .snapshot
                );
            }

            #[test]
            fn separates_workspace_and_captured_inputs() {
                let root = tempdir().expect("root");
                let first = root.path().join("first");
                let second = root.path().join("second");
                fs::create_dir_all(&first).expect("first workspace");
                fs::create_dir_all(&second).expect("second workspace");
                let lock = root.path().join("Cargo.lock");
                fs::write(&lock, b"one locked resolution").expect("lockfile");
                let configuration = BuildConfiguration {
                    target: TargetTriple::parse("aarch64-apple-darwin").expect("target"),
                    profile: Profile::Test,
                    features: FeatureSelection::Default,
                };
                let tools = ToolVersions::from_probes(vec![
                    ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (first)").expect("probe"),
                ])
                .expect("tools");
                let inputs = fixture_cargo_execution_inputs();
                let original = Seed::try_new(
                    root.path(),
                    &first,
                    &lock,
                    &configuration,
                    &tools,
                    inputs,
                    &[],
                )
                .expect("original");
                let other_workspace = Seed::try_new(
                    root.path(),
                    &second,
                    &lock,
                    &configuration,
                    &tools,
                    inputs,
                    &[],
                )
                .expect("second workspace");
                assert_ne!(original.snapshot, other_workspace.snapshot);

                let changed = Digest::of_bytes(b"changed input");
                for other_inputs in [
                    CargoExecutionInputs::new(
                        ConfigurationGraphFingerprint::new(changed),
                        inputs.source_lock(),
                        inputs.inherited_environment(),
                    ),
                    CargoExecutionInputs::new(
                        inputs.configuration_graph(),
                        inputs.source_lock(),
                        InheritedEnvironmentFingerprint::new(changed),
                    ),
                ] {
                    let other = Seed::try_new(
                        root.path(),
                        &first,
                        &lock,
                        &configuration,
                        &tools,
                        other_inputs,
                        &[],
                    )
                    .expect("changed inputs");
                    assert_ne!(original.snapshot, other.snapshot);
                }
            }

            #[test]
            fn keys_pristine_tools_by_version_and_exact_build() {
                let root = tempdir().expect("root");
                let lock = root.path().join("Cargo.lock");
                fs::write(&lock, b"one locked resolution").expect("lockfile");
                let configuration = BuildConfiguration {
                    target: TargetTriple::parse("aarch64-apple-darwin").expect("target"),
                    profile: Profile::Test,
                    features: FeatureSelection::Default,
                };
                let probes = vec![
                    ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (first)").expect("probe"),
                    ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (first)").expect("probe"),
                    ToolProbe::parse(ToolName::CargoNextest, "cargo-nextest 0.9.122")
                        .expect("probe"),
                    ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.7")
                        .expect("probe"),
                ];
                let tools = ToolVersions::from_probes(probes.clone()).expect("tools");
                let inputs = fixture_cargo_execution_inputs();
                let original = Seed::try_new(
                    root.path(),
                    root.path(),
                    &lock,
                    &configuration,
                    &tools,
                    inputs,
                    &[],
                )
                .expect("original");
                for (tool, report, reuses_original) in [
                    (ToolName::Rustc, "rustc 1.98.1 (second)", false),
                    (ToolName::Cargo, "cargo 1.99.0 (first)", false),
                    (ToolName::CargoNextest, "cargo-nextest 0.9.123", false),
                    (ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.8", true),
                ] {
                    let changed_tools = ToolVersions::from_probes(
                        probes
                            .iter()
                            .map(|probe| {
                                if probe.tool() == tool {
                                    ToolProbe::parse(tool, report).expect("changed probe")
                                } else {
                                    probe.clone()
                                }
                            })
                            .collect(),
                    )
                    .expect("tools");
                    let changed = Seed::try_new(
                        root.path(),
                        root.path(),
                        &lock,
                        &configuration,
                        &changed_tools,
                        inputs,
                        &[],
                    )
                    .expect("changed tool");
                    assert_eq!(
                        original.snapshot == changed.snapshot,
                        reuses_original,
                        "{tool}"
                    );
                }
            }
        }
        mod prepare {
            use super::super::super::Seed;
            use std::fs;
            use std::io::ErrorKind;
            use tempfile::tempdir;

            #[test]
            fn preserves_a_file_parent_on_target_lookup_failure() {
                let root = tempdir().expect("root");
                let parent = root.path().join("file");
                fs::write(&parent, b"preserved").expect("file parent");
                let cache = Seed {
                    root: root.path().to_path_buf(),
                    workspace: root.path().to_path_buf(),
                    snapshot: root.path().join("missing"),
                    immutable_roots: Vec::new(),
                };
                assert_eq!(
                    cache
                        .prepare(&parent.join("target"))
                        .expect_err("target parent must be a directory")
                        .kind(),
                    ErrorKind::NotADirectory
                );
                assert_eq!(fs::read(parent).expect("parent preserved"), b"preserved");
            }

            #[test]
            fn keeps_cold_targets_fresh_and_recovers_incomplete_seeds() {
                let root = tempdir().expect("root");
                let mut cache = Seed {
                    root: root.path().to_path_buf(),
                    workspace: root.path().to_path_buf(),
                    snapshot: root.path().join("missing"),
                    immutable_roots: Vec::new(),
                };
                let target = root.path().join("target");
                cache.prepare(&target).expect("missing cache cold");
                assert!(!target.exists());
                fs::create_dir_all(&cache.snapshot).expect("partial seed");
                fs::create_dir_all(&target).expect("partial target");
                fs::write(target.join("partial"), b"partial bytes").expect("partial");
                assert_eq!(
                    cache
                        .prepare(&target)
                        .expect_err("existing target refused")
                        .to_string(),
                    "cache target must be fresh"
                );
                assert_eq!(
                    fs::read(target.join("partial")).expect("preserved target"),
                    b"partial bytes"
                );
                fs::remove_dir_all(&target).expect("fixture cleanup");
                let source = super::super::super::fixture_dependency(&target, b"pristine");
                cache.immutable_roots = vec![source.path().to_path_buf()];
                cache.publish(&target).expect("publish");
                let warm = root.path().join("warm");
                cache.prepare(&warm).expect("warm copy");
                assert_eq!(
                    fs::read(warm.join("debug/deps/libdependency-000000000000abcd.rlib"))
                        .expect("artifact"),
                    b"pristine"
                );
            }
        }

        mod publish {
            use super::super::super::{Seed, fixture_dependency, fixture_seed, publication_budget};
            use crate::dependency_seed::fixture_unit;
            use core::ops::Range;
            use std::fs;
            use std::io::ErrorKind;
            #[cfg(unix)]
            use std::os::unix::fs::symlink;
            use tempfile::tempdir;

            #[test]
            fn replaces_an_invalid_snapshot_with_complete_independent_bytes() {
                let root = tempdir().expect("root");
                let target = root.path().join("target");
                let source = fixture_dependency(&target, b"pristine");
                let cache = fixture_seed(root.path(), source.path());
                fs::create_dir_all(&cache.snapshot).expect("invalid snapshot");
                fs::write(cache.snapshot.join("rti-seed-manifest.json"), b"invalid")
                    .expect("invalid manifest");
                fs::write(cache.snapshot.join("obsolete"), b"old bytes").expect("old artifact");
                cache.publish(&target).expect("replacement");
                assert!(!cache.snapshot.join("obsolete").exists());
                let restored = root.path().join("restored");
                cache.restore(&restored).expect("complete replacement");
                assert_eq!(
                    fs::read(restored.join("debug/deps/libdependency-000000000000abcd.rlib"))
                        .expect("restored artifact"),
                    b"pristine"
                );
                assert_eq!(
                    fs::read(target.join("debug/deps/libdependency-000000000000abcd.rlib"))
                        .expect("source preserved"),
                    b"pristine"
                );
            }

            #[test]
            fn refuses_a_shared_reader_without_creating_a_snapshot() {
                let root = tempdir().expect("root");
                let cache = fixture_seed(root.path(), root.path());
                let reader = fs::File::create(root.path().join("publication.lock"))
                    .expect("publication file");
                reader.try_lock_shared().expect("shared reader");
                let error = cache
                    .publish(&root.path().join("missing"))
                    .expect_err("busy reader");
                assert_eq!(
                    error.to_string(),
                    "lock acquisition failed because the operation would block"
                );
                assert!(!cache.snapshot.exists());
            }

            #[test]
            fn preserves_a_file_used_as_the_cache_root() {
                let owner = tempdir().expect("owner");
                let root = owner.path().join("file");
                fs::write(&root, b"preserved root").expect("file root");
                let cache = Seed {
                    snapshot: root.join("snapshot"),
                    root: root.clone(),
                    workspace: owner.path().to_path_buf(),
                    immutable_roots: Vec::new(),
                };
                let error = cache
                    .publish(&owner.path().join("missing"))
                    .expect_err("file root");
                assert_eq!(error.kind(), ErrorKind::NotADirectory);
                assert_eq!(fs::read(root).expect("preserved file"), b"preserved root");
            }

            #[test]
            fn budget_preserves_a_missing_root_error_without_creating_it() {
                let parent = tempdir().expect("parent");
                let missing = parent.path().join("missing");
                let error =
                    publication_budget(&missing, &missing.join("stage"), &missing.join("old"))
                        .expect_err("missing root");
                assert_eq!(error.kind(), ErrorKind::NotFound);
                assert!(!missing.exists());
            }

            #[test]
            fn budget_preserves_a_staging_file_and_its_original_error() {
                let root = tempdir().expect("root");
                let staging = root.path().join("stage");
                fs::write(&staging, b"existing bytes").expect("file");
                let error = publication_budget(root.path(), &staging, &root.path().join("old"))
                    .expect_err("staging file");
                assert_eq!(error.kind(), ErrorKind::NotADirectory);
                assert_eq!(fs::read(staging).expect("file"), b"existing bytes");
            }

            #[test]
            fn refuses_publication_at_the_snapshot_ceiling_without_removal() {
                let root = tempdir().expect("root");
                let staging = root.path().join("staging");
                fs::create_dir_all(&staging).expect("staging");
                let indices: Range<u8> = 0..8;
                for index in indices.clone() {
                    let snapshot = root.path().join(index.to_string());
                    fs::create_dir_all(&snapshot).expect("snapshot");
                    fs::write(snapshot.join("artifact"), b"retained").expect("artifact");
                }
                assert_eq!(
                    publication_budget(root.path(), &staging, &root.path().join("replacement"))
                        .expect_err("snapshot ceiling")
                        .to_string(),
                    "dependency cache publication budget exhausted"
                );
                for index in indices {
                    assert_eq!(
                        fs::read(root.path().join(index.to_string()).join("artifact"))
                            .expect("retained"),
                        b"retained"
                    );
                }
            }

            #[test]
            fn refuses_a_saturated_root_before_inspecting_or_copying_the_target() {
                let root = tempdir().expect("root");
                let target = tempdir().expect("target");
                let indices: Range<u8> = 0..8;
                for index in indices {
                    fs::create_dir_all(root.path().join(index.to_string()))
                        .expect("retained entry");
                }
                let cache = Seed {
                    root: root.path().to_path_buf(),
                    workspace: target.path().to_path_buf(),
                    snapshot: root.path().join("snapshot"),
                    immutable_roots: Vec::new(),
                };
                let error = cache
                    .publish(target.path())
                    .expect_err("budget must refuse before empty-target inspection");
                assert_eq!(
                    error.to_string(),
                    "dependency cache publication budget exhausted"
                );
                assert!(!cache.snapshot.exists());
                assert_eq!(
                    fs::read_dir(root.path()).expect("no staging leak").count(),
                    9
                );
            }

            #[test]
            fn admits_the_byte_ceiling_and_refuses_one_more_byte() {
                let root = tempdir().expect("root");
                let staging = root.path().join("staging");
                fs::create_dir_all(&staging).expect("staging");
                let artifact = fs::File::create(staging.join("artifact")).expect("artifact");
                artifact
                    .set_len(2 * 1024 * 1024 * 1024)
                    .expect("sparse length");
                publication_budget(root.path(), &staging, &root.path().join("replacement"))
                    .expect("ceiling admitted");
                artifact
                    .set_len(2 * 1024 * 1024 * 1024 + 1)
                    .expect("sparse length");
                assert_eq!(
                    publication_budget(root.path(), &staging, &root.path().join("replacement"))
                        .expect_err("byte ceiling")
                        .to_string(),
                    "dependency cache publication budget exhausted"
                );
            }

            #[test]
            fn replaces_invalid_snapshots_at_the_projected_count_and_byte_ceiling() {
                let root = tempdir().expect("root");
                let replacing = root.path().join("replacement");
                fs::create_dir_all(&replacing).expect("invalid snapshot");
                fs::File::create(replacing.join("old-artifact"))
                    .expect("artifact")
                    .set_len(2 * 1024 * 1024 * 1024)
                    .expect("old length");
                let indices: Range<u8> = 0..7;
                for index in indices {
                    fs::create_dir_all(root.path().join(index.to_string())).expect("snapshot");
                }
                fs::write(root.path().join(".DS_Store"), b"unrelated").expect("regular root entry");
                let staging = root.path().join("staging");
                fs::create_dir_all(&staging).expect("staging");
                fs::write(staging.join("artifact"), b"replacement").expect("artifact");
                publication_budget(root.path(), &staging, &replacing)
                    .expect("replacement admitted");
                assert_eq!(
                    fs::metadata(replacing.join("old-artifact"))
                        .expect("old snapshot retained")
                        .len(),
                    2 * 1024 * 1024 * 1024
                );
            }

            #[test]
            fn withholds_empty_targets_without_consuming_a_snapshot() {
                let root = tempdir().expect("root");
                let cache = super::super::super::fixture_seed(root.path(), root.path());
                let target = root.path().join("target");
                fs::create_dir_all(&target).expect("target");
                assert_eq!(
                    cache
                        .publish(&target)
                        .expect_err("empty target refused")
                        .to_string(),
                    "no relocatable dependency units"
                );
                assert!(!cache.snapshot.exists());
                assert_eq!(fs::read_dir(root.path()).expect("root entries").count(), 3);
            }

            #[cfg(unix)]
            #[test]
            fn refuses_links_in_retained_snapshots_without_publication() {
                let root = tempdir().expect("root");
                let target = tempdir().expect("target");
                let source = super::super::super::fixture_dependency(target.path(), b"pristine");
                let cache = super::super::super::fixture_seed(root.path(), source.path());
                let retained = root.path().join("retained");
                fs::create_dir_all(&retained).expect("retained snapshot");
                let artifact = target
                    .path()
                    .join("debug/deps/libdependency-000000000000abcd.rlib");
                symlink(&artifact, retained.join("artifact")).expect("link");
                let error = cache.publish(target.path()).expect_err("link refusal");
                assert_eq!(
                    error.to_string(),
                    "seed manifest cannot admit links or special files"
                );
                assert!(!cache.snapshot.exists());
                assert_eq!(
                    fs::read_link(retained.join("artifact")).expect("preserved link"),
                    artifact
                );
                assert_eq!(fs::read(artifact).expect("preserved build"), b"pristine");
                assert_eq!(
                    fs::read_dir(root.path()).expect("no staging leak").count(),
                    3
                );
            }

            #[test]
            fn publishes_once_without_mutable_aliases_or_profile_results() {
                let root = tempdir().expect("root");
                let target = root.path().join("target");
                fs::create_dir_all(target.join("debug/deps")).expect("target");
                let source = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
                fs::write(
                    target.join("debug/deps/libdependency-000000000000abcd.rlib"),
                    b"pristine",
                )
                .expect("build");
                fs::write(target.join("stale.profraw"), b"stale profile").expect("profile");
                let cache = Seed {
                    root: root.path().to_path_buf(),
                    workspace: root.path().to_path_buf(),
                    snapshot: root.path().join("snapshot"),
                    immutable_roots: vec![source.path().to_path_buf()],
                };
                cache
                    .publish(&root.path().join("absent-target"))
                    .expect("no publication for absent build");
                assert!(!cache.snapshot.exists());
                cache.publish(&target).expect("publication");
                fs::write(
                    target.join("debug/deps/libdependency-000000000000abcd.rlib"),
                    b"mutated",
                )
                .expect("later write");
                cache.publish(&target).expect("immutable publication");
                assert_eq!(
                    fs::read(
                        cache
                            .snapshot
                            .join("debug/deps/libdependency-000000000000abcd.rlib")
                    )
                    .expect("seed"),
                    b"pristine"
                );
                assert!(!cache.snapshot.join("stale.profraw").exists());
            }
        }

        mod restore {
            use super::super::super::{Seed, validate_manifest};
            use crate::dependency_seed::fixture_unit;
            use std::fs;
            use std::io;
            use tempfile::tempdir;

            #[test]
            fn admits_manifest_bytes_through_the_shared_boundary() {
                let root = tempdir().expect("root");
                for bytes in [8 * 1024 * 1024 - 1, 8 * 1024 * 1024] {
                    let files = super::super::super::fixture_manifest_bytes(root.path(), bytes);
                    let admitted = super::super::super::SeedManifest::try_new(root.path(), files)
                        .expect("bounded manifest");
                    assert_eq!(serde_json::to_vec(&admitted).expect("wire").len(), bytes);
                }
            }

            #[test]
            fn refuses_the_first_excess_manifest_byte() {
                let root = tempdir().expect("root");
                let files =
                    super::super::super::fixture_manifest_bytes(root.path(), 8 * 1024 * 1024 + 1);
                let error = super::super::super::SeedManifest::try_new(root.path(), files)
                    .err()
                    .expect("oversized manifest");
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(error.to_string(), "cache control input exceeds 8 MiB");
            }

            #[test]
            fn refuses_missing_completion_manifests() {
                let root = tempdir().expect("root");
                assert_eq!(
                    validate_manifest(root.path())
                        .expect_err("no completed manifest")
                        .kind(),
                    io::ErrorKind::NotFound
                );
            }

            #[test]
            fn preserves_a_missing_entry_refusal_before_a_later_invalid_path() {
                let root = tempdir().expect("root");
                fs::write(
                    root.path().join("rti-seed-manifest.json"),
                    b"[[\"missing\",0],[\"../escape\",0]]",
                )
                .expect("manifest");
                let error = validate_manifest(root.path()).expect_err("first entry refused");
                assert_eq!(error.kind(), io::ErrorKind::NotFound);
            }

            #[test]
            fn preserves_an_invalid_path_refusal_before_a_later_missing_entry() {
                let root = tempdir().expect("root");
                fs::write(
                    root.path().join("rti-seed-manifest.json"),
                    b"[[\"../escape\",0],[\"missing\",0]]",
                )
                .expect("manifest");
                let error = validate_manifest(root.path()).expect_err("first entry refused");
                assert_eq!(
                    error.to_string(),
                    "seed manifest contains an invalid relative path"
                );
            }

            #[test]
            fn refuses_invalid_completion_json() {
                let root = tempdir().expect("root");
                fs::write(root.path().join("rti-seed-manifest.json"), b"invalid").expect("invalid");
                assert_eq!(
                    validate_manifest(root.path())
                        .expect_err("invalid manifest")
                        .to_string(),
                    "expected value at line 1 column 1"
                );
            }

            #[test]
            fn refuses_an_existing_parent_path_with_the_declared_size() {
                let owner = tempdir().expect("owner");
                let root = owner.path().join("snapshot");
                fs::create_dir_all(&root).expect("snapshot");
                fs::write(owner.path().join("escape"), b"abc").expect("owned sibling");
                fs::write(root.join("rti-seed-manifest.json"), b"[[\"../escape\",3]]")
                    .expect("escape");
                assert_eq!(
                    validate_manifest(&root)
                        .expect_err("parent path refused")
                        .to_string(),
                    "seed manifest contains an invalid relative path"
                );
                assert_eq!(
                    fs::read(owner.path().join("escape")).expect("sibling"),
                    b"abc"
                );
            }

            #[test]
            fn refuses_an_existing_absolute_path_with_the_declared_size() {
                let owner = tempdir().expect("owner");
                let root = owner.path().join("snapshot");
                fs::create_dir_all(&root).expect("snapshot");
                let sibling = owner.path().join("escape");
                fs::write(&sibling, b"abc").expect("owned sibling");
                let length: u64 = 3;
                fs::write(
                    root.join("rti-seed-manifest.json"),
                    serde_json::to_vec(&[(&sibling, length)]).expect("manifest json"),
                )
                .expect("manifest");
                assert_eq!(
                    validate_manifest(&root)
                        .expect_err("absolute path refused")
                        .to_string(),
                    "seed manifest contains an invalid relative path"
                );
                assert_eq!(fs::read(sibling).expect("sibling"), b"abc");
            }

            #[test]
            fn refuses_missing_artifacts() {
                let root = tempdir().expect("root");
                fs::write(
                    root.path().join("rti-seed-manifest.json"),
                    b"[[\"artifact\",3]]",
                )
                .expect("manifest");
                assert_eq!(
                    validate_manifest(root.path())
                        .expect_err("missing artifact")
                        .kind(),
                    io::ErrorKind::NotFound
                );
            }

            #[test]
            fn refuses_artifacts_with_a_different_size() {
                let root = tempdir().expect("root");
                fs::write(
                    root.path().join("rti-seed-manifest.json"),
                    b"[[\"artifact\",3]]",
                )
                .expect("manifest");
                fs::write(root.path().join("artifact"), b"x").expect("short");
                assert_eq!(
                    validate_manifest(root.path())
                        .expect_err("wrong length")
                        .to_string(),
                    "seed manifest no longer matches artifact sizes"
                );
            }

            #[test]
            fn admits_a_complete_regular_artifact() {
                let root = tempdir().expect("root");
                fs::write(
                    root.path().join("rti-seed-manifest.json"),
                    b"[[\"artifact\",3]]",
                )
                .expect("manifest");
                fs::write(root.path().join("artifact"), b"abc").expect("artifact");
                validate_manifest(root.path()).expect("complete");
            }

            #[test]
            fn rejects_empty_completion_manifests() {
                let root = tempdir().expect("root");
                fs::write(root.path().join("rti-seed-manifest.json"), b"[]").expect("manifest");
                assert_eq!(
                    validate_manifest(root.path())
                        .expect_err("empty manifest")
                        .to_string(),
                    "seed manifest contains no dependency artifacts"
                );
            }

            #[test]
            fn refuses_a_directory_listed_as_an_artifact() {
                let root = tempdir().expect("root");
                fs::create_dir_all(root.path().join("artifact")).expect("directory");
                fs::write(
                    root.path().join("rti-seed-manifest.json"),
                    b"[[\"artifact\",0]]",
                )
                .expect("manifest");
                assert_eq!(
                    validate_manifest(root.path())
                        .expect_err("non-file artifact")
                        .to_string(),
                    "seed manifest no longer matches artifact sizes"
                );
                assert!(root.path().join("artifact").is_dir());
            }
            #[test]
            fn refuses_an_exclusive_publisher_without_creating_a_destination() {
                let root = tempdir().expect("root");
                let target = tempdir().expect("target");
                let source = super::super::super::fixture_dependency(target.path(), b"pristine");
                let cache = super::super::super::fixture_seed(root.path(), source.path());
                cache.publish(target.path()).expect("completed seed");
                let publication = fs::OpenOptions::new()
                    .write(true)
                    .open(root.path().join("publication.lock"))
                    .expect("lock file");
                publication.try_lock().expect("exclusive publisher");
                let destination = root.path().join("destination");
                let error = cache
                    .restore(&destination)
                    .expect_err("busy seed must be a cold miss");
                assert_eq!(
                    error.to_string(),
                    "lock acquisition failed because the operation would block"
                );
                assert!(!destination.exists());
                assert_eq!(
                    fs::read(
                        cache
                            .snapshot
                            .join("debug/deps/libdependency-000000000000abcd.rlib")
                    )
                    .expect("seed remains"),
                    b"pristine"
                );
            }

            #[test]
            fn restores_disjoint_task_bytes() {
                let root = tempdir().expect("root");
                let snapshot = root.path().join("snapshot");
                fs::create_dir_all(snapshot.join("debug/deps")).expect("snapshot");
                let source = fixture_unit(&snapshot, "dependency", "000000000000abcd", &[], false);
                fs::write(
                    snapshot.join("debug/deps/libdependency-000000000000abcd.rlib"),
                    b"pristine",
                )
                .expect("artifact");
                let cache = Seed {
                    root: root.path().to_path_buf(),
                    workspace: root.path().to_path_buf(),
                    snapshot,
                    immutable_roots: vec![source.path().to_path_buf()],
                };
                fs::write(
                    cache.snapshot.join("rti-seed-manifest.json"),
                    serde_json::to_vec(
                        &super::super::super::manifest(&cache.snapshot).expect("manifest"),
                    )
                    .expect("json"),
                )
                .expect("manifest file");
                let first = root.path().join("first");
                let second = root.path().join("second");
                cache.restore(&first).expect("first");
                cache.restore(&second).expect("second");
                fs::write(
                    first.join("debug/deps/libdependency-000000000000abcd.rlib"),
                    b"first writer",
                )
                .expect("write");
                assert_eq!(
                    fs::read(second.join("debug/deps/libdependency-000000000000abcd.rlib"))
                        .expect("second"),
                    b"pristine"
                );
                assert_eq!(
                    fs::read(
                        cache
                            .snapshot
                            .join("debug/deps/libdependency-000000000000abcd.rlib")
                    )
                    .expect("seed"),
                    b"pristine"
                );
            }
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::inline_modules,
    reason = "property contracts use isolated filesystem fixtures"
)]
mod proptests {
    #[cfg(unix)]
    mod private_root {
        use super::super::{private_root, validate_private_directory};
        use proptest::collection::vec;
        use proptest::prelude::*;
        use rustix::process::geteuid;
        use std::fs;
        use std::io::ErrorKind;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        use tempfile::tempdir;
        const MODE_END: u32 = 0o1000;
        proptest! {
            #[test]
            fn admits_exactly_owner_only_modes(mode in 0..MODE_END) {
                let parent = tempdir().expect("parent");
                let root = private_root(parent.path()).expect("private root");
                fs::set_permissions(&root, fs::Permissions::from_mode(mode)).expect("fixture mode");
                let admitted = private_root(parent.path());
                fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("cleanup mode");
                prop_assert_eq!(admitted.is_ok(), mode.trailing_zeros() >= 6);
            }

            #[test]
            fn admits_exactly_private_modes_for_the_directory_owner(
                owner in prop_oneof![Just(geteuid().as_raw()), any::<u32>()],
                mode in prop_oneof![Just(0o700), 0..MODE_END],
            ) {
                let root = tempdir().expect("root");
                fs::set_permissions(root.path(), fs::Permissions::from_mode(mode)).expect("mode");
                let metadata = fs::symlink_metadata(root.path()).expect("metadata");
                let admitted = validate_private_directory(&metadata, owner);
                fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("cleanup");
                prop_assert_eq!(admitted.is_ok(), owner == metadata.uid() && mode.trailing_zeros() >= 6);
            }

            #[test]
            fn refuses_every_generated_missing_parent(name in "[a-z]{1,16}") {
                let parent = tempdir().expect("parent");
                let missing = parent.path().join(name);
                let error = private_root(&missing).expect_err("missing parent");
                prop_assert_eq!(error.kind(), ErrorKind::NotFound);
                prop_assert!(!missing.exists());
            }

            #[test]
            fn preserves_every_generated_file_parent(bytes in vec(any::<u8>(), 0..128)) {
                let parent = tempdir().expect("parent");
                let file = parent.path().join("file");
                fs::write(&file, &bytes).expect("file");
                let error = private_root(&file).expect_err("file parent");
                prop_assert_eq!(error.kind(), ErrorKind::NotADirectory);
                prop_assert_eq!(fs::read(file).expect("file"), bytes);
            }

            #[test]
            fn preserves_every_generated_existing_file(bytes in vec(any::<u8>(), 0..128)) {
                let parent = tempdir().expect("parent");
                let root = private_root(parent.path()).expect("root");
                fs::remove_dir(&root).expect("remove directory");
                fs::write(&root, &bytes).expect("file");
                let error = private_root(parent.path()).expect_err("file refused");
                prop_assert_eq!(error.to_string(), "build cache must be an owner-only real directory");
                prop_assert_eq!(fs::read(root).expect("file"), bytes);
            }
        }
    }
    mod seed {
        mod prepare {
            use super::super::super::{fixture_dependency, fixture_seed};
            use proptest::collection::vec;
            use proptest::prelude::*;
            use std::fs;
            use std::io::ErrorKind;
            use tempfile::tempdir;
            proptest! {
                #[test]
                fn keeps_cold_targets_absent_and_restores_warm_bytes(
                    bytes in vec(any::<u8>(), 0..128),
                ) {
                    let root = tempdir().expect("root");
                    let inventory = root.path().join("inventory");
                    let source = fixture_dependency(&inventory, &bytes);
                    let cache = fixture_seed(root.path(), source.path());
                    let cold = root.path().join("cold");
                    cache.prepare(&cold).expect("cold fallback");
                    prop_assert!(!cold.exists());
                    prop_assert!(!cache.snapshot.exists());
                    cache.publish(&inventory).expect("publish");
                    fs::remove_dir_all(inventory).expect("remove original target");
                    let warm = root.path().join("warm");
                    cache.prepare(&warm).expect("warm copy");
                    prop_assert_eq!(
                        fs::read(warm.join("debug/deps/libdependency-000000000000abcd.rlib"))
                            .expect("restored artifact"),
                        bytes,
                    );
                }

                #[test]
                fn preserves_every_generated_file_parent(bytes in vec(any::<u8>(), 0..128)) {
                    let root = tempdir().expect("root");
                    let parent = root.path().join("file");
                    fs::write(&parent, &bytes).expect("file parent");
                    let cache = fixture_seed(root.path(), root.path());
                    let error = cache.prepare(&parent.join("target")).expect_err("file parent");
                    prop_assert_eq!(error.kind(), ErrorKind::NotADirectory);
                    prop_assert_eq!(fs::read(parent).expect("preserved parent"), bytes);
                    prop_assert!(!cache.snapshot.exists());
                }

                #[test]
                fn refuses_existing_targets_without_touching_their_bytes(
                    bytes in vec(any::<u8>(), 0..128),
                ) {
                    let root = tempdir().expect("root");
                    let target = root.path().join("target");
                    let source = fixture_dependency(&target, &bytes);
                    let cache = fixture_seed(root.path(), source.path());
                    let error = cache.prepare(&target).expect_err("existing target refused");
                    prop_assert_eq!(error.to_string(), "cache target must be fresh");
                    prop_assert_eq!(
                        fs::read(target.join("debug/deps/libdependency-000000000000abcd.rlib"))
                            .expect("preserved"),
                        bytes,
                    );
                    prop_assert!(!cache.snapshot.exists());
                }
            }
        }
        mod publish {
            use super::super::super::{fixture_dependency, fixture_seed, publication_budget};
            use proptest::collection::vec;
            use proptest::prelude::*;
            use std::fs;
            use std::io::ErrorKind;
            #[cfg(unix)]
            use std::os::unix::fs::symlink;
            use tempfile::tempdir;
            const BYTE_CEILING: u64 = 2 * 1024 * 1024 * 1024;
            const BYTE_END: u64 = BYTE_CEILING + 1;
            const BYTE_START: u64 = BYTE_CEILING - 1;
            const SNAPSHOT_END: u8 = 9;
            const SPLIT_END: u8 = 2;
            proptest! {
                #[test]
                fn replaces_invalid_snapshots_for_every_generated_payload(
                    bytes in vec(any::<u8>(), 0..128),
                ) {
                    let root = tempdir().expect("root");
                    let target = root.path().join("target");
                    let source = fixture_dependency(&target, &bytes);
                    let cache = fixture_seed(root.path(), source.path());
                    fs::create_dir_all(&cache.snapshot).expect("invalid snapshot");
                    fs::write(cache.snapshot.join("rti-seed-manifest.json"), b"invalid")
                        .expect("invalid manifest");
                    fs::write(cache.snapshot.join("obsolete"), b"old bytes").expect("old artifact");
                    cache.publish(&target).expect("replacement");
                    prop_assert!(!cache.snapshot.join("obsolete").exists());
                    let restored = root.path().join("restored");
                    cache.restore(&restored).expect("complete replacement");
                    prop_assert_eq!(
                        fs::read(restored.join("debug/deps/libdependency-000000000000abcd.rlib"))
                            .expect("restored artifact"),
                        bytes,
                    );
                }

                #[test]
                fn preserves_complete_snapshots_and_withholds_absent_targets(
                    bytes in vec(any::<u8>(), 0..128),
                ) {
                    let root = tempdir().expect("root");
                    let target = root.path().join("target");
                    let source = fixture_dependency(&target, &bytes);
                    let cache = fixture_seed(root.path(), source.path());
                    cache.publish(&root.path().join("missing")).expect("missing build");
                    prop_assert!(!cache.snapshot.exists());
                    cache.publish(&target).expect("first publication");
                    fs::write(
                        target.join("debug/deps/libdependency-000000000000abcd.rlib"),
                        b"later inventory write",
                    ).expect("later write");
                    cache.publish(&target).expect("completed snapshot reused");
                    prop_assert_eq!(
                        fs::read(cache.snapshot.join("debug/deps/libdependency-000000000000abcd.rlib"))
                            .expect("original snapshot"),
                        bytes,
                    );
                }

                #[test]
                fn budget_refuses_every_generated_missing_root(name in "[a-z]{1,16}") {
                    let parent = tempdir().expect("parent");
                    let missing = parent.path().join(name);
                    let error = publication_budget(&missing, &missing.join("stage"), &missing.join("old"))
                        .expect_err("missing root");
                    prop_assert_eq!(error.kind(), ErrorKind::NotFound);
                    prop_assert!(!missing.exists());
                }

                #[test]
                fn budget_preserves_every_generated_staging_file(bytes in vec(any::<u8>(), 0..128)) {
                    let root = tempdir().expect("root");
                    let staging = root.path().join("stage");
                    fs::write(&staging, &bytes).expect("file");
                    let error = publication_budget(root.path(), &staging, &root.path().join("old"))
                        .expect_err("staging file");
                    prop_assert_eq!(error.kind(), ErrorKind::NotADirectory);
                    prop_assert_eq!(fs::read(staging).expect("file"), bytes);
                }

                #[test]
                fn budget_admits_exactly_fewer_than_eight_retained_snapshots(count in 0..=SNAPSHOT_END) {
                    let root = tempdir().expect("root");
                    let staging = root.path().join("stage");
                    let replacing = root.path().join("old");
                    fs::create_dir_all(&staging).expect("stage");
                    fs::create_dir_all(&replacing).expect("old");
                    fs::write(root.path().join("lock"), b"ignored file").expect("lock");
                    for index in 0..count {
                        let snapshot = root.path().join(index.to_string());
                        fs::create_dir_all(&snapshot).expect("snapshot");
                        fs::write(snapshot.join("artifact"), b"retained").expect("artifact");
                    }
                    let observed = publication_budget(root.path(), &staging, &replacing)
                        .map_err(|error| error.to_string());
                    let expected = if count < 8 {
                        Ok(())
                    } else {
                        Err("dependency cache publication budget exhausted".to_owned())
                    };
                    prop_assert_eq!(observed, expected);
                    for index in 0..count {
                        prop_assert_eq!(fs::read(root.path().join(index.to_string()).join("artifact"))
                            .expect("retained"), b"retained");
                    }
                }

                #[test]
                fn budget_admits_exactly_two_gibibytes_across_retained_and_staging_files(
                    length in BYTE_START..=BYTE_END,
                    in_staging in any::<bool>(),
                    split in 0..=SPLIT_END,
                ) {
                    let root = tempdir().expect("root");
                    let staging = root.path().join("stage");
                    let retained = root.path().join("retained");
                    fs::create_dir_all(&staging).expect("stage");
                    fs::create_dir_all(&retained).expect("retained");
                    let directory = if in_staging { &staging } else { &retained };
                    let artifact = directory.join("artifact");
                    let small_directory = if in_staging { &retained } else { &staging };
                    let small_artifact = small_directory.join("artifact");
                    let small_length = u64::from(split);
                    let large_length = length.checked_sub(small_length).expect("small split");
                    fs::File::create(&artifact).expect("file").set_len(large_length).expect("sparse length");
                    fs::File::create(&small_artifact).expect("small file")
                        .set_len(small_length).expect("small length");
                    let observed = publication_budget(root.path(), &staging, &root.path().join("old"))
                        .map_err(|error| error.to_string());
                    let expected = if length <= BYTE_CEILING {
                        Ok(())
                    } else {
                        Err("dependency cache publication budget exhausted".to_owned())
                    };
                    prop_assert_eq!(observed, expected);
                    prop_assert_eq!(fs::metadata(artifact).expect("retained metadata").len(), large_length);
                    prop_assert_eq!(fs::metadata(small_artifact).expect("small metadata").len(), small_length);
                }

                #[test]
                fn publishes_pristine_dependencies_without_results(
                    bytes in vec(any::<u8>(), 0..128),
                ) {
                    let root = tempdir().expect("root");
                    let target = root.path().join("target");
                    let source = fixture_dependency(&target, &bytes);
                    let cache = fixture_seed(root.path(), source.path());
                    fs::write(target.join("old.profraw"), &bytes).expect("profile");
                    cache.publish(&target).expect("publish");
                    prop_assert_eq!(
                        fs::read(cache.snapshot.join("debug/deps/libdependency-000000000000abcd.rlib"))
                            .expect("seed"),
                        bytes,
                    );
                    prop_assert!(!cache.snapshot.join("old.profraw").exists());
                }

                #[cfg(unix)]
                #[test]
                fn refuses_retained_links_for_every_generated_payload(
                    bytes in vec(any::<u8>(), 0..128),
                ) {
                    let root = tempdir().expect("root");
                    let target = tempdir().expect("target");
                    let source = fixture_dependency(target.path(), &bytes);
                    let cache = fixture_seed(root.path(), source.path());
                    let retained = root.path().join("retained");
                    fs::create_dir_all(&retained).expect("retained snapshot");
                    let artifact = target.path()
                        .join("debug/deps/libdependency-000000000000abcd.rlib");
                    symlink(&artifact, retained.join("artifact")).expect("link");
                    let error = cache.publish(target.path()).expect_err("link refusal");
                    prop_assert_eq!(
                        error.to_string(),
                        "seed manifest cannot admit links or special files",
                    );
                    prop_assert!(!cache.snapshot.exists());
                    prop_assert_eq!(
                        fs::read_link(retained.join("artifact")).expect("preserved link"),
                        artifact.as_path(),
                    );
                    prop_assert_eq!(fs::read(artifact).expect("preserved build"), bytes);
                }
            }
        }
        mod restore {
            use super::super::super::{
                fixture_dependency, fixture_seed, manifest, validate_manifest,
            };
            use core::ops::RangeInclusive;
            use proptest::collection::vec;
            use proptest::prelude::*;
            use std::fs;
            use std::io;
            use std::path::PathBuf;
            use tempfile::tempdir;
            const INVALID_LENGTH_LIMIT: usize = 16;
            const MANIFEST_BYTES: RangeInclusive<usize> = 0x007f_fffe..=0x0080_0002;
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn admits_only_manifests_within_the_shared_byte_limit(bytes in MANIFEST_BYTES) {
                    let root = tempdir().expect("root");
                    let files = super::super::super::fixture_manifest_bytes(root.path(), bytes);
                    let result = super::super::super::SeedManifest::try_new(root.path(), files);
                    prop_assert_eq!(result.is_ok(), bytes <= 8 * 1024 * 1024);
                    if let Ok(admitted) = result {
                        prop_assert_eq!(serde_json::to_vec(&admitted).expect("wire").len(), bytes);
                    } else {
                        let error = result.err().expect("oversized manifest");
                        prop_assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                        prop_assert_eq!(error.to_string(), "cache control input exceeds 8 MiB");
                    }
                }
            }
            proptest! {
                #[test]
                fn preserves_the_first_manifest_entry_refusal(
                    name in "[a-z]{1,12}",
                    missing_first in any::<bool>(),
                ) {
                    let root = tempdir().expect("root");
                    let length: u64 = 0;
                    let missing = (PathBuf::from(&name), length);
                    let invalid = (PathBuf::from("..").join(name), length);
                    let entries = if missing_first { [missing, invalid] } else { [invalid, missing] };
                    fs::write(
                        root.path().join("rti-seed-manifest.json"),
                        serde_json::to_vec(&entries).expect("manifest wire"),
                    ).expect("manifest");
                    let error = validate_manifest(root.path()).expect_err("first entry refused");
                    if missing_first {
                        prop_assert_eq!(error.kind(), io::ErrorKind::NotFound);
                    } else {
                        prop_assert_eq!(error.to_string(), "seed manifest contains an invalid relative path");
                    }
                }

                #[test]
                fn round_trips_generated_regular_artifacts(
                    name in "[a-z]{1,12}",
                    bytes in vec(any::<u8>(), 0..128),
                ) {
                    let root = tempdir().expect("root");
                    let directory = root.path().join("nested");
                    fs::create_dir_all(&directory).expect("nested directory");
                    fs::write(directory.join(&name), &bytes).expect("artifact");
                    let files = manifest(root.path()).expect("producer manifest");
                    let length = u64::try_from(bytes.len()).expect("bounded fixture length");
                    prop_assert_eq!(
                        files.as_slice(),
                        &[(PathBuf::from("nested").join(name), length)],
                    );
                    let admitted = super::super::super::SeedManifest::try_new(root.path(), files)
                        .expect("admitted producer manifest");
                    let wire = serde_json::to_vec(&admitted).expect("manifest json");
                    let decoded = serde_json::from_slice(&wire).expect("wire entries");
                    let restored = super::super::super::SeedManifest::try_new(root.path(), decoded)
                        .expect("admitted consumer manifest");
                    let restored_wire = serde_json::to_vec(&restored).expect("round-trip wire");
                    prop_assert_eq!(restored_wire.as_slice(), wire.as_slice());
                    fs::write(
                        root.path().join("rti-seed-manifest.json"), wire,
                    ).expect("completion manifest");
                    prop_assert!(validate_manifest(root.path()).is_ok());
                }

                #[test]
                fn refuses_existing_escaped_artifacts_for_every_generated_payload(
                    absolute in any::<bool>(),
                    bytes in vec(any::<u8>(), 0..128),
                ) {
                    let owner = tempdir().expect("owner");
                    let root = owner.path().join("snapshot");
                    fs::create_dir_all(&root).expect("snapshot");
                    let sibling = owner.path().join("escape");
                    fs::write(&sibling, &bytes).expect("owned sibling");
                    let length = u64::try_from(bytes.len()).expect("bounded fixture length");
                    let path = if absolute {
                        sibling.clone()
                    } else {
                        PathBuf::from("../escape")
                    };
                    fs::write(
                        root.join("rti-seed-manifest.json"),
                        serde_json::to_vec(&[(path, length)])
                            .expect("manifest json"),
                    ).expect("completion manifest");
                    let error = validate_manifest(&root).expect_err("escape refused");
                    prop_assert_eq!(
                        error.to_string(),
                        "seed manifest contains an invalid relative path",
                    );
                    prop_assert_eq!(fs::read(sibling).expect("owned sibling"), bytes);
                }

                #[test]
                fn refuses_missing_completion_manifests(name in "[a-z]{1,12}") {
                    let owner = tempdir().expect("owner");
                    let root = owner.path().join(name);
                    fs::create_dir_all(&root).expect("snapshot");
                    let error = validate_manifest(&root).expect_err("missing manifest");
                    prop_assert_eq!(error.kind(), io::ErrorKind::NotFound);
                    prop_assert!(!root.join("rti-seed-manifest.json").exists());
                }

                #[test]
                fn refuses_invalid_completion_json(length in 1..INVALID_LENGTH_LIMIT) {
                    let root = tempdir().expect("root");
                    let bytes = vec![b'!'; length];
                    let path = root.path().join("rti-seed-manifest.json");
                    fs::write(&path, &bytes).expect("manifest");
                    let error = validate_manifest(root.path()).expect_err("invalid json");
                    prop_assert_eq!(error.to_string(), "expected value at line 1 column 1");
                    prop_assert_eq!(fs::read(path).expect("preserved manifest"), bytes);
                }

                #[test]
                fn refuses_empty_completion_manifests(spaces in " {0,16}") {
                    let root = tempdir().expect("root");
                    let bytes = format!("{spaces}[]{spaces}").into_bytes();
                    let path = root.path().join("rti-seed-manifest.json");
                    fs::write(&path, &bytes).expect("manifest");
                    let error = validate_manifest(root.path()).expect_err("empty manifest");
                    prop_assert_eq!(
                        error.to_string(),
                        "seed manifest contains no dependency artifacts",
                    );
                    prop_assert_eq!(fs::read(path).expect("preserved manifest"), bytes);
                }

                #[test]
                fn refuses_missing_artifacts(name in "[a-z]{1,12}") {
                    let root = tempdir().expect("root");
                    let length: u64 = 0;
                    fs::write(
                        root.path().join("rti-seed-manifest.json"),
                        serde_json::to_vec(&[(&name, length)]).expect("json"),
                    ).expect("manifest");
                    let error = validate_manifest(root.path()).expect_err("missing artifact");
                    prop_assert_eq!(error.kind(), io::ErrorKind::NotFound);
                    prop_assert!(!root.path().join(name).exists());
                }

                #[test]
                fn refuses_artifacts_with_a_different_size(bytes in vec(any::<u8>(), 0..128)) {
                    let root = tempdir().expect("root");
                    let path = root.path().join("artifact");
                    fs::write(&path, &bytes).expect("artifact");
                    let length = u64::try_from(bytes.len())
                        .expect("bounded length")
                        .checked_add(1)
                        .expect("bounded increment");
                    fs::write(
                        root.path().join("rti-seed-manifest.json"),
                        serde_json::to_vec(&[("artifact", length)]).expect("json"),
                    ).expect("manifest");
                    let error = validate_manifest(root.path()).expect_err("changed length");
                    prop_assert_eq!(
                        error.to_string(),
                        "seed manifest no longer matches artifact sizes",
                    );
                    prop_assert_eq!(fs::read(path).expect("preserved artifact"), bytes);
                }

                #[test]
                fn refuses_directories_listed_as_artifacts(name in "[a-z]{1,12}") {
                    let root = tempdir().expect("root");
                    let path = root.path().join(&name);
                    fs::create_dir_all(&path).expect("directory");
                    let length: u64 = 0;
                    fs::write(
                        root.path().join("rti-seed-manifest.json"),
                        serde_json::to_vec(&[(&name, length)]).expect("json"),
                    ).expect("manifest");
                    let error = validate_manifest(root.path()).expect_err("non-file artifact");
                    prop_assert_eq!(
                        error.to_string(),
                        "seed manifest no longer matches artifact sizes",
                    );
                    prop_assert!(path.is_dir());
                }
            }
            proptest! {
                #[test]
                fn keeps_seed_and_sibling_bytes_independent(
                    bytes in vec(any::<u8>(), 0..128),
                ) {
                    let root = tempdir().expect("root");
                    let target = root.path().join("target");
                    let source = fixture_dependency(&target, &bytes);
                    let cache = fixture_seed(root.path(), source.path());
                    cache.publish(&target).expect("publish");
                    let clone = root.path().join("clone");
                    cache.restore(&clone).expect("restore");
                    fs::write(
                        clone.join("debug/deps/libdependency-000000000000abcd.rlib"),
                        b"task write",
                    ).expect("write");
                    prop_assert_eq!(
                        fs::read(cache.snapshot.join("debug/deps/libdependency-000000000000abcd.rlib"))
                            .expect("seed"),
                        bytes,
                    );
                }
            }
        }
        mod try_new {
            use super::super::super::Seed;
            use crate::model::repository::{
                BuildConfiguration, FeatureSelection, Profile, TargetTriple, ToolName, ToolProbe,
                ToolVersions, Version, fixture_cargo_execution_inputs,
            };
            use proptest::prelude::*;
            use std::fs;
            use std::io::ErrorKind;
            use tempfile::tempdir;
            proptest! {
                #[test]
                fn refuses_missing_inputs_without_creating_a_cache(
                    missing_workspace in any::<bool>(),
                    name in "[a-z]{1,12}",
                ) {
                    let root = tempdir().expect("root");
                    let cache_root = root.path().join("cache");
                    let present_lock = root.path().join("Cargo.lock");
                    fs::write(&present_lock, b"locked resolution").expect("lockfile");
                    let (workspace, lock) = if missing_workspace {
                        (root.path().join(format!("missing-workspace-{name}")), present_lock.clone())
                    } else {
                        (root.path().to_path_buf(), root.path().join(format!("missing-lock-{name}")))
                    };
                    let configuration = BuildConfiguration {
                        target: TargetTriple::parse("aarch64-apple-darwin").expect("target"),
                        profile: Profile::Test,
                        features: FeatureSelection::Default,
                    };
                    let tools = ToolVersions::new(vec![
                        (ToolName::Rustc, Version::parse("1.98.1").expect("version")),
                    ]).expect("tools");
                    let error = Seed::try_new(
                        &cache_root, &workspace, &lock, &configuration, &tools,
                        fixture_cargo_execution_inputs(), &[],
                    ).expect_err("missing input");
                    prop_assert_eq!(error.kind(), ErrorKind::NotFound);
                    prop_assert!(!cache_root.exists());
                    prop_assert_eq!(fs::read(present_lock).expect("preserved lock"), b"locked resolution");
                }

                #[test]
                fn keys_exact_builds_and_ignores_coverage_tools(build in "[a-z]{1,16}") {
                    let root = tempdir().expect("root");
                    let lock = root.path().join("Cargo.lock");
                    fs::write(&lock, b"locked resolution").expect("lockfile");
                    let configuration = BuildConfiguration {
                        target: TargetTriple::parse("aarch64-apple-darwin").expect("target"),
                        profile: Profile::Test,
                        features: FeatureSelection::Default,
                    };
                    let probes = vec![
                        ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (first)").expect("cargo"),
                        ToolProbe::parse(ToolName::Rustc, &format!("rustc 1.98.1 ({build})")).expect("rustc"),
                        ToolProbe::parse(ToolName::CargoNextest, "cargo-nextest 0.9.122").expect("nextest"),
                        ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.7").expect("coverage"),
                    ];
                    let tools = ToolVersions::from_probes(probes.clone()).expect("tools");
                    let inputs = fixture_cargo_execution_inputs();
                    let original = Seed::try_new(
                        root.path(), root.path(), &lock, &configuration, &tools, inputs, &[],
                    ).expect("original");
                    for (tool, report, same_key) in [
                        (ToolName::Rustc, format!("rustc 1.98.1 ({build}changed)"), false),
                        (ToolName::CargoLlvmCov, String::from("cargo-llvm-cov 0.8.8"), true),
                    ] {
                        let changed_tools = ToolVersions::from_probes(probes.iter().map(|probe| {
                            if probe.tool() == tool {
                                ToolProbe::parse(tool, &report).expect("changed probe")
                            } else {
                                probe.clone()
                            }
                        }).collect()).expect("changed tools");
                        let changed = Seed::try_new(
                            root.path(), root.path(), &lock, &configuration, &changed_tools, inputs, &[],
                        ).expect("changed tool");
                        prop_assert_eq!(original.snapshot == changed.snapshot, same_key);
                    }
                }

                #[test]
                fn separates_every_generated_lock_change(lock in "[a-z]{1,40}") {
                    let root = tempdir().expect("root");
                    let workspace = root.path().join("workspace");
                    fs::create_dir_all(&workspace).expect("workspace");
                    let path = root.path().join("Cargo.lock");
                    fs::write(&path, &lock).expect("lock");
                    let configuration = BuildConfiguration {
                        target: TargetTriple::parse("aarch64-apple-darwin").expect("target"),
                        profile: Profile::Test,
                        features: FeatureSelection::Default,
                    };
                    let tools = ToolVersions::new(vec![
                        (ToolName::Rustc, Version::parse("1.98.1").expect("version")),
                    ]).expect("tools");
                    let first = Seed::try_new(
                        root.path(), &workspace, &path, &configuration, &tools,
                        fixture_cargo_execution_inputs(), &[],
                    ).expect("seed");
                    fs::write(&path, format!("{lock}different")).expect("changed lock");
                    let second = Seed::try_new(
                        root.path(), &workspace, &path, &configuration, &tools,
                        fixture_cargo_execution_inputs(), &[],
                    ).expect("seed");
                    prop_assert_ne!(first.snapshot, second.snapshot);
                }
            }
        }
    }
}
