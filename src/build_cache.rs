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
use crate::model::digest::Encoder;
use crate::model::repository::{BuildConfiguration, CargoExecutionInputs};
use crate::model::repository::{ToolName, ToolVersions};
use crate::process::Cancellation;
use crate::target_budget;
#[cfg(unix)]
use rustix::process::geteuid;
#[cfg(unix)]
use std::fs::DirBuilder;
use std::fs::{self, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::path::{Component, Path};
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

#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "methods follow admission, restoration, and publication"
)]
impl Seed {
    /// Separates branch instrumentation and its exact drivers from stable builds.
    pub(crate) fn for_coverage(&self, tools: &ToolVersions, toolchain: &str) -> Self {
        let mut key = Encoder::new();
        key.field("rti/branch-dependencies/v1;branch;no-cfg-coverage;no-cfg-coverage-nightly")
            .field_bytes(self.snapshot.as_os_str().as_encoded_bytes())
            .field(toolchain);
        for (tool, version) in tools.pins() {
            if !matches!(
                tool,
                ToolName::CargoBranchCoverage
                    | ToolName::RustcBranchCoverage
                    | ToolName::CargoLlvmCov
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
        Self {
            root: self.root.clone(),
            snapshot: self.root.join(key.finish().to_string()),
            workspace: self.workspace.clone(),
            immutable_roots: self.immutable_roots.clone(),
        }
    }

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
        key.field("rti/pristine-dependencies/v8")
            .field_bytes(canonical.as_os_str().as_encoded_bytes())
            .field(&inputs.configuration_graph().to_string())
            .field(&inputs.inherited_environment().to_string())
            .field_bytes(&target_budget::read_control_file(lockfile)?)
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
                    .and_then(|files| {
                        target_budget::write_control(&files).and_then(|bytes| {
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

/// Reuses pristine dependencies around one operation without caching its result.
///
/// The operation retains its own preparation-error policy. A refused or
/// cancelled operation never publishes its target, and publication failures
/// cannot replace the operation's result.
#[expect(
    clippy::redundant_pub_crate,
    reason = "the pipeline consumes this private cache lifecycle operation"
)]
pub(crate) fn reuse_dependencies<T, E>(
    seed: Option<&Seed>,
    target: &Path,
    cancellation: &Cancellation,
    work: impl FnOnce(io::Result<()>) -> Result<T, E>,
) -> Result<T, E> {
    let prepared = match seed {
        Some(cache) if !cancellation.requested() => cache.prepare(target),
        _ => Ok(()),
    };
    let result = work(prepared);
    if result.is_ok()
        && !cancellation.requested()
        && let Some(cache) = seed
    {
        let _published = cache.publish(target);
    }
    result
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
    target_budget::TargetBudget::new(root, MAX_RETAINED_BYTES)
        .read_directory(root)
        .and_then(|entries| {
            entries
                .into_iter()
                .try_fold(empty, |(snapshots, bytes), entry| {
                    let path = entry.path();
                    if path == staging || path == replacing {
                        return Ok((snapshots, bytes));
                    }
                    entry.file_type().and_then(|kind| {
                        if !kind.is_dir() {
                            return Ok((snapshots, bytes));
                        }
                        let count = snapshots.checked_add(1).unwrap_or(u64::MAX);
                        if count >= MAX_SNAPSHOTS {
                            return Err(publication_budget_exhausted());
                        }
                        retained_bytes(&path, bytes).map(|retained| (count, retained))
                    })
                })
        })
        .and_then(|(_, bytes)| retained_bytes(staging, bytes).map(|_| ()))
}

/// Uses one refusal representation for every publication accounting bound.
fn publication_budget_exhausted() -> io::Error {
    io::Error::other("dependency cache publication budget exhausted")
}

/// Stops cumulative payload accounting at the publication ceiling.
#[expect(
    clippy::return_and_then,
    reason = "remaining quota and manifest accounting share one fallible result chain"
)]
fn retained_bytes(directory: &Path, initial: u64) -> io::Result<u64> {
    MAX_RETAINED_BYTES
        .checked_sub(initial)
        .ok_or_else(publication_budget_exhausted)
        .and_then(|remaining| {
            let mut budget = target_budget::TargetBudget::new(directory, remaining);
            manifest_directory(directory, &mut budget).and_then(|files| {
                files.into_iter().try_fold(initial, |total, (_, length)| {
                    total
                        .checked_add(length)
                        .filter(|bytes| *bytes <= MAX_RETAINED_BYTES)
                        .ok_or_else(publication_budget_exhausted)
                })
            })
        })
}

/// Records every copied regular artifact before an immutable seed is published.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "publication owns a bounded manifest walk"
    )
)]
fn manifest(directory: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    manifest_directory(
        directory,
        &mut target_budget::TargetBudget::new(directory, MAX_RETAINED_BYTES),
    )
}

/// Visits only bounded paths, entries and metadata before retaining manifest rows.
#[expect(
    clippy::filetype_is_file,
    reason = "links and special files cannot become reusable artifacts"
)]
#[expect(
    clippy::return_and_then,
    reason = "manifest rows compose fallible metadata and recursion without changing their I/O causes"
)]
fn manifest_directory(
    directory: &Path,
    budget: &mut target_budget::TargetBudget<'_>,
) -> io::Result<Vec<(PathBuf, u64)>> {
    let mut files = Vec::new();
    budget
        .read_directory(directory)
        .and_then(|entries| {
            entries.into_iter().try_for_each(|entry| {
                let name = PathBuf::from(entry.file_name());
                entry.file_type().and_then(|kind| {
                    if kind.is_dir() {
                        manifest_directory(&entry.path(), budget).map(|nested| {
                            for (path, length) in nested {
                                files.push((name.join(path), length));
                            }
                        })
                    } else if kind.is_file() {
                        entry
                            .metadata()
                            .map(|metadata| files.push((name, metadata.len())))
                    } else {
                        Err(io::Error::other(
                            "seed manifest cannot admit links or special files",
                        ))
                    }
                })
            })
        })
        .map(|()| files)
}

/// A partially reaped or corrupted snapshot is a cold cache miss.
fn validate_manifest(root: &Path) -> io::Result<()> {
    let bytes = target_budget::read_control_file(&root.join("rti-seed-manifest.json"))?;
    let files: Vec<(PathBuf, u64)> = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if files.is_empty() {
        return Err(io::Error::other(
            "seed manifest contains no dependency artifacts",
        ));
    }
    for (path, length) in files {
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
    Ok(())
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
#[expect(
    clippy::single_call_fn,
    reason = "cache admission owns directory validation"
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

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::inline_modules,
    reason = "direct cache contracts use owned filesystem fixtures"
)]
mod tests {
    #[cfg(unix)]
    mod reuse_dependencies {

        use crate::build_cache::reuse_dependencies;
        use crate::build_cache::tests::{persistent_fixture, snapshot_fixture};
        use crate::failure::FailureClass;
        use crate::process::Cancellation;
        use core::cell::Cell;
        use std::ffi::OsString;
        use std::os::unix::fs::MetadataExt as _;
        use std::path::PathBuf;
        use std::{fs, io};

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one public policy Act has a complete independent filesystem frame"
        )]
        #[expect(
            clippy::cognitive_complexity,
            reason = "the linear public Act oracle checks each independent filesystem frame"
        )]
        fn publishes_after_successful_cold_work() {
            let fixture = persistent_fixture(b"dependency");
            let cancellation = Cancellation::new();
            let mut input_directories = fixture.input_directories.clone();
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .push((OsString::from("worker"), 0o040_000));
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .sort_unstable();
            let expected_cache_entries = vec![
                OsString::from("publication.lock"),
                fixture
                    .seed
                    .snapshot
                    .file_name()
                    .expect("snapshot name")
                    .to_os_string(),
            ];
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    prepared.expect("eligible preparation or disabled cache");
                    assert_eq!(
                        fs::symlink_metadata(&fixture.worker)
                            .expect_err("cold target before work")
                            .kind(),
                        io::ErrorKind::NotFound
                    );
                    for artifact in &fixture.artifact_files {
                        let relative = &artifact.0;
                        let bytes = &artifact.1;

                        let path = fixture.worker.join(relative);
                        fs::create_dir_all(path.parent().expect("worker parent"))
                            .expect("owned work directories");
                        fs::write(path, bytes).expect("owned work bytes");
                    }
                    Ok::<_, (&str, FailureClass)>("completed work")
                },
            );

            assert_eq!(result, Ok("completed work"));
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
            }
            for worker_directory in &fixture.worker_directories {
                let relative = &worker_directory.0;
                let expected = &worker_directory.1;

                let path = fixture.worker.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("worker directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("worker directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("worker entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("worker entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.seed.snapshot.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("snapshot kind")
                        .is_file()
                );
                assert_eq!(&fs::read(path).expect("snapshot bytes"), bytes);
            }
            for snapshot_directory in &fixture.snapshot_directories {
                let relative = &snapshot_directory.0;
                let expected = &snapshot_directory.1;

                let path = fixture.seed.snapshot.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("snapshot directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("snapshot directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("snapshot entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("snapshot entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }
            let path = fixture.seed.snapshot.join("rti-seed-manifest.json");
            assert!(
                fs::symlink_metadata(&path)
                    .expect("manifest kind")
                    .is_file()
            );
            let mut rows: Vec<(PathBuf, u64)> =
                serde_json::from_slice(&fs::read(path).expect("manifest bytes"))
                    .expect("manifest rows");
            rows.sort_unstable();
            assert_eq!(rows, fixture.snapshot_rows);

            assert!(
                fs::symlink_metadata(fixture.cache.join("publication.lock"))
                    .expect("lock kind")
                    .is_file()
            );
            assert_eq!(
                fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"),
                b""
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one public policy Act has a complete independent filesystem frame"
        )]
        #[expect(
            clippy::cognitive_complexity,
            reason = "the linear public Act oracle checks each independent filesystem frame"
        )]
        fn retains_dependencies_after_successful_warm_work() {
            let fixture = snapshot_fixture(b"dependency");
            fs::write(fixture.cache.join("publication.lock"), b"").expect("arranged warm lock");
            let cancellation = Cancellation::new();
            let mut input_directories = fixture.input_directories.clone();
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .push((OsString::from("worker"), 0o040_000));
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .sort_unstable();
            let expected_cache_entries = vec![
                OsString::from("publication.lock"),
                fixture
                    .seed
                    .snapshot
                    .file_name()
                    .expect("snapshot name")
                    .to_os_string(),
            ];
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    prepared.expect("eligible preparation or disabled cache");
                    assert_eq!(
                        fs::read(
                            fixture
                                .worker
                                .join("debug/deps/libdependency-000000000000abcd.rlib")
                        )
                        .expect("prepared before work"),
                        b"dependency"
                    );
                    for artifact in &fixture.artifact_files {
                        let relative = &artifact.0;
                        let bytes = &artifact.1;

                        let path = fixture.worker.join(relative);
                        fs::create_dir_all(path.parent().expect("worker parent"))
                            .expect("owned work directories");
                        fs::write(path, bytes).expect("owned work bytes");
                    }
                    Ok::<_, (&str, FailureClass)>("completed work")
                },
            );

            assert_eq!(result, Ok("completed work"));
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
            }
            for worker_directory in &fixture.worker_directories {
                let relative = &worker_directory.0;
                let expected = &worker_directory.1;

                let path = fixture.worker.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("worker directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("worker directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("worker entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("worker entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.seed.snapshot.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("snapshot kind")
                        .is_file()
                );
                assert_eq!(&fs::read(path).expect("snapshot bytes"), bytes);
            }
            for snapshot_directory in &fixture.snapshot_directories {
                let relative = &snapshot_directory.0;
                let expected = &snapshot_directory.1;

                let path = fixture.seed.snapshot.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("snapshot directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("snapshot directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("snapshot entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("snapshot entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }
            let path = fixture.seed.snapshot.join("rti-seed-manifest.json");
            assert!(
                fs::symlink_metadata(&path)
                    .expect("manifest kind")
                    .is_file()
            );
            let mut rows: Vec<(PathBuf, u64)> =
                serde_json::from_slice(&fs::read(path).expect("manifest bytes"))
                    .expect("manifest rows");
            rows.sort_unstable();
            assert_eq!(rows, fixture.snapshot_rows);

            assert!(
                fs::symlink_metadata(fixture.cache.join("publication.lock"))
                    .expect("lock kind")
                    .is_file()
            );
            assert_eq!(
                fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"),
                b""
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one public policy Act has a complete independent filesystem frame"
        )]
        fn withholds_publication_after_work_refusal() {
            let fixture = persistent_fixture(b"dependency");
            let cancellation = Cancellation::new();
            let mut input_directories = fixture.input_directories.clone();
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .push((OsString::from("worker"), 0o040_000));
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .sort_unstable();
            let expected_cache_entries = vec![OsString::from("publication.lock")];
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    prepared.expect("eligible preparation or disabled cache");
                    assert_eq!(
                        fs::symlink_metadata(&fixture.worker)
                            .expect_err("cold target before work")
                            .kind(),
                        io::ErrorKind::NotFound
                    );
                    for artifact in &fixture.artifact_files {
                        let relative = &artifact.0;
                        let bytes = &artifact.1;

                        let path = fixture.worker.join(relative);
                        fs::create_dir_all(path.parent().expect("worker parent"))
                            .expect("owned work directories");
                        fs::write(path, bytes).expect("owned work bytes");
                    }
                    Err::<&str, _>(("selected source refused", FailureClass::Discovery))
                },
            );

            assert_eq!(
                result,
                Err(("selected source refused", FailureClass::Discovery))
            );
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
            }
            for worker_directory in &fixture.worker_directories {
                let relative = &worker_directory.0;
                let expected = &worker_directory.1;

                let path = fixture.worker.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("worker directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("worker directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("worker entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("worker entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            assert_eq!(
                fs::symlink_metadata(&fixture.seed.snapshot)
                    .expect_err("no publication")
                    .kind(),
                io::ErrorKind::NotFound
            );

            assert!(
                fs::symlink_metadata(fixture.cache.join("publication.lock"))
                    .expect("lock kind")
                    .is_file()
            );
            assert_eq!(
                fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"),
                b""
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one public policy Act has a complete independent filesystem frame"
        )]
        fn withholds_preparation_when_cancelled_before_work() {
            let fixture = snapshot_fixture(b"dependency");
            fs::write(fixture.cache.join("publication.lock"), b"").expect("arranged warm lock");
            let cancellation = Cancellation::new();
            cancellation.interrupt();
            let input_directories = fixture.input_directories.clone();
            let expected_cache_entries = vec![
                OsString::from("publication.lock"),
                fixture
                    .seed
                    .snapshot
                    .file_name()
                    .expect("snapshot name")
                    .to_os_string(),
            ];
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    prepared.expect("eligible preparation or disabled cache");
                    assert!(cancellation.requested());
                    Err::<&str, _>(("interrupted before work", FailureClass::Tooling))
                },
            );

            assert_eq!(
                result,
                Err(("interrupted before work", FailureClass::Tooling))
            );
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no work target")
                    .kind(),
                io::ErrorKind::NotFound
            );

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.seed.snapshot.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("snapshot kind")
                        .is_file()
                );
                assert_eq!(&fs::read(path).expect("snapshot bytes"), bytes);
            }
            for snapshot_directory in &fixture.snapshot_directories {
                let relative = &snapshot_directory.0;
                let expected = &snapshot_directory.1;

                let path = fixture.seed.snapshot.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("snapshot directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("snapshot directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("snapshot entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("snapshot entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }
            let path = fixture.seed.snapshot.join("rti-seed-manifest.json");
            assert!(
                fs::symlink_metadata(&path)
                    .expect("manifest kind")
                    .is_file()
            );
            let mut rows: Vec<(PathBuf, u64)> =
                serde_json::from_slice(&fs::read(path).expect("manifest bytes"))
                    .expect("manifest rows");
            rows.sort_unstable();
            assert_eq!(rows, fixture.snapshot_rows);

            assert!(
                fs::symlink_metadata(fixture.cache.join("publication.lock"))
                    .expect("lock kind")
                    .is_file()
            );
            assert_eq!(
                fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"),
                b""
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one public policy Act has a complete independent filesystem frame"
        )]
        fn withholds_publication_when_cancelled_after_cold_work() {
            let fixture = persistent_fixture(b"dependency");
            let cancellation = Cancellation::new();
            let mut input_directories = fixture.input_directories.clone();
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .push((OsString::from("worker"), 0o040_000));
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .sort_unstable();
            let expected_cache_entries = vec![OsString::from("publication.lock")];
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    prepared.expect("eligible preparation or disabled cache");
                    assert_eq!(
                        fs::symlink_metadata(&fixture.worker)
                            .expect_err("cold target before work")
                            .kind(),
                        io::ErrorKind::NotFound
                    );
                    for artifact in &fixture.artifact_files {
                        let relative = &artifact.0;
                        let bytes = &artifact.1;

                        let path = fixture.worker.join(relative);
                        fs::create_dir_all(path.parent().expect("worker parent"))
                            .expect("owned work directories");
                        fs::write(path, bytes).expect("owned work bytes");
                    }
                    cancellation.interrupt();
                    Ok::<_, (&str, FailureClass)>("completed work")
                },
            );

            assert_eq!(result, Ok("completed work"));
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
            }
            for worker_directory in &fixture.worker_directories {
                let relative = &worker_directory.0;
                let expected = &worker_directory.1;

                let path = fixture.worker.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("worker directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("worker directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("worker entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("worker entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            assert_eq!(
                fs::symlink_metadata(&fixture.seed.snapshot)
                    .expect_err("no publication")
                    .kind(),
                io::ErrorKind::NotFound
            );

            assert!(
                fs::symlink_metadata(fixture.cache.join("publication.lock"))
                    .expect("lock kind")
                    .is_file()
            );
            assert_eq!(
                fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"),
                b""
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one public policy Act has a complete independent filesystem frame"
        )]
        #[expect(
            clippy::cognitive_complexity,
            reason = "the linear public Act oracle checks each independent filesystem frame"
        )]
        fn publishes_after_successful_prepared_work() {
            let fixture = persistent_fixture(b"dependency");
            let cancellation = Cancellation::new();
            let mut input_directories = fixture.input_directories.clone();
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .push((OsString::from("worker"), 0o040_000));
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .sort_unstable();
            let expected_cache_entries = vec![
                OsString::from("publication.lock"),
                fixture
                    .seed
                    .snapshot
                    .file_name()
                    .expect("snapshot name")
                    .to_os_string(),
            ];
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    prepared.expect("eligible preparation or disabled cache");
                    assert_eq!(
                        fs::symlink_metadata(&fixture.worker)
                            .expect_err("cold target before work")
                            .kind(),
                        io::ErrorKind::NotFound
                    );
                    for artifact in &fixture.artifact_files {
                        let relative = &artifact.0;
                        let bytes = &artifact.1;

                        let path = fixture.worker.join(relative);
                        fs::create_dir_all(path.parent().expect("worker parent"))
                            .expect("owned work directories");
                        fs::write(path, bytes).expect("owned work bytes");
                    }
                    Ok::<_, (&str, FailureClass)>("completed work")
                },
            );

            assert_eq!(result, Ok("completed work"));
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
            }
            for worker_directory in &fixture.worker_directories {
                let relative = &worker_directory.0;
                let expected = &worker_directory.1;

                let path = fixture.worker.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("worker directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("worker directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("worker entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("worker entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.seed.snapshot.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("snapshot kind")
                        .is_file()
                );
                assert_eq!(&fs::read(path).expect("snapshot bytes"), bytes);
            }
            for snapshot_directory in &fixture.snapshot_directories {
                let relative = &snapshot_directory.0;
                let expected = &snapshot_directory.1;

                let path = fixture.seed.snapshot.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("snapshot directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("snapshot directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("snapshot entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("snapshot entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }
            let path = fixture.seed.snapshot.join("rti-seed-manifest.json");
            assert!(
                fs::symlink_metadata(&path)
                    .expect("manifest kind")
                    .is_file()
            );
            let mut rows: Vec<(PathBuf, u64)> =
                serde_json::from_slice(&fs::read(path).expect("manifest bytes"))
                    .expect("manifest rows");
            rows.sort_unstable();
            assert_eq!(rows, fixture.snapshot_rows);

            assert!(
                fs::symlink_metadata(fixture.cache.join("publication.lock"))
                    .expect("lock kind")
                    .is_file()
            );
            assert_eq!(
                fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"),
                b""
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one public policy Act has a complete independent filesystem frame"
        )]
        fn preserves_the_opaque_work_error_without_publication() {
            let fixture = persistent_fixture(b"dependency");
            let cancellation = Cancellation::new();
            let mut input_directories = fixture.input_directories.clone();
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .push((OsString::from("worker"), 0o040_000));
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .sort_unstable();
            let expected_cache_entries = vec![OsString::from("publication.lock")];
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    prepared.expect("eligible preparation or disabled cache");
                    assert_eq!(
                        fs::symlink_metadata(&fixture.worker)
                            .expect_err("cold target before work")
                            .kind(),
                        io::ErrorKind::NotFound
                    );
                    for artifact in &fixture.artifact_files {
                        let relative = &artifact.0;
                        let bytes = &artifact.1;

                        let path = fixture.worker.join(relative);
                        fs::create_dir_all(path.parent().expect("worker parent"))
                            .expect("owned work directories");
                        fs::write(path, bytes).expect("owned work bytes");
                    }
                    Err::<&str, _>(("malformed inventory", FailureClass::Tooling))
                },
            );

            assert_eq!(result, Err(("malformed inventory", FailureClass::Tooling)));
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
            }
            for worker_directory in &fixture.worker_directories {
                let relative = &worker_directory.0;
                let expected = &worker_directory.1;

                let path = fixture.worker.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("worker directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("worker directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("worker entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("worker entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            assert_eq!(
                fs::symlink_metadata(&fixture.seed.snapshot)
                    .expect_err("no publication")
                    .kind(),
                io::ErrorKind::NotFound
            );

            assert!(
                fs::symlink_metadata(fixture.cache.join("publication.lock"))
                    .expect("lock kind")
                    .is_file()
            );
            assert_eq!(
                fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"),
                b""
            );
        }

        #[test]
        fn withholds_target_and_publication_when_cancelled_before_work() {
            let fixture = persistent_fixture(b"dependency");
            let cancellation = Cancellation::new();
            cancellation.interrupt();
            let input_directories = fixture.input_directories.clone();
            let expected_cache_entries: Vec<OsString> = Vec::new();
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    prepared.expect("eligible preparation or disabled cache");
                    assert!(cancellation.requested());
                    Err::<&str, _>(("interrupted before work", FailureClass::Tooling))
                },
            );

            assert_eq!(
                result,
                Err(("interrupted before work", FailureClass::Tooling))
            );
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            assert_eq!(
                fs::symlink_metadata(&fixture.worker)
                    .expect_err("no work target")
                    .kind(),
                io::ErrorKind::NotFound
            );

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            assert_eq!(
                fs::symlink_metadata(&fixture.seed.snapshot)
                    .expect_err("no publication")
                    .kind(),
                io::ErrorKind::NotFound
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one public policy Act has a complete independent filesystem frame"
        )]
        fn withholds_publication_when_cancelled_after_prepared_work() {
            let fixture = persistent_fixture(b"dependency");
            let cancellation = Cancellation::new();
            let mut input_directories = fixture.input_directories.clone();
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .push((OsString::from("worker"), 0o040_000));
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .sort_unstable();
            let expected_cache_entries = vec![OsString::from("publication.lock")];
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    prepared.expect("eligible preparation or disabled cache");
                    assert_eq!(
                        fs::symlink_metadata(&fixture.worker)
                            .expect_err("cold target before work")
                            .kind(),
                        io::ErrorKind::NotFound
                    );
                    for artifact in &fixture.artifact_files {
                        let relative = &artifact.0;
                        let bytes = &artifact.1;

                        let path = fixture.worker.join(relative);
                        fs::create_dir_all(path.parent().expect("worker parent"))
                            .expect("owned work directories");
                        fs::write(path, bytes).expect("owned work bytes");
                    }
                    cancellation.interrupt();
                    Ok::<_, (&str, FailureClass)>("completed work")
                },
            );

            assert_eq!(result, Ok("completed work"));
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
            }
            for worker_directory in &fixture.worker_directories {
                let relative = &worker_directory.0;
                let expected = &worker_directory.1;

                let path = fixture.worker.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("worker directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("worker directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("worker entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("worker entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            assert_eq!(
                fs::symlink_metadata(&fixture.seed.snapshot)
                    .expect_err("no publication")
                    .kind(),
                io::ErrorKind::NotFound
            );

            assert!(
                fs::symlink_metadata(fixture.cache.join("publication.lock"))
                    .expect("lock kind")
                    .is_file()
            );
            assert_eq!(
                fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"),
                b""
            );
        }

        #[test]
        fn forwards_preparation_refusal_without_replacing_the_work_error() {
            let fixture = persistent_fixture(b"dependency");
            fs::create_dir_all(&fixture.worker).expect("occupied target");
            let cancellation = Cancellation::new();
            let mut input_directories = fixture.input_directories.clone();
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .push((OsString::from("worker"), 0o040_000));
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .sort_unstable();
            let expected_cache_entries: Vec<OsString> = Vec::new();
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    let source = prepared.expect_err("occupied preparation");
                    assert_eq!(source.kind(), io::ErrorKind::AlreadyExists);
                    assert_eq!(source.to_string(), "cache target must be fresh");

                    Err::<&str, _>(("refused occupied target", FailureClass::Tooling))
                },
            );

            assert_eq!(
                result,
                Err(("refused occupied target", FailureClass::Tooling))
            );
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            assert!(
                fs::symlink_metadata(&fixture.worker)
                    .expect("occupied target kind")
                    .is_dir()
            );
            assert_eq!(
                fs::read_dir(&fixture.worker)
                    .expect("occupied entries")
                    .count(),
                0
            );

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            assert_eq!(
                fs::symlink_metadata(&fixture.seed.snapshot)
                    .expect_err("no publication")
                    .kind(),
                io::ErrorKind::NotFound
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one public policy Act has a complete independent filesystem frame"
        )]
        #[expect(
            clippy::cognitive_complexity,
            reason = "the linear public Act oracle checks each independent filesystem frame"
        )]
        fn permits_the_caller_to_ignore_preparation_refusal() {
            let fixture = persistent_fixture(b"dependency");
            fs::create_dir_all(&fixture.worker).expect("occupied target");
            let cancellation = Cancellation::new();
            let mut input_directories = fixture.input_directories.clone();
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .push((OsString::from("worker"), 0o040_000));
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .sort_unstable();
            let expected_cache_entries = vec![
                OsString::from("publication.lock"),
                fixture
                    .seed
                    .snapshot
                    .file_name()
                    .expect("snapshot name")
                    .to_os_string(),
            ];
            let work_called = Cell::new(false);

            let result = reuse_dependencies(
                Some(&fixture.seed),
                &fixture.worker,
                &cancellation,
                |prepared| {
                    work_called.set(true);
                    let source = prepared.expect_err("occupied preparation");
                    assert_eq!(source.kind(), io::ErrorKind::AlreadyExists);
                    assert_eq!(source.to_string(), "cache target must be fresh");
                    for artifact in &fixture.artifact_files {
                        let relative = &artifact.0;
                        let bytes = &artifact.1;

                        let path = fixture.worker.join(relative);
                        fs::create_dir_all(path.parent().expect("worker parent"))
                            .expect("owned work directories");
                        fs::write(path, bytes).expect("owned work bytes");
                    }
                    Ok::<_, (&str, FailureClass)>("completed work")
                },
            );

            assert_eq!(result, Ok("completed work"));
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
            }
            for worker_directory in &fixture.worker_directories {
                let relative = &worker_directory.0;
                let expected = &worker_directory.1;

                let path = fixture.worker.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("worker directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("worker directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("worker entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("worker entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.seed.snapshot.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("snapshot kind")
                        .is_file()
                );
                assert_eq!(&fs::read(path).expect("snapshot bytes"), bytes);
            }
            for snapshot_directory in &fixture.snapshot_directories {
                let relative = &snapshot_directory.0;
                let expected = &snapshot_directory.1;

                let path = fixture.seed.snapshot.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("snapshot directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("snapshot directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("snapshot entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("snapshot entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }
            let path = fixture.seed.snapshot.join("rti-seed-manifest.json");
            assert!(
                fs::symlink_metadata(&path)
                    .expect("manifest kind")
                    .is_file()
            );
            let mut rows: Vec<(PathBuf, u64)> =
                serde_json::from_slice(&fs::read(path).expect("manifest bytes"))
                    .expect("manifest rows");
            rows.sort_unstable();
            assert_eq!(rows, fixture.snapshot_rows);

            assert!(
                fs::symlink_metadata(fixture.cache.join("publication.lock"))
                    .expect("lock kind")
                    .is_file()
            );
            assert_eq!(
                fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"),
                b""
            );
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "one public policy Act has a complete independent filesystem frame"
        )]
        fn executes_without_a_seed_without_publishing_dependencies() {
            let fixture = persistent_fixture(b"dependency");
            let cancellation = Cancellation::new();
            let mut input_directories = fixture.input_directories.clone();
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .push((OsString::from("worker"), 0o040_000));
            input_directories
                .first_mut()
                .expect("invocation parent")
                .1
                .sort_unstable();
            let expected_cache_entries: Vec<OsString> = Vec::new();
            let work_called = Cell::new(false);

            let result = reuse_dependencies(None, &fixture.worker, &cancellation, |prepared| {
                work_called.set(true);
                prepared.expect("eligible preparation or disabled cache");
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("cold target before work")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                for artifact in &fixture.artifact_files {
                    let relative = &artifact.0;
                    let bytes = &artifact.1;

                    let path = fixture.worker.join(relative);
                    fs::create_dir_all(path.parent().expect("worker parent"))
                        .expect("owned work directories");
                    fs::write(path, bytes).expect("owned work bytes");
                }
                Ok::<_, (&str, FailureClass)>("completed work")
            });

            assert_eq!(result, Ok("completed work"));
            assert!(work_called.get());

            for input in &fixture.input_files {
                let path = &input.0;
                let bytes = &input.1;
                let identity = &input.2;

                let metadata = fs::symlink_metadata(path).expect("input metadata");
                assert!(metadata.is_file());
                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                assert_eq!(
                    &[
                        i128::from(metadata.dev()),
                        i128::from(metadata.ino()),
                        i128::from(metadata.mode()),
                        i128::from(metadata.len()),
                        i128::from(metadata.mtime()),
                        i128::from(metadata.mtime_nsec())
                    ],
                    identity
                );
            }
            for directory in &input_directories {
                let path = &directory.0;
                let expected = &directory.1;

                let mut entries = fs::read_dir(path)
                    .expect("input directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("input entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("input entry metadata")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            for artifact in &fixture.artifact_files {
                let relative = &artifact.0;
                let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
            }
            for worker_directory in &fixture.worker_directories {
                let relative = &worker_directory.0;
                let expected = &worker_directory.1;

                let path = fixture.worker.join(relative);
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("worker directory kind")
                        .is_dir()
                );
                let mut entries = fs::read_dir(path)
                    .expect("worker directory")
                    .map(|entry_result| {
                        let entry = entry_result.expect("worker entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("worker entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                assert_eq!(&entries, expected);
            }

            let mut cache_entries = fs::read_dir(&fixture.cache)
                .expect("cache directory")
                .map(|entry_result| entry_result.expect("cache entry").file_name())
                .collect::<Vec<_>>();
            cache_entries.sort_unstable();
            let mut expected_sorted = expected_cache_entries;
            expected_sorted.sort_unstable();
            assert_eq!(cache_entries, expected_sorted);

            assert_eq!(
                fs::symlink_metadata(&fixture.seed.snapshot)
                    .expect_err("no publication")
                    .kind(),
                io::ErrorKind::NotFound
            );
        }
    }
    mod seed {

        mod for_coverage {
            use super::super::coverage_fixture;
            use crate::model::repository::ToolName;
            #[test]
            fn separates_instrumentation_and_exact_nightly_builds() {
                let fixture = coverage_fixture("first", None, "nightly-pinned", false);

                let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                assert_eq!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.root, fixture.seed.root);
                assert_eq!(actual.workspace, fixture.seed.workspace);
                assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
            }
            #[test]
            fn separates_another_toolchain() {
                let fixture = coverage_fixture("first", None, "other-nightly", false);

                let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                assert_eq!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.root, fixture.seed.root);
                assert_eq!(actual.workspace, fixture.seed.workspace);
                assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
            }
            #[test]
            fn retains_the_same_instrumentation_key() {
                let fixture = coverage_fixture("first", None, "nightly-pinned", false);

                let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                assert_eq!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.root, fixture.seed.root);
                assert_eq!(actual.workspace, fixture.seed.workspace);
                assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
            }
            #[test]
            fn separates_exact_nightly_rustc() {
                let fixture = coverage_fixture(
                    "first",
                    Some(ToolName::RustcBranchCoverage),
                    "nightly-pinned",
                    false,
                );

                let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                assert_eq!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.root, fixture.seed.root);
                assert_eq!(actual.workspace, fixture.seed.workspace);
                assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
            }
            #[test]
            fn separates_exact_nightly_cargo() {
                let fixture = coverage_fixture(
                    "first",
                    Some(ToolName::CargoBranchCoverage),
                    "nightly-pinned",
                    false,
                );

                let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                assert_eq!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.root, fixture.seed.root);
                assert_eq!(actual.workspace, fixture.seed.workspace);
                assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
            }
            #[test]
            fn separates_exact_coverage_driver() {
                let fixture = coverage_fixture(
                    "first",
                    Some(ToolName::CargoLlvmCov),
                    "nightly-pinned",
                    false,
                );

                let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                assert_eq!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.root, fixture.seed.root);
                assert_eq!(actual.workspace, fixture.seed.workspace);
                assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
            }
            #[test]
            fn separates_declared_driver_authority() {
                let fixture = coverage_fixture("first", None, "nightly-pinned", true);

                let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                assert_eq!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.root, fixture.seed.root);
                assert_eq!(actual.workspace, fixture.seed.workspace);
                assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
            }
        }

        mod try_new {
            #[cfg(unix)]
            use super::super::{PERSISTENT_ARTIFACT, epoch_fixture};
            use super::super::{
                Seed, compatibility_fixture, configuration_fixture, environment_fixture,
                lockfile_fixture, rustc_fixture, target_fixture, workspace_fixture,
            };
            use crate::model::repository::{ToolName, ToolProbe, ToolVersions};
            use std::{fs, io};
            #[test]
            fn preserves_a_missing_workspace_error_without_creating_a_snapshot() {
                let fixture = compatibility_fixture();
                let workspace = fixture.root.join("missing-workspace");

                let result = Seed::try_new(
                    &fixture.root,
                    &workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[],
                );

                assert_eq!(
                    result.expect_err("missing workspace").kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(&fixture.lock).expect("retained lockfile"),
                    b"resolution one"
                );
                assert_eq!(
                    fs::read(fixture.root.join("source.rs")).expect("retained source"),
                    b"changed application source"
                );
                assert!(!workspace.exists());
                assert!(!fixture.expected_snapshot.exists());
                assert!(fixture.owned.path().is_dir());
            }
            #[test]
            fn refuses_a_directory_lockfile_without_creating_a_snapshot() {
                let fixture = compatibility_fixture();
                fs::remove_file(&fixture.lock).expect("replace fixture lockfile");
                fs::create_dir_all(&fixture.lock).expect("directory lockfile");

                let result = Seed::try_new(
                    &fixture.root,
                    &fixture.workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[],
                );

                let refusal = result.expect_err("regular lockfile required");
                assert_eq!(refusal.kind(), io::ErrorKind::InvalidData);
                assert_eq!(refusal.to_string(), "control must be a regular file");
                assert!(
                    fs::symlink_metadata(&fixture.lock)
                        .expect("retained lockfile kind")
                        .is_dir()
                );
                assert_eq!(
                    fs::read_dir(&fixture.lock)
                        .expect("retained empty lockfile")
                        .count(),
                    0
                );
                assert_eq!(
                    fs::read(fixture.root.join("source.rs")).expect("retained source"),
                    b"changed application source"
                );
                assert!(!fixture.expected_snapshot.exists());
                assert!(fixture.owned.path().is_dir());
            }
            #[test]
            fn separates_a_changed_workspace() {
                let fixture = workspace_fixture();

                let actual = Seed::try_new(
                    &fixture.root,
                    &fixture.workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[],
                )
                .expect("admission");

                assert_ne!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.workspace, fixture.workspace);
                assert_eq!(actual.root, fixture.root);
                assert!(fixture.owned.path().is_dir());
                assert!(actual.immutable_roots.is_empty());
            }
            #[test]
            fn separates_a_changed_configuration_graph() {
                let fixture = configuration_fixture();

                let actual = Seed::try_new(
                    &fixture.root,
                    &fixture.workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[],
                )
                .expect("admission");

                assert_ne!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.workspace, fixture.workspace);
                assert_eq!(actual.root, fixture.root);
                assert!(fixture.owned.path().is_dir());
                assert!(actual.immutable_roots.is_empty());
            }
            #[test]
            fn separates_a_changed_inherited_environment() {
                let fixture = environment_fixture();

                let actual = Seed::try_new(
                    &fixture.root,
                    &fixture.workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[],
                )
                .expect("admission");

                assert_ne!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.workspace, fixture.workspace);
                assert_eq!(actual.root, fixture.root);
                assert!(fixture.owned.path().is_dir());
                assert!(actual.immutable_roots.is_empty());
            }
            #[test]
            fn separates_a_changed_rustc_build() {
                let fixture = rustc_fixture();

                let actual = Seed::try_new(
                    &fixture.root,
                    &fixture.workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[],
                )
                .expect("admission");

                assert_ne!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.workspace, fixture.workspace);
                assert_eq!(actual.root, fixture.root);
                assert!(fixture.owned.path().is_dir());
                assert!(actual.immutable_roots.is_empty());
            }
            #[test]
            fn separates_a_changed_target() {
                let fixture = target_fixture();

                let actual = Seed::try_new(
                    &fixture.root,
                    &fixture.workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[],
                )
                .expect("admission");

                assert_ne!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.workspace, fixture.workspace);
                assert_eq!(actual.root, fixture.root);
                assert!(fixture.owned.path().is_dir());
                assert!(actual.immutable_roots.is_empty());
            }
            #[test]
            fn separates_a_changed_lockfile() {
                let fixture = lockfile_fixture();

                let actual = Seed::try_new(
                    &fixture.root,
                    &fixture.workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[],
                )
                .expect("admission");

                assert_ne!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.workspace, fixture.workspace);
                assert_eq!(actual.root, fixture.root);
                assert!(fixture.owned.path().is_dir());
                assert!(actual.immutable_roots.is_empty());
            }
            #[test]
            fn separates_every_compatible_input_without_keying_application_revisions() {
                let fixture = compatibility_fixture();

                let actual = Seed::try_new(
                    &fixture.root,
                    &fixture.workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[],
                )
                .expect("admission");

                assert_eq!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.workspace, fixture.workspace);
                assert_eq!(actual.root, fixture.root);
                assert!(fixture.owned.path().is_dir());
                assert!(actual.immutable_roots.is_empty());
            }
            #[test]
            fn separates_a_changed_cargo_build() {
                let mut fixture = compatibility_fixture();
                fixture.tools = ToolVersions::from_probes(vec![
                    ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (second)")
                        .expect("changed Cargo"),
                    ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (first)").expect("Rustc"),
                ])
                .expect("changed Cargo");

                let actual = Seed::try_new(
                    &fixture.root,
                    &fixture.workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[],
                )
                .expect("admission");

                assert_ne!(actual.snapshot, fixture.expected_snapshot);
                assert_eq!(actual.workspace, fixture.workspace);
                assert_eq!(actual.root, fixture.root);
                assert!(fixture.owned.path().is_dir());
                assert!(actual.immutable_roots.is_empty());
            }
            #[cfg(unix)]
            #[test]
            fn refuses_a_valid_snapshot_from_the_rejected_admission_epoch() {
                let bytes = b"legacy dependency";
                let fixture = epoch_fixture(bytes);

                let actual = Seed::try_new(
                    &fixture.root,
                    &fixture.workspace,
                    &fixture.lock,
                    &fixture.build,
                    &fixture.tools,
                    fixture.inputs,
                    &[fixture.source.path().to_path_buf()],
                )
                .expect("current admission");

                assert_ne!(actual.snapshot, fixture.legacy.snapshot);
                assert_eq!(actual.snapshot, fixture.current.snapshot);
                assert_eq!(
                    fs::symlink_metadata(&actual.snapshot)
                        .expect_err("current snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(fixture.legacy.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("legacy retained"),
                    bytes
                );
                assert!(fixture.owned.path().is_dir());
            }
        }
        #[cfg(unix)]
        mod publish {
            use super::super::{
                PERSISTENT_ARTIFACT, candidate_retention, locked_fixture, manifest_fixture,
                persistent_fixture, prior_snapshots, reaped_fixture, snapshot_fixture,
            };
            use std::ffi::OsString;
            use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, symlink};
            use std::os::unix::net::UnixListener;
            use std::path::PathBuf;
            use std::{fs, io};

            #[test]
            fn refuses_a_retained_snapshot_link_without_removing_evidence() {
                let control = b"[]";
                let (owned, seed) = manifest_fixture(control);
                let retained = seed.root.join("retained");
                fs::create_dir_all(&retained).expect("retained snapshot");
                let outside = owned.path().join("outside");
                fs::write(&outside, b"retained bytes").expect("outer artifact");
                let link = retained.join("artifact");
                symlink(&outside, &link).expect("retained alias");
                let target = seed.workspace.join("target");
                fs::create_dir_all(&target).expect("pristine target");

                let result = seed.publish(&target);

                let refusal = result.expect_err("links cannot be retained");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert_eq!(
                    refusal.to_string(),
                    "seed manifest cannot admit links or special files"
                );
                assert_eq!(
                    fs::read_link(&link).expect("retained alias target"),
                    outside
                );
                assert!(
                    fs::symlink_metadata(link)
                        .expect("retained alias kind")
                        .file_type()
                        .is_symlink()
                );
                assert_eq!(
                    fs::read(outside).expect("outer artifact retained"),
                    b"retained bytes"
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("retained control"),
                    control
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("artifact")).expect("retained artifact"),
                    b"payload"
                );
                assert_eq!(fs::read_dir(target).expect("empty target").count(), 0);
                assert_eq!(
                    fs::read_dir(retained)
                        .expect("retained snapshot entries")
                        .count(),
                    1
                );
                assert_eq!(
                    fs::read(seed.root.join("publication.lock")).expect("publication lock"),
                    b""
                );
                assert_eq!(
                    fs::read_dir(&seed.root)
                        .expect("cache with no staging residue")
                        .count(),
                    3
                );
                assert!(owned.path().is_dir());
            }

            #[test]
            fn refuses_a_retained_snapshot_socket_without_removing_evidence() {
                let control = b"[]";
                let (owned, seed) = manifest_fixture(control);
                let retained = seed.root.join("retained");
                fs::create_dir_all(&retained).expect("retained snapshot");
                let socket = retained.join("socket");
                let listener = UnixListener::bind(&socket).expect("retained socket");
                let inode = fs::symlink_metadata(&socket)
                    .expect("socket metadata")
                    .ino();
                let target = seed.workspace.join("target");
                fs::create_dir_all(&target).expect("pristine target");

                let result = seed.publish(&target);

                let refusal = result.expect_err("special files cannot be retained");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert_eq!(
                    refusal.to_string(),
                    "seed manifest cannot admit links or special files"
                );
                let metadata = fs::symlink_metadata(&socket).expect("retained socket metadata");
                assert!(metadata.file_type().is_socket());
                assert_eq!(metadata.ino(), inode);
                assert_eq!(
                    listener
                        .local_addr()
                        .expect("retained socket address")
                        .as_pathname(),
                    Some(socket.as_path())
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("retained control"),
                    control
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("artifact")).expect("retained artifact"),
                    b"payload"
                );
                assert_eq!(fs::read_dir(target).expect("empty target").count(), 0);
                assert_eq!(
                    fs::read_dir(retained)
                        .expect("retained snapshot entries")
                        .count(),
                    1
                );
                assert_eq!(
                    fs::read(seed.root.join("publication.lock")).expect("publication lock"),
                    b""
                );
                assert_eq!(
                    fs::read_dir(&seed.root)
                        .expect("cache with no staging residue")
                        .count(),
                    3
                );
                assert!(owned.path().is_dir());
            }

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn publishes_independent_bytes_without_replacing_complete_snapshots() {
                let bytes = b"payload".as_slice();
                let fixture = persistent_fixture(bytes);
                let source = fixture.source.path().join("lib.rs");
                let owned = fixture.owned.path().to_path_buf();

                let result = fixture.seed.publish(&fixture.donor);

                result.expect("publication");
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("published payload"),
                    bytes
                );
                assert!(
                    fixture
                        .seed
                        .snapshot
                        .join("rti-seed-manifest.json")
                        .is_file()
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(source).expect("immutable source retained"),
                    b"pub fn value() -> u8 { 7 }"
                );
                assert!(owned.is_dir());
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn preserves_a_complete_snapshot_when_the_worker_was_modified() {
                let bytes = b"payload".as_slice();
                let mut fixture = snapshot_fixture(bytes);
                let source = fixture.source.path().join("lib.rs");
                let owned = fixture.owned.path().to_path_buf();
                fs::create_dir_all(fixture.worker.join("debug/deps")).expect("worker directory");
                fs::write(fixture.worker.join(PERSISTENT_ARTIFACT), b"private write")
                    .expect("modified worker");

                let parent_frame = fixture
                    .input_directories
                    .iter_mut()
                    .find(|entry| entry.0 == fixture.seed.workspace)
                    .expect("worker parent frame");
                parent_frame.1.push((OsString::from("worker"), 0o040_000));
                parent_frame.1.sort_unstable();

                let result = fixture.seed.publish(&fixture.worker);

                result.expect("complete snapshot retained");
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("pristine snapshot"),
                    bytes
                );
                assert_eq!(
                    fs::read(fixture.worker.join(PERSISTENT_ARTIFACT)).expect("worker unchanged"),
                    b"private write"
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(source).expect("immutable source retained"),
                    b"pub fn value() -> u8 { 7 }"
                );
                assert!(owned.is_dir());
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }
            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn refuses_publication_while_the_exclusive_lock_is_held() {
                let bytes = b"payload".as_slice();
                let (fixture, _held) = locked_fixture(bytes);
                let source = fixture.source.path().join("lib.rs");
                let owned = fixture.owned.path().to_path_buf();

                let result = fixture.seed.publish(&fixture.donor);

                let refusal = result.expect_err("exclusive publication lock");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert!(matches!(
                    refusal
                        .get_ref()
                        .expect("lock contention cause")
                        .downcast_ref::<fs::TryLockError>(),
                    Some(fs::TryLockError::WouldBlock)
                ));
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("snapshot unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(source).expect("immutable source retained"),
                    b"pub fn value() -> u8 { 7 }"
                );
                assert!(owned.is_dir());
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"held publication".as_slice()
                );
            }

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn admits_the_eighth_snapshot_beside_seven_retained_snapshots() {
                let bytes = b"dependency".as_slice();
                let fixture = persistent_fixture(bytes);
                let size = 1;
                let prior = prior_snapshots(&fixture, 7, size);

                let prior_identity = prior
                    .iter()
                    .map(|path| {
                        let metadata = fs::symlink_metadata(path).expect("prior metadata");
                        let mut sentinel = [0; 1];
                        io::Read::read_exact(
                            &mut fs::File::open(path).expect("prior open"),
                            &mut sentinel,
                        )
                        .expect("prior sentinel");
                        (
                            path.clone(),
                            [
                                i128::from(metadata.dev()),
                                i128::from(metadata.ino()),
                                i128::from(metadata.mode()),
                                i128::from(metadata.len()),
                                i128::from(metadata.mtime()),
                                i128::from(metadata.mtime_nsec()),
                            ],
                            sentinel,
                        )
                    })
                    .collect::<Vec<_>>();

                let result = fixture.seed.publish(&fixture.donor);

                result.expect("supported retention");
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("published dependency"),
                    bytes
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| fs::metadata(path).expect("prior retained").len())
                        .collect::<Vec<_>>(),
                    vec![size; prior.len()]
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| {
                            let metadata = fs::symlink_metadata(path).expect("prior metadata");
                            let mut sentinel = [0; 1];
                            io::Read::read_exact(
                                &mut fs::File::open(path).expect("prior open"),
                                &mut sentinel,
                            )
                            .expect("prior sentinel");
                            (
                                path.clone(),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                                sentinel,
                            )
                        })
                        .collect::<Vec<_>>(),
                    prior_identity
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ]
                .into_iter()
                .chain(prior.iter().map(|path| {
                    (
                        path.parent()
                            .expect("prior parent")
                            .file_name()
                            .expect("prior name")
                            .to_os_string(),
                        0o040_000,
                    )
                }))
                .collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn refuses_a_ninth_snapshot_without_removing_eight_retained_snapshots() {
                let bytes = b"dependency".as_slice();
                let fixture = persistent_fixture(bytes);
                let size = 1;
                let prior = prior_snapshots(&fixture, 8, size);

                let prior_identity = prior
                    .iter()
                    .map(|path| {
                        let metadata = fs::symlink_metadata(path).expect("prior metadata");
                        let mut sentinel = [0; 1];
                        io::Read::read_exact(
                            &mut fs::File::open(path).expect("prior open"),
                            &mut sentinel,
                        )
                        .expect("prior sentinel");
                        (
                            path.clone(),
                            [
                                i128::from(metadata.dev()),
                                i128::from(metadata.ino()),
                                i128::from(metadata.mode()),
                                i128::from(metadata.len()),
                                i128::from(metadata.mtime()),
                                i128::from(metadata.mtime_nsec()),
                            ],
                            sentinel,
                        )
                    })
                    .collect::<Vec<_>>();

                let result = fixture.seed.publish(&fixture.donor);

                assert_eq!(
                    result.expect_err("bounded retention").to_string(),
                    "dependency cache publication budget exhausted"
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect_err("snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| fs::metadata(path).expect("prior retained").len())
                        .collect::<Vec<_>>(),
                    vec![size; prior.len()]
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect_err("snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| {
                            let metadata = fs::symlink_metadata(path).expect("prior metadata");
                            let mut sentinel = [0; 1];
                            io::Read::read_exact(
                                &mut fs::File::open(path).expect("prior open"),
                                &mut sentinel,
                            )
                            .expect("prior sentinel");
                            (
                                path.clone(),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                                sentinel,
                            )
                        })
                        .collect::<Vec<_>>(),
                    prior_identity
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries =
                    vec![(OsString::from("publication.lock"), 0o100_000)]
                        .into_iter()
                        .chain(prior.iter().map(|path| {
                            (
                                path.parent()
                                    .expect("prior parent")
                                    .file_name()
                                    .expect("prior name")
                                    .to_os_string(),
                                0o040_000,
                            )
                        }))
                        .collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn retains_multiple_snapshots_and_larger_payloads_with_finite_limits() {
                let bytes = b"dependency".as_slice();
                let fixture = persistent_fixture(bytes);
                let size = 16 * 1024 * 1024;
                let prior = prior_snapshots(&fixture, 1, size);

                let prior_identity = prior
                    .iter()
                    .map(|path| {
                        let metadata = fs::symlink_metadata(path).expect("prior metadata");
                        let mut sentinel = [0; 1];
                        io::Read::read_exact(
                            &mut fs::File::open(path).expect("prior open"),
                            &mut sentinel,
                        )
                        .expect("prior sentinel");
                        (
                            path.clone(),
                            [
                                i128::from(metadata.dev()),
                                i128::from(metadata.ino()),
                                i128::from(metadata.mode()),
                                i128::from(metadata.len()),
                                i128::from(metadata.mtime()),
                                i128::from(metadata.mtime_nsec()),
                            ],
                            sentinel,
                        )
                    })
                    .collect::<Vec<_>>();

                let result = fixture.seed.publish(&fixture.donor);

                result.expect("supported retention");
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("published dependency"),
                    bytes
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| fs::metadata(path).expect("prior retained").len())
                        .collect::<Vec<_>>(),
                    vec![size; prior.len()]
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| {
                            let metadata = fs::symlink_metadata(path).expect("prior metadata");
                            let mut sentinel = [0; 1];
                            io::Read::read_exact(
                                &mut fs::File::open(path).expect("prior open"),
                                &mut sentinel,
                            )
                            .expect("prior sentinel");
                            (
                                path.clone(),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                                sentinel,
                            )
                        })
                        .collect::<Vec<_>>(),
                    prior_identity
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ]
                .into_iter()
                .chain(prior.iter().map(|path| {
                    (
                        path.parent()
                            .expect("prior parent")
                            .file_name()
                            .expect("prior name")
                            .to_os_string(),
                        0o040_000,
                    )
                }))
                .collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }
            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn repairs_a_reaped_snapshot_from_the_pristine_donor() {
                let bytes = b"payload".as_slice();
                let fixture = reaped_fixture(bytes);
                let source = fixture.source.path().join("lib.rs");
                let owned = fixture.owned.path().to_path_buf();

                let result = fixture.seed.publish(&fixture.donor);

                result.expect("replacement publication");
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("repaired payload"),
                    bytes
                );
                assert!(
                    fixture
                        .seed
                        .snapshot
                        .join("rti-seed-manifest.json")
                        .is_file()
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(source).expect("immutable source retained"),
                    b"pub fn value() -> u8 { 7 }"
                );
                assert!(owned.is_dir());
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }
            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn admits_exactly_two_gibibytes_of_prior_and_staged_artifacts() {
                let bytes = b"dependency".as_slice();
                let fixture = persistent_fixture(bytes);
                let limit: u64 = 2 * 1024 * 1024 * 1024;
                let size = limit
                    .checked_sub(candidate_retention(&fixture))
                    .expect("small candidate");
                let prior = prior_snapshots(&fixture, 1, size);
                assert_eq!(
                    size.checked_add(candidate_retention(&fixture))
                        .expect("finite retention"),
                    2 * 1024 * 1024 * 1024
                );

                let prior_identity = prior
                    .iter()
                    .map(|path| {
                        let metadata = fs::symlink_metadata(path).expect("prior metadata");
                        let mut sentinel = [0; 1];
                        io::Read::read_exact(
                            &mut fs::File::open(path).expect("prior open"),
                            &mut sentinel,
                        )
                        .expect("prior sentinel");
                        (
                            path.clone(),
                            [
                                i128::from(metadata.dev()),
                                i128::from(metadata.ino()),
                                i128::from(metadata.mode()),
                                i128::from(metadata.len()),
                                i128::from(metadata.mtime()),
                                i128::from(metadata.mtime_nsec()),
                            ],
                            sentinel,
                        )
                    })
                    .collect::<Vec<_>>();

                let result = fixture.seed.publish(&fixture.donor);

                result.expect("supported retention");
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("published dependency"),
                    bytes
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| fs::metadata(path).expect("prior retained").len())
                        .collect::<Vec<_>>(),
                    vec![size; prior.len()]
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| {
                            let metadata = fs::symlink_metadata(path).expect("prior metadata");
                            let mut sentinel = [0; 1];
                            io::Read::read_exact(
                                &mut fs::File::open(path).expect("prior open"),
                                &mut sentinel,
                            )
                            .expect("prior sentinel");
                            (
                                path.clone(),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                                sentinel,
                            )
                        })
                        .collect::<Vec<_>>(),
                    prior_identity
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ]
                .into_iter()
                .chain(prior.iter().map(|path| {
                    (
                        path.parent()
                            .expect("prior parent")
                            .file_name()
                            .expect("prior name")
                            .to_os_string(),
                        0o040_000,
                    )
                }))
                .collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn refuses_the_byte_after_two_gibibytes_without_removing_retained_artifacts() {
                let bytes = b"dependency".as_slice();
                let fixture = persistent_fixture(bytes);
                let limit: u64 = 2 * 1024 * 1024 * 1024;
                let size = limit
                    .checked_sub(candidate_retention(&fixture))
                    .expect("small candidate")
                    .checked_add(1)
                    .expect("next byte");
                let prior = prior_snapshots(&fixture, 1, size);

                let prior_identity = prior
                    .iter()
                    .map(|path| {
                        let metadata = fs::symlink_metadata(path).expect("prior metadata");
                        let mut sentinel = [0; 1];
                        io::Read::read_exact(
                            &mut fs::File::open(path).expect("prior open"),
                            &mut sentinel,
                        )
                        .expect("prior sentinel");
                        (
                            path.clone(),
                            [
                                i128::from(metadata.dev()),
                                i128::from(metadata.ino()),
                                i128::from(metadata.mode()),
                                i128::from(metadata.len()),
                                i128::from(metadata.mtime()),
                                i128::from(metadata.mtime_nsec()),
                            ],
                            sentinel,
                        )
                    })
                    .collect::<Vec<_>>();

                let result = fixture.seed.publish(&fixture.donor);

                assert_eq!(
                    result.expect_err("bounded retention").to_string(),
                    "dependency traversal payload bytes exhausted"
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect_err("snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| fs::metadata(path).expect("prior retained").len())
                        .collect::<Vec<_>>(),
                    vec![size; prior.len()]
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect_err("snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| {
                            let metadata = fs::symlink_metadata(path).expect("prior metadata");
                            let mut sentinel = [0; 1];
                            io::Read::read_exact(
                                &mut fs::File::open(path).expect("prior open"),
                                &mut sentinel,
                            )
                            .expect("prior sentinel");
                            (
                                path.clone(),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                                sentinel,
                            )
                        })
                        .collect::<Vec<_>>(),
                    prior_identity
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries =
                    vec![(OsString::from("publication.lock"), 0o100_000)]
                        .into_iter()
                        .chain(prior.iter().map(|path| {
                            (
                                path.parent()
                                    .expect("prior parent")
                                    .file_name()
                                    .expect("prior name")
                                    .to_os_string(),
                                0o040_000,
                            )
                        }))
                        .collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }
        }
        #[cfg(unix)]
        mod restore {
            use super::super::{
                PERSISTENT_ARTIFACT, locked_fixture, manifest_fixture, snapshot_fixture,
            };
            use std::ffi::OsString;
            use std::os::unix::fs::{MetadataExt as _, symlink};
            use std::path::PathBuf;
            use std::{fs, io};
            #[test]
            fn preserves_a_corrupt_manifest_and_its_original_decode_error() {
                let control = b"{";
                let (owned, seed) = manifest_fixture(control);
                let worker = seed.workspace.join("worker");

                let result = seed.restore(&worker);

                let refusal = result.expect_err("corrupt manifest");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert_eq!(
                    refusal.to_string(),
                    "invalid type: map, expected a sequence at line 1 column 0"
                );
                assert!(
                    refusal
                        .get_ref()
                        .expect("original decode cause")
                        .is::<serde_json::Error>()
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("retained control"),
                    control
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("artifact")).expect("retained artifact"),
                    b"payload"
                );
                assert!(!worker.exists());
                assert_eq!(
                    fs::read(seed.root.join("publication.lock")).expect("publication lock"),
                    b""
                );
                assert_eq!(
                    fs::read_dir(&seed.workspace)
                        .expect("empty workspace")
                        .count(),
                    0
                );
                assert!(owned.path().is_dir());
            }
            #[test]
            fn refuses_an_empty_manifest_without_creating_a_worker() {
                let control = b"[]";
                let (owned, seed) = manifest_fixture(control);
                let worker = seed.workspace.join("worker");

                let result = seed.restore(&worker);

                let refusal = result.expect_err("empty manifest");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert_eq!(
                    refusal.to_string(),
                    "seed manifest contains no dependency artifacts"
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("retained control"),
                    control
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("artifact")).expect("retained artifact"),
                    b"payload"
                );
                assert!(!worker.exists());
                assert_eq!(
                    fs::read(seed.root.join("publication.lock")).expect("publication lock"),
                    b""
                );
                assert_eq!(
                    fs::read_dir(&seed.workspace)
                        .expect("empty workspace")
                        .count(),
                    0
                );
                assert!(owned.path().is_dir());
            }
            #[test]
            fn refuses_a_parent_manifest_path_without_changing_the_outer_artifact() {
                let control = br#"[["../outside",7]]"#;
                let (owned, seed) = manifest_fixture(control);
                let outside = seed.root.join("outside");
                fs::write(&outside, b"outside").expect("outer artifact");
                let worker = seed.workspace.join("worker");

                let result = seed.restore(&worker);

                let refusal = result.expect_err("parent path");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert_eq!(
                    refusal.to_string(),
                    "seed manifest contains an invalid relative path"
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("retained control"),
                    control
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("artifact")).expect("retained artifact"),
                    b"payload"
                );
                assert_eq!(
                    fs::read(outside).expect("outer artifact retained"),
                    b"outside"
                );
                assert!(!worker.exists());
                assert_eq!(
                    fs::read(seed.root.join("publication.lock")).expect("publication lock"),
                    b""
                );
                assert_eq!(
                    fs::read_dir(&seed.workspace)
                        .expect("empty workspace")
                        .count(),
                    0
                );
                assert!(owned.path().is_dir());
            }
            #[test]
            fn refuses_a_changed_artifact_size_without_creating_a_worker() {
                let control = br#"[["artifact",8]]"#;
                let (owned, seed) = manifest_fixture(control);
                let worker = seed.workspace.join("worker");

                let result = seed.restore(&worker);

                let refusal = result.expect_err("artifact size differs");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert_eq!(
                    refusal.to_string(),
                    "seed manifest no longer matches artifact sizes"
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("retained control"),
                    control
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("artifact")).expect("retained artifact"),
                    b"payload"
                );
                assert!(!worker.exists());
                assert_eq!(
                    fs::read(seed.root.join("publication.lock")).expect("publication lock"),
                    b""
                );
                assert_eq!(
                    fs::read_dir(&seed.workspace)
                        .expect("empty workspace")
                        .count(),
                    0
                );
                assert!(owned.path().is_dir());
            }
            #[test]
            fn refuses_a_directory_artifact_without_creating_a_worker() {
                let (owned, seed) = manifest_fixture(b"[]");
                let artifact = seed.snapshot.join("artifact");
                fs::remove_file(&artifact).expect("replace artifact");
                fs::create_dir_all(&artifact).expect("directory artifact");
                let length = fs::symlink_metadata(&artifact)
                    .expect("directory metadata")
                    .len();
                let control = serde_json::to_vec(&[(PathBuf::from("artifact"), length)])
                    .expect("matching directory size");
                fs::write(seed.snapshot.join("rti-seed-manifest.json"), &control)
                    .expect("directory manifest");
                let worker = seed.workspace.join("worker");

                let result = seed.restore(&worker);

                let refusal = result.expect_err("regular artifact required");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert_eq!(
                    refusal.to_string(),
                    "seed manifest no longer matches artifact sizes"
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("retained control"),
                    control
                );
                assert!(
                    fs::symlink_metadata(&artifact)
                        .expect("retained artifact kind")
                        .is_dir()
                );
                assert_eq!(
                    fs::read_dir(artifact)
                        .expect("empty artifact directory")
                        .count(),
                    0
                );
                assert!(!worker.exists());
                assert_eq!(
                    fs::read(seed.root.join("publication.lock")).expect("publication lock"),
                    b""
                );
                assert_eq!(
                    fs::read_dir(&seed.workspace)
                        .expect("empty workspace")
                        .count(),
                    0
                );
                assert!(owned.path().is_dir());
            }
            #[test]
            fn refuses_a_symbolic_link_artifact_without_following_it() {
                let (owned, seed) = manifest_fixture(b"[]");
                let artifact = seed.snapshot.join("artifact");
                let outside = owned.path().join("outside");
                fs::write(&outside, b"outside").expect("outer artifact");
                fs::remove_file(&artifact).expect("replace artifact");
                symlink(&outside, &artifact).expect("artifact alias");
                let length = fs::symlink_metadata(&artifact)
                    .expect("alias metadata")
                    .len();
                let control = serde_json::to_vec(&[(PathBuf::from("artifact"), length)])
                    .expect("matching alias size");
                fs::write(seed.snapshot.join("rti-seed-manifest.json"), &control)
                    .expect("alias manifest");
                let worker = seed.workspace.join("worker");

                let result = seed.restore(&worker);

                let refusal = result.expect_err("real artifact required");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert_eq!(
                    refusal.to_string(),
                    "seed manifest no longer matches artifact sizes"
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("retained control"),
                    control
                );
                assert_eq!(
                    fs::read_link(&artifact).expect("retained artifact alias"),
                    outside
                );
                assert!(
                    fs::symlink_metadata(artifact)
                        .expect("retained artifact kind")
                        .file_type()
                        .is_symlink()
                );
                assert_eq!(
                    fs::read(outside).expect("outer artifact retained"),
                    b"outside"
                );
                assert!(!worker.exists());
                assert_eq!(
                    fs::read(seed.root.join("publication.lock")).expect("publication lock"),
                    b""
                );
                assert_eq!(
                    fs::read_dir(&seed.workspace)
                        .expect("empty workspace")
                        .count(),
                    0
                );
                assert!(owned.path().is_dir());
            }
            #[test]
            fn restores_a_valid_legacy_snapshot_as_a_positive_control() {
                let bytes = b"legacy dependency";
                let fixture = super::super::epoch_fixture(bytes);
                let worker = fixture.workspace.join("legacy-worker");

                fixture
                    .legacy
                    .restore(&worker)
                    .expect("legacy snapshot otherwise admissible");

                assert_eq!(
                    fs::read(worker.join(PERSISTENT_ARTIFACT)).expect("legacy copy"),
                    bytes
                );
                assert_eq!(
                    fs::read(fixture.legacy.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("legacy retained"),
                    bytes
                );
                assert!(fixture.source.path().is_dir());
                assert!(fixture.owned.path().is_dir());
            }
            #[test]
            fn keeps_rejected_epoch_snapshots_cold_without_removing_the_old_payload() {
                let bytes = b"legacy dependency";
                let fixture = super::super::epoch_fixture(bytes);
                let worker = fixture.workspace.join("current-worker");

                let refusal = fixture
                    .current
                    .restore(&worker)
                    .expect_err("rejected epoch remains cold");

                assert_eq!(refusal.kind(), io::ErrorKind::NotFound);
                assert_eq!(
                    fs::symlink_metadata(&worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(fixture.legacy.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("legacy retained"),
                    bytes
                );
                assert!(fixture.source.path().is_dir());
                assert!(fixture.owned.path().is_dir());
            }
            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn restores_only_complete_snapshots_under_a_shared_lock() {
                let bytes = b"payload".as_slice();
                let mut fixture = snapshot_fixture(bytes);
                let source = fixture.source.path().join("lib.rs");
                let owned = fixture.owned.path().to_path_buf();

                let parent_frame = fixture
                    .input_directories
                    .iter_mut()
                    .find(|entry| entry.0 == fixture.seed.workspace)
                    .expect("worker parent frame");
                parent_frame.1.push((OsString::from("worker"), 0o040_000));
                parent_frame.1.sort_unstable();

                let result = fixture.seed.restore(&fixture.worker);

                result.expect("warm restoration");
                assert_eq!(
                    fs::read(fixture.worker.join(PERSISTENT_ARTIFACT)).expect("private copy"),
                    bytes
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.worker.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular worker artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("worker artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                assert_eq!(
                    fixture
                        .worker_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.worker.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real worker directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("worker entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("worker entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("worker entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.worker_directories
                );
                fs::write(fixture.worker.join(PERSISTENT_ARTIFACT), b"private write")
                    .expect("private mutation");
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("pristine snapshot"),
                    bytes
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(source).expect("immutable source retained"),
                    b"pub fn value() -> u8 { 7 }"
                );
                assert!(owned.is_dir());
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }
            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn refuses_restoration_while_the_exclusive_lock_is_held() {
                let bytes = b"payload".as_slice();
                let (fixture, _held) = locked_fixture(bytes);
                let source = fixture.source.path().join("lib.rs");
                let owned = fixture.owned.path().to_path_buf();

                let result = fixture.seed.restore(&fixture.worker);

                let refusal = result.expect_err("exclusive restoration lock");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert!(matches!(
                    refusal
                        .get_ref()
                        .expect("lock contention cause")
                        .downcast_ref::<fs::TryLockError>(),
                    Some(fs::TryLockError::WouldBlock)
                ));
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("snapshot unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(source).expect("immutable source retained"),
                    b"pub fn value() -> u8 { 7 }"
                );
                assert!(owned.is_dir());
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"held publication".as_slice()
                );
            }
        }
        #[cfg(unix)]
        mod prepare {
            use super::super::{
                PERSISTENT_ARTIFACT, candidate_retention, foreign_fixture, manifest_fixture,
                persistent_fixture, prior_snapshots, reaped_fixture, snapshot_fixture,
            };
            use std::ffi::OsString;
            use std::os::unix::fs::MetadataExt as _;
            use std::path::{Path, PathBuf};
            use std::{fs, io};

            #[test]
            fn preserves_a_target_parent_error_without_attempting_restoration() {
                let control = br#"[["artifact",7]]"#;
                let (owned, seed) = manifest_fixture(control);
                let blocked = owned.path().join("blocked");
                fs::write(&blocked, b"parent blocker").expect("regular target parent");
                let target = blocked.join("worker");

                let result = seed.prepare(&target);

                assert_eq!(
                    result.expect_err("target parent is a file").kind(),
                    io::ErrorKind::NotADirectory
                );
                assert_eq!(
                    fs::read(blocked).expect("retained parent blocker"),
                    b"parent blocker"
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("retained control"),
                    control
                );
                assert_eq!(
                    fs::read(seed.snapshot.join("artifact")).expect("retained artifact"),
                    b"payload"
                );
                assert!(!seed.root.join("publication.lock").exists());
                assert_eq!(
                    fs::read_dir(&seed.workspace)
                        .expect("empty workspace")
                        .count(),
                    0
                );
                assert!(owned.path().is_dir());
            }

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn preserves_foreign_targets_and_falls_back_cold_on_invalid_snapshots() {
                let bytes = b"payload".as_slice();
                let fixture = foreign_fixture(bytes);
                let source = fixture.source.path().join("lib.rs");
                let owned = fixture.owned.path().to_path_buf();

                let result = fixture.seed.prepare(&fixture.worker);

                let refusal = result.expect_err("fresh target required");
                assert_eq!(refusal.kind(), io::ErrorKind::AlreadyExists);
                assert_eq!(refusal.to_string(), "cache target must be fresh");
                assert_eq!(
                    fs::read(&fixture.worker).expect("foreign target retained"),
                    b"foreign target"
                );
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("snapshot unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(source).expect("immutable source retained"),
                    b"pub fn value() -> u8 { 7 }"
                );
                assert!(owned.is_dir());
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(
                    fixture
                        .seed
                        .snapshot
                        .file_name()
                        .expect("snapshot name")
                        .to_os_string(),
                    0o040_000,
                )];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
            }
            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn keeps_a_missing_snapshot_as_a_cold_cache_miss() {
                let bytes = b"payload".as_slice();
                let fixture = persistent_fixture(bytes);
                let source = fixture.source.path().join("lib.rs");
                let owned = fixture.owned.path().to_path_buf();

                let result = fixture.seed.prepare(&fixture.worker);

                result.expect("cold preparation");
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect_err("snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(source).expect("immutable source retained"),
                    b"pub fn value() -> u8 { 7 }"
                );
                assert!(owned.is_dir());
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect_err("snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries =
                    vec![(OsString::from("publication.lock"), 0o100_000)];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }
            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn keeps_a_reaped_snapshot_as_a_cold_cache_miss() {
                let bytes = b"payload".as_slice();
                let fixture = reaped_fixture(bytes);
                let source = fixture.source.path().join("lib.rs");
                let owned = fixture.owned.path().to_path_buf();

                let mut expected_directories = fixture.snapshot_directories.clone();
                expected_directories
                    .get_mut(4)
                    .expect("dependency directory")
                    .1
                    .retain(|entry| entry.0 != "libdependency-000000000000abcd.rlib");

                let result = fixture.seed.prepare(&fixture.worker);

                result.expect("reaped preparation is cold");
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert!(!fixture.seed.snapshot.join(PERSISTENT_ARTIFACT).exists());
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(source).expect("immutable source retained"),
                    b"pub fn value() -> u8 { 7 }"
                );
                assert!(owned.is_dir());
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .filter(|artifact| artifact.0.as_path() != Path::new(PERSISTENT_ARTIFACT))
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture
                        .artifact_files
                        .iter()
                        .filter(|artifact| artifact.0.as_path() != Path::new(PERSISTENT_ARTIFACT))
                        .cloned()
                        .collect::<Vec<_>>()
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    expected_directories
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }
            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn restores_a_complete_snapshot_to_a_private_worker() {
                let bytes = b"payload".as_slice();
                let mut fixture = snapshot_fixture(bytes);
                let source = fixture.source.path().join("lib.rs");
                let owned = fixture.owned.path().to_path_buf();

                let parent_frame = fixture
                    .input_directories
                    .iter_mut()
                    .find(|entry| entry.0 == fixture.seed.workspace)
                    .expect("worker parent frame");
                parent_frame.1.push((OsString::from("worker"), 0o040_000));
                parent_frame.1.sort_unstable();

                let result = fixture.seed.prepare(&fixture.worker);

                result.expect("warm preparation");
                assert_eq!(
                    fs::read(fixture.worker.join(PERSISTENT_ARTIFACT)).expect("private copy"),
                    bytes
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.worker.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular worker artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("worker artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                assert_eq!(
                    fixture
                        .worker_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.worker.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real worker directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("worker entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("worker entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("worker entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.worker_directories
                );
                fs::write(fixture.worker.join(PERSISTENT_ARTIFACT), b"private write")
                    .expect("private mutation");
                assert_eq!(
                    fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT))
                        .expect("snapshot unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fs::read(source).expect("immutable source retained"),
                    b"pub fn value() -> u8 { 7 }"
                );
                assert!(owned.is_dir());
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect("real snapshot")
                        .mode()
                        & 0o170_000,
                    0o040_000
                );
                assert_eq!(
                    fixture
                        .artifact_files
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("regular snapshot artifact")
                                    .mode()
                                    & 0o170_000,
                                0o100_000
                            );
                            (
                                relative.clone(),
                                fs::read(path).expect("snapshot artifact bytes"),
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.artifact_files
                );
                let mut manifest_rows: Vec<(PathBuf, u64)> = serde_json::from_slice(
                    &fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json"))
                        .expect("manifest bytes"),
                )
                .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(
                    fixture
                        .snapshot_directories
                        .iter()
                        .map(|artifact| {
                            let relative = &artifact.0;
                            let path = fixture.seed.snapshot.join(relative);
                            assert_eq!(
                                fs::symlink_metadata(&path)
                                    .expect("real snapshot directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("snapshot entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("snapshot entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (relative.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.snapshot_directories
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![
                    (
                        fixture
                            .seed
                            .snapshot
                            .file_name()
                            .expect("snapshot name")
                            .to_os_string(),
                        0o040_000,
                    ),
                    (OsString::from("publication.lock"), 0o100_000),
                ];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn keeps_cold_preparation_available_beside_eight_snapshots() {
                let bytes = b"dependency".as_slice();
                let fixture = persistent_fixture(bytes);
                let size = 1;
                let prior = prior_snapshots(&fixture, 8, size);

                let prior_identity = prior
                    .iter()
                    .map(|path| {
                        let metadata = fs::symlink_metadata(path).expect("prior metadata");
                        let mut sentinel = [0; 1];
                        io::Read::read_exact(
                            &mut fs::File::open(path).expect("prior open"),
                            &mut sentinel,
                        )
                        .expect("prior sentinel");
                        (
                            path.clone(),
                            [
                                i128::from(metadata.dev()),
                                i128::from(metadata.ino()),
                                i128::from(metadata.mode()),
                                i128::from(metadata.len()),
                                i128::from(metadata.mtime()),
                                i128::from(metadata.mtime_nsec()),
                            ],
                            sentinel,
                        )
                    })
                    .collect::<Vec<_>>();

                let result = fixture.seed.prepare(&fixture.worker);

                result.expect("cold preparation remains available");
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect_err("snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| fs::metadata(path).expect("prior retained").len())
                        .collect::<Vec<_>>(),
                    vec![size; prior.len()]
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect_err("snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| {
                            let metadata = fs::symlink_metadata(path).expect("prior metadata");
                            let mut sentinel = [0; 1];
                            io::Read::read_exact(
                                &mut fs::File::open(path).expect("prior open"),
                                &mut sentinel,
                            )
                            .expect("prior sentinel");
                            (
                                path.clone(),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                                sentinel,
                            )
                        })
                        .collect::<Vec<_>>(),
                    prior_identity
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries =
                    vec![(OsString::from("publication.lock"), 0o100_000)]
                        .into_iter()
                        .chain(prior.iter().map(|path| {
                            (
                                path.parent()
                                    .expect("prior parent")
                                    .file_name()
                                    .expect("prior name")
                                    .to_os_string(),
                                0o040_000,
                            )
                        }))
                        .collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }

            #[test]
            #[expect(
                clippy::too_many_lines,
                reason = "one cache Act retains complete inline no-follow filesystem frame observations"
            )]
            fn keeps_cold_preparation_available_beyond_the_publication_byte_ceiling() {
                let bytes = b"dependency".as_slice();
                let fixture = persistent_fixture(bytes);
                let limit: u64 = 2 * 1024 * 1024 * 1024;
                let size = limit
                    .checked_sub(candidate_retention(&fixture))
                    .expect("small candidate")
                    .checked_add(1)
                    .expect("next byte");
                let prior = prior_snapshots(&fixture, 1, size);

                let prior_identity = prior
                    .iter()
                    .map(|path| {
                        let metadata = fs::symlink_metadata(path).expect("prior metadata");
                        let mut sentinel = [0; 1];
                        io::Read::read_exact(
                            &mut fs::File::open(path).expect("prior open"),
                            &mut sentinel,
                        )
                        .expect("prior sentinel");
                        (
                            path.clone(),
                            [
                                i128::from(metadata.dev()),
                                i128::from(metadata.ino()),
                                i128::from(metadata.mode()),
                                i128::from(metadata.len()),
                                i128::from(metadata.mtime()),
                                i128::from(metadata.mtime_nsec()),
                            ],
                            sentinel,
                        )
                    })
                    .collect::<Vec<_>>();

                let result = fixture.seed.prepare(&fixture.worker);

                result.expect("cold preparation remains available");
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect_err("snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| fs::metadata(path).expect("prior retained").len())
                        .collect::<Vec<_>>(),
                    vec![size; prior.len()]
                );
                assert_eq!(
                    fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"),
                    bytes
                );
                assert_eq!(
                    fixture
                        .input_files
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            let metadata =
                                fs::symlink_metadata(path).expect("retained input metadata");
                            (
                                path.clone(),
                                fs::read(path).expect("retained input bytes"),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                            )
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_files
                );
                assert_eq!(
                    fixture
                        .input_directories
                        .iter()
                        .map(|input| {
                            let path = &input.0;
                            assert_eq!(
                                fs::symlink_metadata(path)
                                    .expect("retained directory")
                                    .mode()
                                    & 0o170_000,
                                0o040_000
                            );
                            let mut entries = fs::read_dir(path)
                                .expect("retained directory entries")
                                .map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (
                                        entry.file_name(),
                                        fs::symlink_metadata(entry.path())
                                            .expect("retained entry kind")
                                            .mode()
                                            & 0o170_000,
                                    )
                                })
                                .collect::<Vec<_>>();
                            entries.sort_unstable();
                            (path.clone(), entries)
                        })
                        .collect::<Vec<_>>(),
                    fixture.input_directories
                );
                assert_eq!(
                    fs::symlink_metadata(&fixture.seed.snapshot)
                        .expect_err("snapshot absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    prior
                        .iter()
                        .map(|path| {
                            let metadata = fs::symlink_metadata(path).expect("prior metadata");
                            let mut sentinel = [0; 1];
                            io::Read::read_exact(
                                &mut fs::File::open(path).expect("prior open"),
                                &mut sentinel,
                            )
                            .expect("prior sentinel");
                            (
                                path.clone(),
                                [
                                    i128::from(metadata.dev()),
                                    i128::from(metadata.ino()),
                                    i128::from(metadata.mode()),
                                    i128::from(metadata.len()),
                                    i128::from(metadata.mtime()),
                                    i128::from(metadata.mtime_nsec()),
                                ],
                                sentinel,
                            )
                        })
                        .collect::<Vec<_>>(),
                    prior_identity
                );
                let mut cache_entries = fs::read_dir(&fixture.cache)
                    .expect("cache entries")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("cache entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("cache entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries =
                    vec![(OsString::from("publication.lock"), 0o100_000)]
                        .into_iter()
                        .chain(prior.iter().map(|path| {
                            (
                                path.parent()
                                    .expect("prior parent")
                                    .file_name()
                                    .expect("prior name")
                                    .to_os_string(),
                                0o040_000,
                            )
                        }))
                        .collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(
                    fs::symlink_metadata(&fixture.worker)
                        .expect_err("worker absent")
                        .kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(
                    fs::read(fixture.cache.join("publication.lock"))
                        .expect("publication lock bytes"),
                    b"".as_slice()
                );
            }
        }
    }
    #[cfg(unix)]
    mod private_root {
        use super::*;
        #[test]
        fn preserves_a_missing_parent_error_without_creating_it() {
            let temporary = tempfile::tempdir().expect("fixture");
            let parent = temporary.path().join("missing-parent");

            let result = super::super::private_root(&parent);

            assert_eq!(
                result.expect_err("missing parent").kind(),
                io::ErrorKind::NotFound
            );
            assert!(!parent.exists());
            assert_eq!(
                fs::read_dir(temporary.path())
                    .expect("retained empty fixture")
                    .count(),
                0
            );
        }

        #[test]
        fn preserves_a_file_parent_error_without_replacing_the_file() {
            let temporary = tempfile::tempdir().expect("fixture");
            let parent = temporary.path().join("parent-file");
            fs::write(&parent, b"retained parent").expect("file parent");
            let inode = fs::symlink_metadata(&parent)
                .expect("parent metadata")
                .ino();

            let result = super::super::private_root(&parent);

            assert_eq!(
                result.expect_err("file parent").kind(),
                io::ErrorKind::NotADirectory
            );
            assert_eq!(
                fs::read(&parent).expect("retained parent bytes"),
                b"retained parent"
            );
            let metadata = fs::symlink_metadata(parent).expect("retained parent metadata");
            assert!(metadata.is_file());
            assert_eq!(metadata.ino(), inode);
            assert_eq!(
                fs::read_dir(temporary.path())
                    .expect("retained fixture")
                    .count(),
                1
            );
        }

        #[test]
        fn admits_only_an_owner_only_real_directory() {
            let temporary = tempfile::tempdir().expect("fixture");
            let expected = fs::canonicalize(temporary.path())
                .expect("canonical parent")
                .join(format!(
                    "rust-test-isolator-build-cache-{}",
                    geteuid().as_raw()
                ));

            let result = super::super::private_root(temporary.path());

            assert_eq!(result.expect("private root"), expected);
            assert_eq!(
                fs::metadata(&expected).expect("root").permissions().mode() & 0o777,
                0o700
            );
        }

        #[test]
        fn admits_an_existing_owner_only_real_directory() {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path())
                .expect("canonical parent")
                .join(format!(
                    "rust-test-isolator-build-cache-{}",
                    geteuid().as_raw()
                ));
            fs::create_dir_all(&root).expect("existing root");
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private mode");
            let inode = fs::metadata(&root).expect("existing metadata").ino();

            let result = super::super::private_root(temporary.path());

            assert_eq!(result.expect("existing private root"), root);
            assert_eq!(fs::metadata(&root).expect("retained inode").ino(), inode);
            assert_eq!(
                fs::metadata(&root)
                    .expect("retained mode")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }

        #[test]
        fn refuses_a_shared_real_directory_without_removing_it() {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path())
                .expect("canonical parent")
                .join(format!(
                    "rust-test-isolator-build-cache-{}",
                    geteuid().as_raw()
                ));
            fs::create_dir_all(&root).expect("shared root");
            fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).expect("shared mode");
            let inode = fs::metadata(&root).expect("shared metadata").ino();

            let result = super::super::private_root(temporary.path());

            assert_eq!(
                result.expect_err("shared root").to_string(),
                "build cache must be an owner-only real directory"
            );
            assert!(root.is_dir());
            assert_eq!(fs::metadata(&root).expect("retained inode").ino(), inode);
            assert_eq!(
                fs::metadata(&root)
                    .expect("retained mode")
                    .permissions()
                    .mode()
                    & 0o777,
                0o777
            );
        }
    }
    use super::*;
    #[cfg(unix)]
    use crate::dependency_seed::fixture_unit;
    use crate::model::digest::Digest;
    use crate::model::repository::{
        ConfigurationGraphFingerprint, FeatureSelection, InheritedEnvironmentFingerprint, Profile,
        TargetTriple, ToolProbe, fixture_cargo_execution_inputs,
    };

    #[cfg(unix)]
    use std::ffi::OsString;
    #[cfg(unix)]
    pub(super) const PERSISTENT_ARTIFACT: &str = "debug/deps/libdependency-000000000000abcd.rlib";

    #[cfg(unix)]
    /// Sorted frame rows compare unordered inventories and manifest multisets;
    /// duplicates remain observable because expectations never deduplicate them.
    pub(super) struct PersistentFixture {
        pub artifact_files: Vec<(PathBuf, Vec<u8>)>,
        pub cache: PathBuf,
        pub donor: PathBuf,
        pub input_directories: Vec<(PathBuf, Vec<(OsString, u32)>)>,
        pub input_files: Vec<(PathBuf, Vec<u8>, [i128; 6])>,
        pub owned: tempfile::TempDir,
        pub seed: Seed,
        pub snapshot_directories: Vec<(PathBuf, Vec<(OsString, u32)>)>,
        pub snapshot_rows: Vec<(PathBuf, u64)>,
        pub source: tempfile::TempDir,
        pub worker: PathBuf,
        pub worker_directories: Vec<(PathBuf, Vec<(OsString, u32)>)>,
    }

    pub(super) struct CoverageFixture {
        pub expected_snapshot: PathBuf,
        pub seed: Seed,
        pub toolchain: &'static str,
        pub tools: ToolVersions,
    }

    pub(super) struct CompatibilityFixture {
        pub build: BuildConfiguration,
        pub expected_snapshot: PathBuf,
        pub inputs: CargoExecutionInputs,
        pub lock: PathBuf,
        pub owned: tempfile::TempDir,
        pub root: PathBuf,
        pub tools: ToolVersions,
        pub workspace: PathBuf,
    }

    #[cfg(unix)]
    pub(super) struct EpochFixture {
        pub build: BuildConfiguration,
        pub current: Seed,
        pub inputs: CargoExecutionInputs,
        pub legacy: Seed,
        pub lock: PathBuf,
        pub owned: tempfile::TempDir,
        pub root: PathBuf,
        pub source: tempfile::TempDir,
        pub tools: ToolVersions,
        pub workspace: PathBuf,
    }

    pub(super) fn compatibility_fixture() -> CompatibilityFixture {
        let owned = tempfile::tempdir().expect("fixture");
        let root = fs::canonicalize(owned.path()).expect("canonical fixture");
        let lock = root.join("Cargo.lock");
        fs::write(&lock, b"resolution one").expect("lock");
        let tools = ToolVersions::from_probes(vec![
            ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (first)").expect("Cargo"),
            ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (first)").expect("Rustc"),
        ])
        .expect("tools");
        let build = configuration();
        let inputs = fixture_cargo_execution_inputs();
        let mut baseline = Encoder::new();
        baseline
            .field("rti/pristine-dependencies/v8")
            .field_bytes(root.as_os_str().as_encoded_bytes())
            .field(&inputs.configuration_graph().to_string())
            .field(&inputs.inherited_environment().to_string())
            .field_bytes(b"resolution one")
            .field(build.target.text())
            .field(build.profile.name())
            .field(build.features.name());
        for (tool, version) in tools.pins() {
            let exact = tools.exact(tool).expect("captured fixture tool");
            baseline
                .field(tool.name())
                .field(&version.to_string())
                .field("exact")
                .field(exact.reported_name())
                .field(exact.build().expect("captured fixture build"));
        }
        let expected_snapshot = root.join(baseline.finish().to_string());
        fs::write(root.join("source.rs"), b"changed application source").expect("source");
        CompatibilityFixture {
            build,
            expected_snapshot,
            inputs,
            lock,
            owned,
            root: root.clone(),
            tools,
            workspace: root,
        }
    }

    pub(super) fn workspace_fixture() -> CompatibilityFixture {
        let mut fixture = compatibility_fixture();
        fixture.workspace = fixture.root.join("other");
        fs::create_dir_all(&fixture.workspace).expect("other workspace");
        fixture
    }
    pub(super) fn configuration_fixture() -> CompatibilityFixture {
        let mut fixture = compatibility_fixture();
        fixture.inputs = CargoExecutionInputs::new(
            ConfigurationGraphFingerprint::new(Digest::of_bytes(b"different captured input")),
            fixture.inputs.source_lock(),
            fixture.inputs.inherited_environment(),
        );
        fixture
    }
    pub(super) fn environment_fixture() -> CompatibilityFixture {
        let mut fixture = compatibility_fixture();
        fixture.inputs = CargoExecutionInputs::new(
            fixture.inputs.configuration_graph(),
            fixture.inputs.source_lock(),
            InheritedEnvironmentFingerprint::new(Digest::of_bytes(b"different captured input")),
        );
        fixture
    }
    pub(super) fn rustc_fixture() -> CompatibilityFixture {
        let mut fixture = compatibility_fixture();
        fixture.tools = ToolVersions::from_probes(vec![
            ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (first)").expect("Cargo"),
            ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (second)").expect("changed Rustc"),
        ])
        .expect("changed Rustc");
        fixture
    }
    pub(super) fn target_fixture() -> CompatibilityFixture {
        let mut fixture = compatibility_fixture();
        fixture.build.target = TargetTriple::parse("x86_64-apple-darwin").expect("other target");
        fixture
    }
    pub(super) fn lockfile_fixture() -> CompatibilityFixture {
        let fixture = compatibility_fixture();
        fs::write(&fixture.lock, b"resolution two").expect("changed lock");
        fixture
    }

    /// Arranges exact driver reports and the frozen coverage-key field protocol.
    pub(super) fn coverage_fixture(
        build: &str,
        changed: Option<ToolName>,
        toolchain: &'static str,
        declared: bool,
    ) -> CoverageFixture {
        use crate::model::repository::{ToolProbe, Version};
        let root = PathBuf::from("/owned/coverage-cache");
        let seed = Seed {
            immutable_roots: vec![PathBuf::from("/owned/registry")],
            root: root.clone(),
            snapshot: root.join("stable-input-key"),
            workspace: PathBuf::from("/owned/workspace"),
        };
        let mut expected = Encoder::new();
        expected
            .field("rti/branch-dependencies/v1;branch;no-cfg-coverage;no-cfg-coverage-nightly")
            .field("/owned/coverage-cache/stable-input-key")
            .field(toolchain);
        let tools = if declared {
            expected
                .field("rustc-branch-coverage")
                .field("1.100.0-nightly")
                .field("declared");
            ToolVersions::new(vec![
                (
                    ToolName::Rustc,
                    Version::parse("1.98.1").expect("stable version"),
                ),
                (
                    ToolName::RustcBranchCoverage,
                    Version::parse("1.100.0-nightly").expect("nightly version"),
                ),
            ])
            .expect("declared tools")
        } else {
            let mut probes =
                vec![ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (stable)").expect("stable")];
            for (tool, logical, reported, version) in [
                (
                    ToolName::CargoBranchCoverage,
                    "cargo-branch-coverage",
                    "cargo",
                    "1.100.0-nightly",
                ),
                (
                    ToolName::RustcBranchCoverage,
                    "rustc-branch-coverage",
                    "rustc",
                    "1.100.0-nightly",
                ),
                (
                    ToolName::CargoLlvmCov,
                    "cargo-llvm-cov",
                    "cargo-llvm-cov",
                    "0.8.0",
                ),
            ] {
                let exact_build = if changed == Some(tool) {
                    format!("({build}changed)")
                } else {
                    format!("({build})")
                };
                probes.push(
                    ToolProbe::parse(tool, &format!("{reported} {version} {exact_build}"))
                        .expect("exact driver"),
                );
                expected
                    .field(logical)
                    .field(version)
                    .field("exact")
                    .field(reported)
                    .field(&exact_build);
            }
            ToolVersions::from_probes(probes).expect("exact tools")
        };
        CoverageFixture {
            expected_snapshot: root.join(expected.finish().to_string()),
            seed,
            toolchain,
            tools,
        }
    }

    /// The rejected v7 key is a frozen compatibility protocol, not the current encoder.
    #[cfg(unix)]
    pub(super) fn epoch_fixture(bytes: &[u8]) -> EpochFixture {
        use crate::model::repository::Version;
        let temporary = tempfile::tempdir().expect("fixture");
        let workspace = fs::canonicalize(temporary.path()).expect("canonical workspace");
        let root = private_root(&workspace).expect("private cache root");
        let lock = workspace.join("Cargo.lock");
        fs::write(&lock, b"resolution").expect("lock");
        let build = configuration();
        let tools = ToolVersions::new(vec![(
            ToolName::Rustc,
            Version::parse("1.98.1").expect("version"),
        )])
        .expect("declared compiler");
        let inputs = fixture_cargo_execution_inputs();
        let mut old_key = Encoder::new();
        old_key
            .field("rti/pristine-dependencies/v7")
            .field_bytes(workspace.as_os_str().as_encoded_bytes())
            .field(&inputs.configuration_graph().to_string())
            .field(&inputs.inherited_environment().to_string())
            .field_bytes(b"resolution")
            .field(build.target.text())
            .field(build.profile.name())
            .field(build.features.name())
            .field(ToolName::Rustc.name())
            .field("1.98.1")
            .field("declared");
        let donor = workspace.join("donor");
        let source = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
        let artifact = "debug/deps/libdependency-000000000000abcd.rlib";
        fs::write(donor.join(artifact), bytes).expect("legacy payload");
        let old_snapshot = root.join(old_key.finish().to_string());
        dependency_seed::seed(
            &donor,
            &old_snapshot,
            &workspace,
            &[source.path().to_path_buf()],
        )
        .expect("legacy admitted units");
        let files = manifest(&old_snapshot).expect("legacy manifest");
        fs::write(
            old_snapshot.join("rti-seed-manifest.json"),
            serde_json::to_vec(&files).expect("legacy JSON"),
        )
        .expect("legacy manifest control");
        let legacy = Seed {
            immutable_roots: vec![source.path().to_path_buf()],
            root: root.clone(),
            snapshot: old_snapshot,
            workspace: workspace.clone(),
        };
        let mut current_key = Encoder::new();
        current_key
            .field("rti/pristine-dependencies/v8")
            .field_bytes(workspace.as_os_str().as_encoded_bytes())
            .field(&inputs.configuration_graph().to_string())
            .field(&inputs.inherited_environment().to_string())
            .field_bytes(b"resolution")
            .field(build.target.text())
            .field(build.profile.name())
            .field(build.features.name())
            .field(ToolName::Rustc.name())
            .field("1.98.1")
            .field("declared");
        let current = Seed {
            immutable_roots: vec![source.path().to_path_buf()],
            root: root.clone(),
            snapshot: root.join(current_key.finish().to_string()),
            workspace: workspace.clone(),
        };
        EpochFixture {
            build,
            current,
            inputs,
            legacy,
            lock,
            owned: temporary,
            root,
            source,
            tools,
            workspace,
        }
    }

    fn configuration() -> BuildConfiguration {
        BuildConfiguration {
            target: TargetTriple::parse("aarch64-apple-darwin").expect("target"),
            profile: Profile::Test,
            features: FeatureSelection::Default,
        }
    }

    #[cfg(unix)]
    pub(super) fn candidate_retention(fixture: &PersistentFixture) -> u64 {
        const TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55\n";
        let mut files = [
            "debug/.fingerprint/dependency-000000000000abcd/lib-dependency",
            "debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json",
            "debug/deps/dependency-000000000000abcd.d",
            PERSISTENT_ARTIFACT,
        ]
        .into_iter()
        .map(|path| {
            (
                PathBuf::from(path),
                fs::metadata(fixture.donor.join(path))
                    .expect("fixture artifact metadata")
                    .len(),
            )
        })
        .collect::<Vec<_>>();
        files.push((
            PathBuf::from("CACHEDIR.TAG"),
            u64::try_from(TAG.len()).expect("tag bytes"),
        ));
        files.sort_unstable();
        let control = u64::try_from(serde_json::to_vec(&files).expect("fixture manifest").len())
            .expect("manifest bytes");
        files
            .iter()
            .try_fold(control, |total, &(_, length)| total.checked_add(length))
            .expect("small candidate")
    }

    #[cfg(unix)]
    pub(super) fn prior_snapshots(
        fixture: &PersistentFixture,
        count: u8,
        size: u64,
    ) -> Vec<PathBuf> {
        (0..count)
            .map(|number| {
                let directory = fixture.cache.join(format!("prior-{number}"));
                fs::create_dir_all(&directory).expect("prior snapshot");
                let path = directory.join("payload");
                let mut file = fs::File::create(&path).expect("prior payload");
                io::Write::write_all(&mut file, b"P").expect("prior sentinel");
                file.set_len(size).expect("sparse prior bytes");
                path
            })
            .collect()
    }

    #[cfg(unix)]
    #[expect(
        clippy::too_many_lines,
        reason = "Arrange records complete independent filesystem fixture data"
    )]
    pub(super) fn persistent_fixture(payload: &[u8]) -> PersistentFixture {
        let owned = tempfile::tempdir().expect("fixture");
        let root = fs::canonicalize(owned.path()).expect("canonical fixture");
        let cache = private_root(&root).expect("private cache");
        let donor = root.join("donor");
        let source = fixture_unit(&donor, "dependency", "000000000000abcd", &[], false);
        fs::write(donor.join(PERSISTENT_ARTIFACT), payload).expect("donor bytes");
        let lock = root.join("Cargo.lock");
        fs::write(&lock, b"resolution").expect("fixture resolution");
        let tools = ToolVersions::from_probes(vec![
            ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (first)").expect("fixture compiler"),
        ])
        .expect("fixture tools");
        let seed = Seed::try_new(
            &cache,
            &root,
            &lock,
            &configuration(),
            &tools,
            fixture_cargo_execution_inputs(),
            &[source.path().to_path_buf()],
        )
        .expect("fixture seed");
        let worker = root.join("worker");
        let paths = [
            "debug/.fingerprint/dependency-000000000000abcd/lib-dependency",
            "debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json",
            "debug/deps/dependency-000000000000abcd.d",
            PERSISTENT_ARTIFACT,
        ];
        let mut artifact_files = paths
            .into_iter()
            .map(|path| {
                (
                    PathBuf::from(path),
                    fs::read(donor.join(path)).expect("arranged artifact"),
                )
            })
            .collect::<Vec<_>>();
        artifact_files.push((
            PathBuf::from("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55\n".to_vec(),
        ));
        artifact_files.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        let snapshot_rows = artifact_files
            .iter()
            .map(|artifact| {
                let path = &artifact.0;
                let bytes = &artifact.1;
                (
                    path.clone(),
                    u64::try_from(bytes.len()).expect("small artifact"),
                )
            })
            .collect();
        let input_paths = paths
            .into_iter()
            .map(|path| donor.join(path))
            .chain([lock, source.path().join("lib.rs")]);
        let input_files = input_paths
            .map(|path| {
                let metadata = fs::symlink_metadata(&path).expect("arranged input metadata");
                let identity = [
                    i128::from(metadata.dev()),
                    i128::from(metadata.ino()),
                    i128::from(metadata.mode()),
                    i128::from(metadata.len()),
                    i128::from(metadata.mtime()),
                    i128::from(metadata.mtime_nsec()),
                ];
                let bytes = fs::read(&path).expect("arranged input bytes");
                (path, bytes, identity)
            })
            .collect();
        let directories = [
            root,
            donor.clone(),
            donor.join("debug"),
            donor.join("debug/.fingerprint"),
            donor.join("debug/.fingerprint/dependency-000000000000abcd"),
            donor.join("debug/deps"),
            source.path().to_path_buf(),
        ];
        let input_directories = directories
            .into_iter()
            .map(|path| {
                let mut entries = fs::read_dir(&path)
                    .expect("arranged directory")
                    .map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("arranged entry");
                        (
                            entry.file_name(),
                            fs::symlink_metadata(entry.path())
                                .expect("arranged entry kind")
                                .mode()
                                & 0o170_000,
                        )
                    })
                    .collect::<Vec<_>>();
                entries.sort_unstable();
                (path, entries)
            })
            .collect();
        let snapshot_directories = [
            (
                "",
                vec![
                    ("CACHEDIR.TAG", 0o100_000),
                    ("debug", 0o040_000),
                    ("rti-seed-manifest.json", 0o100_000),
                ],
            ),
            (
                "debug",
                vec![(".fingerprint", 0o040_000), ("deps", 0o040_000)],
            ),
            (
                "debug/.fingerprint",
                vec![("dependency-000000000000abcd", 0o040_000)],
            ),
            (
                "debug/.fingerprint/dependency-000000000000abcd",
                vec![
                    ("lib-dependency", 0o100_000),
                    ("lib-dependency.json", 0o100_000),
                ],
            ),
            (
                "debug/deps",
                vec![
                    ("dependency-000000000000abcd.d", 0o100_000),
                    ("libdependency-000000000000abcd.rlib", 0o100_000),
                ],
            ),
        ]
        .into_iter()
        .map(|(path, entries)| {
            let mut rows = entries
                .into_iter()
                .map(|(name, kind)| (OsString::from(name), kind))
                .collect::<Vec<_>>();
            rows.sort_unstable();
            (PathBuf::from(path), rows)
        })
        .collect::<Vec<_>>();
        let mut worker_directories = snapshot_directories.clone();
        worker_directories
            .get_mut(0)
            .expect("worker root directory")
            .1
            .retain(|entry| entry.0 != "rti-seed-manifest.json");
        PersistentFixture {
            artifact_files,
            cache,
            donor,
            input_directories,
            input_files,
            owned,
            seed,
            snapshot_directories,
            snapshot_rows,
            source,
            worker,
            worker_directories,
        }
    }

    #[cfg(unix)]
    pub(super) fn manifest_fixture(control: &[u8]) -> (tempfile::TempDir, Seed) {
        let owned = tempfile::tempdir().expect("manifest fixture");
        let parent = fs::canonicalize(owned.path()).expect("canonical fixture");
        let root = parent.join("cache");
        DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .expect("private cache");
        let snapshot = root.join("snapshot");
        fs::create_dir_all(&snapshot).expect("snapshot");
        fs::write(snapshot.join("artifact"), b"payload").expect("retained artifact");
        fs::write(snapshot.join("rti-seed-manifest.json"), control).expect("manifest control");
        let workspace = parent.join("workspace");
        fs::create_dir_all(&workspace).expect("workspace");
        (
            owned,
            Seed {
                immutable_roots: Vec::new(),
                root,
                snapshot,
                workspace,
            },
        )
    }

    #[cfg(unix)]
    pub(super) fn snapshot_fixture(bytes: &[u8]) -> PersistentFixture {
        let fixture = persistent_fixture(bytes);
        let paths = [
            "debug/.fingerprint/dependency-000000000000abcd/lib-dependency",
            "debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json",
            "debug/deps/dependency-000000000000abcd.d",
            PERSISTENT_ARTIFACT,
        ];
        let mut files = Vec::new();
        for relative in paths {
            let destination = fixture.seed.snapshot.join(relative);
            fs::create_dir_all(destination.parent().expect("artifact parent"))
                .expect("snapshot parents");
            fs::copy(fixture.donor.join(relative), &destination).expect("snapshot artifact");
            files.push((
                PathBuf::from(relative),
                fs::metadata(destination).expect("artifact size").len(),
            ));
        }
        let tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
        fs::write(fixture.seed.snapshot.join("CACHEDIR.TAG"), tag).expect("snapshot tag");
        files.push((
            PathBuf::from("CACHEDIR.TAG"),
            u64::try_from(tag.len()).expect("tag size"),
        ));
        files.sort_unstable();
        fs::write(
            fixture.seed.snapshot.join("rti-seed-manifest.json"),
            serde_json::to_vec(&files).expect("manifest fixture"),
        )
        .expect("snapshot manifest");
        fixture
    }

    #[cfg(unix)]
    pub(super) fn reaped_fixture(bytes: &[u8]) -> PersistentFixture {
        let fixture = snapshot_fixture(bytes);
        fs::remove_file(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("reaped payload");
        fixture
    }

    #[cfg(unix)]
    pub(super) fn foreign_fixture(bytes: &[u8]) -> PersistentFixture {
        let fixture = snapshot_fixture(bytes);
        fs::write(&fixture.worker, b"foreign target").expect("foreign target");
        let mut configured = fixture;
        let parent = configured
            .input_directories
            .iter_mut()
            .find(|entry| entry.0 == configured.seed.workspace)
            .expect("worker parent frame");
        parent.1.push((OsString::from("worker"), 0o100_000));
        parent.1.sort_unstable();
        configured
    }

    #[cfg(unix)]
    pub(super) fn locked_fixture(bytes: &[u8]) -> (PersistentFixture, fs::File) {
        let mut fixture = snapshot_fixture(bytes);
        let mut held = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(fixture.cache.join("publication.lock"))
            .expect("publication lock");
        io::Write::write_all(&mut held, b"held publication").expect("lock marker");
        held.try_lock().expect("held lock");
        let path = fixture.cache.join("publication.lock");
        let metadata = fs::symlink_metadata(&path).expect("lock input metadata");
        fixture.input_files.push((
            path,
            b"held publication".to_vec(),
            [
                i128::from(metadata.dev()),
                i128::from(metadata.ino()),
                i128::from(metadata.mode()),
                i128::from(metadata.len()),
                i128::from(metadata.mtime()),
                i128::from(metadata.mtime_nsec()),
            ],
        ));
        (fixture, held)
    }
}
#[cfg(test)]
#[expect(
    clippy::inline_modules,
    clippy::expect_used,
    reason = "property leaves match exact private API contract prefixes"
)]
mod proptests {
    #[cfg(unix)]
    mod reuse_dependencies {

        use crate::build_cache::reuse_dependencies;
        use crate::build_cache::tests::{persistent_fixture, snapshot_fixture};
        use crate::failure::FailureClass;
        use crate::model::task::{Capture, FailedExit, Observation};
        use crate::process::Cancellation;
        use crate::process::{ChildResult, Completion, StdoutCapture};
        use core::cell::Cell;
        use core::num::NonZeroU8;
        use core::ops::Range;
        use proptest::prelude::*;
        use std::ffi::OsString;
        use std::os::unix::fs::MetadataExt as _;
        use std::path::PathBuf;
        use std::{fs, io};
        const CASE_0: Range<u8> = u8::MIN..1;
        const CASE_1: Range<u8> = 1..2;
        const CASE_2: Range<u8> = 2..3;
        const CASE_3: Range<u8> = 3..4;
        const CASE_4: Range<u8> = 4..5;
        proptest! {
                            #![proptest_config(ProptestConfig::with_cases(5))]
                            #[test]
                            fn preserves_successful_cold_work_publication(_case in CASE_0) {
                let fixture = persistent_fixture(b"dependency");
                let cancellation = Cancellation::new();
                let mut input_directories = fixture.input_directories.clone();
                input_directories.first_mut().expect("invocation parent").1.push((OsString::from("worker"), 0o040_000));
                input_directories.first_mut().expect("invocation parent").1.sort_unstable();
                let expected_cache_entries = vec![OsString::from("publication.lock"), fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string()];
                let work_called = Cell::new(false);

                let result = reuse_dependencies(Some(&fixture.seed), &fixture.worker, &cancellation, |prepared| {
                work_called.set(true);
                prepared.expect("eligible preparation or disabled cache");
                assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("cold target before work").kind(), io::ErrorKind::NotFound);
                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                fs::create_dir_all(path.parent().expect("worker parent")).expect("owned work directories");
                fs::write(path, bytes).expect("owned work bytes");
                }
                Ok::<_, (&str, FailureClass)>("completed work")
                });

                assert_eq!(result, Ok("completed work"));
                assert!(work_called.get());

                            for input in &fixture.input_files {
        let path = &input.0;
        let bytes = &input.1;
        let identity = &input.2;

                                let metadata = fs::symlink_metadata(path).expect("input metadata");
                                assert!(metadata.is_file());
                                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                                assert_eq!(&[i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec())], identity);
                            }
                            for directory in &input_directories {
        let path = &directory.0;
        let expected = &directory.1;

                                let mut entries = fs::read_dir(path).expect("input directory")
                                    .map(|entry_result| {
                                        let entry = entry_result.expect("input entry");
                                        (entry.file_name(), fs::symlink_metadata(entry.path())
                                            .expect("input entry metadata").mode() & 0o170_000)
                                    }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                assert_eq!(&entries, expected);
                            }

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                                    assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
                                }
                                for worker_directory in &fixture.worker_directories {
        let relative = &worker_directory.0;
        let expected = &worker_directory.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("worker directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("worker entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("worker entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }

                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache directory")
                                .map(|entry_result| entry_result.expect("cache entry").file_name())
                                .collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                    let mut expected_sorted = expected_cache_entries;
                    expected_sorted.sort_unstable();
                    assert_eq!(cache_entries, expected_sorted);

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.seed.snapshot.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("snapshot kind").is_file());
                                    assert_eq!(&fs::read(path).expect("snapshot bytes"), bytes);
                                }
                                for snapshot_directory in &fixture.snapshot_directories {
        let relative = &snapshot_directory.0;
        let expected = &snapshot_directory.1;

                                    let path = fixture.seed.snapshot.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("snapshot directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("snapshot directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("snapshot entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("snapshot entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }
                                let path = fixture.seed.snapshot.join("rti-seed-manifest.json");
                                assert!(fs::symlink_metadata(&path).expect("manifest kind").is_file());
                                let mut rows: Vec<(PathBuf, u64)> =
                                    serde_json::from_slice(&fs::read(path).expect("manifest bytes")).expect("manifest rows");
                                rows.sort_unstable();
                                assert_eq!(rows, fixture.snapshot_rows);


                assert!(fs::symlink_metadata(fixture.cache.join("publication.lock")).expect("lock kind").is_file());
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"), b"");

                            }
                        }
        proptest! {
                            #![proptest_config(ProptestConfig::with_cases(5))]
                            #[test]
                            fn preserves_successful_warm_work_publication(_case in CASE_1) {
                let fixture = snapshot_fixture(b"dependency");
                fs::write(fixture.cache.join("publication.lock"), b"").expect("arranged warm lock");
                let cancellation = Cancellation::new();
                let mut input_directories = fixture.input_directories.clone();
                input_directories.first_mut().expect("invocation parent").1.push((OsString::from("worker"), 0o040_000));
                input_directories.first_mut().expect("invocation parent").1.sort_unstable();
                let expected_cache_entries = vec![OsString::from("publication.lock"), fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string()];
                let work_called = Cell::new(false);

                let result = reuse_dependencies(Some(&fixture.seed), &fixture.worker, &cancellation, |prepared| {
                work_called.set(true);
                prepared.expect("eligible preparation or disabled cache");
                assert_eq!(fs::read(fixture.worker.join("debug/deps/libdependency-000000000000abcd.rlib")).expect("prepared before work"), b"dependency");
                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                fs::create_dir_all(path.parent().expect("worker parent")).expect("owned work directories");
                fs::write(path, bytes).expect("owned work bytes");
                }
                Ok::<_, (&str, FailureClass)>("completed work")
                });

                assert_eq!(result, Ok("completed work"));
                assert!(work_called.get());

                            for input in &fixture.input_files {
        let path = &input.0;
        let bytes = &input.1;
        let identity = &input.2;

                                let metadata = fs::symlink_metadata(path).expect("input metadata");
                                assert!(metadata.is_file());
                                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                                assert_eq!(&[i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec())], identity);
                            }
                            for directory in &input_directories {
        let path = &directory.0;
        let expected = &directory.1;

                                let mut entries = fs::read_dir(path).expect("input directory")
                                    .map(|entry_result| {
                                        let entry = entry_result.expect("input entry");
                                        (entry.file_name(), fs::symlink_metadata(entry.path())
                                            .expect("input entry metadata").mode() & 0o170_000)
                                    }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                assert_eq!(&entries, expected);
                            }

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                                    assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
                                }
                                for worker_directory in &fixture.worker_directories {
        let relative = &worker_directory.0;
        let expected = &worker_directory.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("worker directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("worker entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("worker entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }

                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache directory")
                                .map(|entry_result| entry_result.expect("cache entry").file_name())
                                .collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                    let mut expected_sorted = expected_cache_entries;
                    expected_sorted.sort_unstable();
                    assert_eq!(cache_entries, expected_sorted);

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.seed.snapshot.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("snapshot kind").is_file());
                                    assert_eq!(&fs::read(path).expect("snapshot bytes"), bytes);
                                }
                                for snapshot_directory in &fixture.snapshot_directories {
        let relative = &snapshot_directory.0;
        let expected = &snapshot_directory.1;

                                    let path = fixture.seed.snapshot.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("snapshot directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("snapshot directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("snapshot entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("snapshot entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }
                                let path = fixture.seed.snapshot.join("rti-seed-manifest.json");
                                assert!(fs::symlink_metadata(&path).expect("manifest kind").is_file());
                                let mut rows: Vec<(PathBuf, u64)> =
                                    serde_json::from_slice(&fs::read(path).expect("manifest bytes")).expect("manifest rows");
                                rows.sort_unstable();
                                assert_eq!(rows, fixture.snapshot_rows);


                assert!(fs::symlink_metadata(fixture.cache.join("publication.lock")).expect("lock kind").is_file());
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"), b"");

                            }
                        }
        proptest! {
                            #![proptest_config(ProptestConfig::with_cases(5))]
                            #[test]
                            fn preserves_work_refusal_without_publication(_case in CASE_2) {
                let fixture = persistent_fixture(b"dependency");
                let cancellation = Cancellation::new();
                let mut input_directories = fixture.input_directories.clone();
                input_directories.first_mut().expect("invocation parent").1.push((OsString::from("worker"), 0o040_000));
                input_directories.first_mut().expect("invocation parent").1.sort_unstable();
                let expected_cache_entries = vec![OsString::from("publication.lock")];
                let work_called = Cell::new(false);

                let result = reuse_dependencies(Some(&fixture.seed), &fixture.worker, &cancellation, |prepared| {
                work_called.set(true);
                prepared.expect("eligible preparation or disabled cache");
                assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("cold target before work").kind(), io::ErrorKind::NotFound);
                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                fs::create_dir_all(path.parent().expect("worker parent")).expect("owned work directories");
                fs::write(path, bytes).expect("owned work bytes");
                }
                Err::<&str, _>(("selected source refused", FailureClass::Discovery))
                });

                assert_eq!(result, Err(("selected source refused", FailureClass::Discovery)));
                assert!(work_called.get());

                            for input in &fixture.input_files {
        let path = &input.0;
        let bytes = &input.1;
        let identity = &input.2;

                                let metadata = fs::symlink_metadata(path).expect("input metadata");
                                assert!(metadata.is_file());
                                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                                assert_eq!(&[i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec())], identity);
                            }
                            for directory in &input_directories {
        let path = &directory.0;
        let expected = &directory.1;

                                let mut entries = fs::read_dir(path).expect("input directory")
                                    .map(|entry_result| {
                                        let entry = entry_result.expect("input entry");
                                        (entry.file_name(), fs::symlink_metadata(entry.path())
                                            .expect("input entry metadata").mode() & 0o170_000)
                                    }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                assert_eq!(&entries, expected);
                            }

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                                    assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
                                }
                                for worker_directory in &fixture.worker_directories {
        let relative = &worker_directory.0;
        let expected = &worker_directory.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("worker directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("worker entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("worker entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }

                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache directory")
                                .map(|entry_result| entry_result.expect("cache entry").file_name())
                                .collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                    let mut expected_sorted = expected_cache_entries;
                    expected_sorted.sort_unstable();
                    assert_eq!(cache_entries, expected_sorted);

                                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot)
                                    .expect_err("no publication").kind(), io::ErrorKind::NotFound);


                assert!(fs::symlink_metadata(fixture.cache.join("publication.lock")).expect("lock kind").is_file());
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"), b"");

                            }
                        }
        proptest! {
                            #![proptest_config(ProptestConfig::with_cases(5))]
                            #[test]
                            fn preserves_cancellation_before_warm_work(_case in CASE_3) {
                let fixture = snapshot_fixture(b"dependency");
                fs::write(fixture.cache.join("publication.lock"), b"").expect("arranged warm lock");
                let cancellation = Cancellation::new();
                cancellation.interrupt();
                let input_directories = fixture.input_directories.clone();
                let expected_cache_entries = vec![OsString::from("publication.lock"), fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string()];
                let work_called = Cell::new(false);

                let result = reuse_dependencies(Some(&fixture.seed), &fixture.worker, &cancellation, |prepared| {
                work_called.set(true);
                prepared.expect("eligible preparation or disabled cache");
                assert!(cancellation.requested());
                Err::<&str, _>(("interrupted before work", FailureClass::Tooling))
                });

                assert_eq!(result, Err(("interrupted before work", FailureClass::Tooling)));
                assert!(work_called.get());

                            for input in &fixture.input_files {
        let path = &input.0;
        let bytes = &input.1;
        let identity = &input.2;

                                let metadata = fs::symlink_metadata(path).expect("input metadata");
                                assert!(metadata.is_file());
                                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                                assert_eq!(&[i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec())], identity);
                            }
                            for directory in &input_directories {
        let path = &directory.0;
        let expected = &directory.1;

                                let mut entries = fs::read_dir(path).expect("input directory")
                                    .map(|entry_result| {
                                        let entry = entry_result.expect("input entry");
                                        (entry.file_name(), fs::symlink_metadata(entry.path())
                                            .expect("input entry metadata").mode() & 0o170_000)
                                    }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                assert_eq!(&entries, expected);
                            }

                                assert_eq!(fs::symlink_metadata(&fixture.worker)
                                    .expect_err("no work target").kind(), io::ErrorKind::NotFound);

                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache directory")
                                .map(|entry_result| entry_result.expect("cache entry").file_name())
                                .collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                    let mut expected_sorted = expected_cache_entries;
                    expected_sorted.sort_unstable();
                    assert_eq!(cache_entries, expected_sorted);

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.seed.snapshot.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("snapshot kind").is_file());
                                    assert_eq!(&fs::read(path).expect("snapshot bytes"), bytes);
                                }
                                for snapshot_directory in &fixture.snapshot_directories {
        let relative = &snapshot_directory.0;
        let expected = &snapshot_directory.1;

                                    let path = fixture.seed.snapshot.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("snapshot directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("snapshot directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("snapshot entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("snapshot entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }
                                let path = fixture.seed.snapshot.join("rti-seed-manifest.json");
                                assert!(fs::symlink_metadata(&path).expect("manifest kind").is_file());
                                let mut rows: Vec<(PathBuf, u64)> =
                                    serde_json::from_slice(&fs::read(path).expect("manifest bytes")).expect("manifest rows");
                                rows.sort_unstable();
                                assert_eq!(rows, fixture.snapshot_rows);


                assert!(fs::symlink_metadata(fixture.cache.join("publication.lock")).expect("lock kind").is_file());
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"), b"");

                            }
                        }
        proptest! {
                            #![proptest_config(ProptestConfig::with_cases(5))]
                            #[test]
                            fn preserves_cancellation_after_cold_work(_case in CASE_4) {
                let fixture = persistent_fixture(b"dependency");
                let cancellation = Cancellation::new();
                let mut input_directories = fixture.input_directories.clone();
                input_directories.first_mut().expect("invocation parent").1.push((OsString::from("worker"), 0o040_000));
                input_directories.first_mut().expect("invocation parent").1.sort_unstable();
                let expected_cache_entries = vec![OsString::from("publication.lock")];
                let work_called = Cell::new(false);

                let result = reuse_dependencies(Some(&fixture.seed), &fixture.worker, &cancellation, |prepared| {
                work_called.set(true);
                prepared.expect("eligible preparation or disabled cache");
                assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("cold target before work").kind(), io::ErrorKind::NotFound);
                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                fs::create_dir_all(path.parent().expect("worker parent")).expect("owned work directories");
                fs::write(path, bytes).expect("owned work bytes");
                }
                cancellation.interrupt();
                Ok::<_, (&str, FailureClass)>("completed work")
                });

                assert_eq!(result, Ok("completed work"));
                assert!(work_called.get());

                            for input in &fixture.input_files {
        let path = &input.0;
        let bytes = &input.1;
        let identity = &input.2;

                                let metadata = fs::symlink_metadata(path).expect("input metadata");
                                assert!(metadata.is_file());
                                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                                assert_eq!(&[i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec())], identity);
                            }
                            for directory in &input_directories {
        let path = &directory.0;
        let expected = &directory.1;

                                let mut entries = fs::read_dir(path).expect("input directory")
                                    .map(|entry_result| {
                                        let entry = entry_result.expect("input entry");
                                        (entry.file_name(), fs::symlink_metadata(entry.path())
                                            .expect("input entry metadata").mode() & 0o170_000)
                                    }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                assert_eq!(&entries, expected);
                            }

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                                    assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
                                }
                                for worker_directory in &fixture.worker_directories {
        let relative = &worker_directory.0;
        let expected = &worker_directory.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("worker directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("worker entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("worker entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }

                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache directory")
                                .map(|entry_result| entry_result.expect("cache entry").file_name())
                                .collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                    let mut expected_sorted = expected_cache_entries;
                    expected_sorted.sort_unstable();
                    assert_eq!(cache_entries, expected_sorted);

                                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot)
                                    .expect_err("no publication").kind(), io::ErrorKind::NotFound);


                assert!(fs::symlink_metadata(fixture.cache.join("publication.lock")).expect("lock kind").is_file());
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"), b"");

                            }
                        }
        proptest! {
                            #![proptest_config(ProptestConfig::with_cases(1))]
                            #[test]
                            fn preserves_forwards_preparation_refusal_without_replacing_the_work_error(_case in CASE_0) {
                let fixture = persistent_fixture(b"dependency");
                fs::create_dir_all(&fixture.worker).expect("occupied target");
                let cancellation = Cancellation::new();
                let mut input_directories = fixture.input_directories.clone();
                input_directories.first_mut().expect("invocation parent").1.push((OsString::from("worker"), 0o040_000));
                input_directories.first_mut().expect("invocation parent").1.sort_unstable();
                let expected_cache_entries: Vec<OsString> = Vec::new();
                let work_called = Cell::new(false);

                let result = reuse_dependencies(Some(&fixture.seed), &fixture.worker, &cancellation, |prepared| {
                work_called.set(true);
                let source = prepared.expect_err("occupied preparation");
                assert_eq!(source.kind(), io::ErrorKind::AlreadyExists);
                assert_eq!(source.to_string(), "cache target must be fresh");

                Err::<&str, _>(("refused occupied target", FailureClass::Tooling))
                });

                assert_eq!(result, Err(("refused occupied target", FailureClass::Tooling)));
                assert!(work_called.get());

                            for input in &fixture.input_files {
        let path = &input.0;
        let bytes = &input.1;
        let identity = &input.2;

                                let metadata = fs::symlink_metadata(path).expect("input metadata");
                                assert!(metadata.is_file());
                                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                                assert_eq!(&[i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec())], identity);
                            }
                            for directory in &input_directories {
        let path = &directory.0;
        let expected = &directory.1;

                                let mut entries = fs::read_dir(path).expect("input directory")
                                    .map(|entry_result| {
                                        let entry = entry_result.expect("input entry");
                                        (entry.file_name(), fs::symlink_metadata(entry.path())
                                            .expect("input entry metadata").mode() & 0o170_000)
                                    }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                assert_eq!(&entries, expected);
                            }

                                assert!(fs::symlink_metadata(&fixture.worker).expect("occupied target kind").is_dir());
                assert_eq!(fs::read_dir(&fixture.worker).expect("occupied entries").count(), 0);

                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache directory")
                                .map(|entry_result| entry_result.expect("cache entry").file_name())
                                .collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                    let mut expected_sorted = expected_cache_entries;
                    expected_sorted.sort_unstable();
                    assert_eq!(cache_entries, expected_sorted);

                                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot)
                                    .expect_err("no publication").kind(), io::ErrorKind::NotFound);


                assert_eq!(fs::symlink_metadata(fixture.cache.join("publication.lock")).expect_err("no publication lock").kind(), io::ErrorKind::NotFound);

                            }
                        }
        proptest! {
                            #![proptest_config(ProptestConfig::with_cases(1))]
                            #[test]
                            fn preserves_permits_the_caller_to_ignore_preparation_refusal(_case in CASE_0) {
                let fixture = persistent_fixture(b"dependency");
                fs::create_dir_all(&fixture.worker).expect("occupied target");
                let cancellation = Cancellation::new();
                let mut input_directories = fixture.input_directories.clone();
                input_directories.first_mut().expect("invocation parent").1.push((OsString::from("worker"), 0o040_000));
                input_directories.first_mut().expect("invocation parent").1.sort_unstable();
                let expected_cache_entries = vec![OsString::from("publication.lock"), fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string()];
                let work_called = Cell::new(false);

                let result = reuse_dependencies(Some(&fixture.seed), &fixture.worker, &cancellation, |prepared| {
                work_called.set(true);
                let source = prepared.expect_err("occupied preparation");
                assert_eq!(source.kind(), io::ErrorKind::AlreadyExists);
                assert_eq!(source.to_string(), "cache target must be fresh");
                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                fs::create_dir_all(path.parent().expect("worker parent")).expect("owned work directories");
                fs::write(path, bytes).expect("owned work bytes");
                }
                Ok::<_, (&str, FailureClass)>("completed work")
                });

                assert_eq!(result, Ok("completed work"));
                assert!(work_called.get());

                            for input in &fixture.input_files {
        let path = &input.0;
        let bytes = &input.1;
        let identity = &input.2;

                                let metadata = fs::symlink_metadata(path).expect("input metadata");
                                assert!(metadata.is_file());
                                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                                assert_eq!(&[i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec())], identity);
                            }
                            for directory in &input_directories {
        let path = &directory.0;
        let expected = &directory.1;

                                let mut entries = fs::read_dir(path).expect("input directory")
                                    .map(|entry_result| {
                                        let entry = entry_result.expect("input entry");
                                        (entry.file_name(), fs::symlink_metadata(entry.path())
                                            .expect("input entry metadata").mode() & 0o170_000)
                                    }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                assert_eq!(&entries, expected);
                            }

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                                    assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
                                }
                                for worker_directory in &fixture.worker_directories {
        let relative = &worker_directory.0;
        let expected = &worker_directory.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("worker directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("worker entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("worker entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }

                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache directory")
                                .map(|entry_result| entry_result.expect("cache entry").file_name())
                                .collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                    let mut expected_sorted = expected_cache_entries;
                    expected_sorted.sort_unstable();
                    assert_eq!(cache_entries, expected_sorted);

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.seed.snapshot.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("snapshot kind").is_file());
                                    assert_eq!(&fs::read(path).expect("snapshot bytes"), bytes);
                                }
                                for snapshot_directory in &fixture.snapshot_directories {
        let relative = &snapshot_directory.0;
        let expected = &snapshot_directory.1;

                                    let path = fixture.seed.snapshot.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("snapshot directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("snapshot directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("snapshot entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("snapshot entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }
                                let path = fixture.seed.snapshot.join("rti-seed-manifest.json");
                                assert!(fs::symlink_metadata(&path).expect("manifest kind").is_file());
                                let mut rows: Vec<(PathBuf, u64)> =
                                    serde_json::from_slice(&fs::read(path).expect("manifest bytes")).expect("manifest rows");
                                rows.sort_unstable();
                                assert_eq!(rows, fixture.snapshot_rows);


                assert!(fs::symlink_metadata(fixture.cache.join("publication.lock")).expect("lock kind").is_file());
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"), b"");

                            }
                        }
        proptest! {
                            #![proptest_config(ProptestConfig::with_cases(1))]
                            #[test]
                            fn preserves_executes_without_a_seed_without_publishing_dependencies(_case in CASE_0) {
                let fixture = persistent_fixture(b"dependency");
                let cancellation = Cancellation::new();
                let mut input_directories = fixture.input_directories.clone();
                input_directories.first_mut().expect("invocation parent").1.push((OsString::from("worker"), 0o040_000));
                input_directories.first_mut().expect("invocation parent").1.sort_unstable();
                let expected_cache_entries: Vec<OsString> = Vec::new();
                let work_called = Cell::new(false);

                let result = reuse_dependencies(None, &fixture.worker, &cancellation, |prepared| {
                work_called.set(true);
                prepared.expect("eligible preparation or disabled cache");
                assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("cold target before work").kind(), io::ErrorKind::NotFound);
                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                fs::create_dir_all(path.parent().expect("worker parent")).expect("owned work directories");
                fs::write(path, bytes).expect("owned work bytes");
                }
                Ok::<_, (&str, FailureClass)>("completed work")
                });

                assert_eq!(result, Ok("completed work"));
                assert!(work_called.get());

                            for input in &fixture.input_files {
        let path = &input.0;
        let bytes = &input.1;
        let identity = &input.2;

                                let metadata = fs::symlink_metadata(path).expect("input metadata");
                                assert!(metadata.is_file());
                                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                                assert_eq!(&[i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec())], identity);
                            }
                            for directory in &input_directories {
        let path = &directory.0;
        let expected = &directory.1;

                                let mut entries = fs::read_dir(path).expect("input directory")
                                    .map(|entry_result| {
                                        let entry = entry_result.expect("input entry");
                                        (entry.file_name(), fs::symlink_metadata(entry.path())
                                            .expect("input entry metadata").mode() & 0o170_000)
                                    }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                assert_eq!(&entries, expected);
                            }

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                                    assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
                                }
                                for worker_directory in &fixture.worker_directories {
        let relative = &worker_directory.0;
        let expected = &worker_directory.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("worker directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("worker entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("worker entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }

                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache directory")
                                .map(|entry_result| entry_result.expect("cache entry").file_name())
                                .collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                    let mut expected_sorted = expected_cache_entries;
                    expected_sorted.sort_unstable();
                    assert_eq!(cache_entries, expected_sorted);

                                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot)
                                    .expect_err("no publication").kind(), io::ErrorKind::NotFound);


                            }
                        }

        proptest! {
                            #![proptest_config(ProptestConfig::with_cases(3))]
                            #[test]
                            fn preserves_each_opaque_work_refusal((stdout, total, stderr, completion) in prop::sample::select(vec![
                                ("not inventory", 13, "", Completion::Succeeded),
                                ("", 0, "runner failed", Completion::Failed { exit: FailedExit::Code { code: NonZeroU8::MIN } }),
                                ("prefix", u64::try_from(StdoutCapture::Structured.limit().checked_add(1).expect("capture bound successor")).expect("capture bound"), "", Completion::Succeeded),
                            ])) {
                                let failure = ChildResult {
                                    completion,
                                    observation: Observation::captured(
                                        Capture::new(stdout, total).expect("arranged stdout"),
                                        Capture::new(stderr, u64::try_from(stderr.len()).expect("stderr bytes")).expect("arranged stderr"),
                                    ),
                                };
                let fixture = persistent_fixture(b"dependency");
                let cancellation = Cancellation::new();
                let mut input_directories = fixture.input_directories.clone();
                input_directories.first_mut().expect("invocation parent").1.push((OsString::from("worker"), 0o040_000));
                input_directories.first_mut().expect("invocation parent").1.sort_unstable();
                let expected_cache_entries = vec![OsString::from("publication.lock")];
                let work_called = Cell::new(false);

                let result = reuse_dependencies(Some(&fixture.seed), &fixture.worker, &cancellation, |prepared| {
                work_called.set(true);
                prepared.expect("eligible preparation or disabled cache");
                assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("cold target before work").kind(), io::ErrorKind::NotFound);
                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                let path = fixture.worker.join(relative);
                fs::create_dir_all(path.parent().expect("worker parent")).expect("owned work directories");
                fs::write(path, bytes).expect("owned work bytes");
                }
                Err::<&str, _>(failure.clone())
                });

                assert_eq!(result, Err(failure));
                assert!(work_called.get());

                            for input in &fixture.input_files {
        let path = &input.0;
        let bytes = &input.1;
        let identity = &input.2;

                                let metadata = fs::symlink_metadata(path).expect("input metadata");
                                assert!(metadata.is_file());
                                assert_eq!(&fs::read(path).expect("input bytes"), bytes);
                                assert_eq!(&[i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec())], identity);
                            }
                            for directory in &input_directories {
        let path = &directory.0;
        let expected = &directory.1;

                                let mut entries = fs::read_dir(path).expect("input directory")
                                    .map(|entry_result| {
                                        let entry = entry_result.expect("input entry");
                                        (entry.file_name(), fs::symlink_metadata(entry.path())
                                            .expect("input entry metadata").mode() & 0o170_000)
                                    }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                assert_eq!(&entries, expected);
                            }

                                for artifact in &fixture.artifact_files {
        let relative = &artifact.0;
        let bytes = &artifact.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker kind").is_file());
                                    assert_eq!(&fs::read(path).expect("worker bytes"), bytes);
                                }
                                for worker_directory in &fixture.worker_directories {
        let relative = &worker_directory.0;
        let expected = &worker_directory.1;

                                    let path = fixture.worker.join(relative);
                                    assert!(fs::symlink_metadata(&path).expect("worker directory kind").is_dir());
                                    let mut entries = fs::read_dir(path).expect("worker directory")
                                        .map(|entry_result| {
                                            let entry = entry_result.expect("worker entry");
                                            (entry.file_name(), fs::symlink_metadata(entry.path())
                                                .expect("worker entry kind").mode() & 0o170_000)
                                        }).collect::<Vec<_>>();
                                    entries.sort_unstable();
                                    assert_eq!(&entries, expected);
                                }

                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache directory")
                                .map(|entry_result| entry_result.expect("cache entry").file_name())
                                .collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                    let mut expected_sorted = expected_cache_entries;
                    expected_sorted.sort_unstable();
                    assert_eq!(cache_entries, expected_sorted);

                                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot)
                                    .expect_err("no publication").kind(), io::ErrorKind::NotFound);


                assert!(fs::symlink_metadata(fixture.cache.join("publication.lock")).expect("lock kind").is_file());
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("lock bytes"), b"");

                            }
                        }
    }
    mod seed {

        mod for_coverage {
            use super::super::super::tests::coverage_fixture;
            use crate::model::repository::ToolName;
            use proptest::prelude::*;
            proptest! {
                #[test]
                fn separates_every_exact_nightly_build(build in "[a-z]{1,16}") {
                    let fixture = coverage_fixture(&build, None, "nightly-pinned", false);

                    let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                    assert_eq!(actual.snapshot, fixture.expected_snapshot);
                    assert_eq!(actual.root, fixture.seed.root);
                    assert_eq!(actual.workspace, fixture.seed.workspace);
                    assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
                }
                #[test]
                fn separates_each_other_toolchain(build in "[a-z]{1,16}") {
                    let fixture = coverage_fixture(&build, None, "other-nightly", false);

                    let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                    assert_eq!(actual.snapshot, fixture.expected_snapshot);
                    assert_eq!(actual.root, fixture.seed.root);
                    assert_eq!(actual.workspace, fixture.seed.workspace);
                    assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
                }
                #[test]
                fn retains_each_same_instrumentation_key(build in "[a-z]{1,16}") {
                    let fixture = coverage_fixture(&build, None, "nightly-pinned", false);

                    let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                    assert_eq!(actual.snapshot, fixture.expected_snapshot);
                    assert_eq!(actual.root, fixture.seed.root);
                    assert_eq!(actual.workspace, fixture.seed.workspace);
                    assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
                }
                #[test]
                fn separates_each_exact_nightly_rustc(build in "[a-z]{1,16}") {
                    let fixture = coverage_fixture(&build, Some(ToolName::RustcBranchCoverage), "nightly-pinned", false);

                    let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                    assert_eq!(actual.snapshot, fixture.expected_snapshot);
                    assert_eq!(actual.root, fixture.seed.root);
                    assert_eq!(actual.workspace, fixture.seed.workspace);
                    assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
                }
                #[test]
                fn separates_each_exact_nightly_cargo(build in "[a-z]{1,16}") {
                    let fixture = coverage_fixture(&build, Some(ToolName::CargoBranchCoverage), "nightly-pinned", false);

                    let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                    assert_eq!(actual.snapshot, fixture.expected_snapshot);
                    assert_eq!(actual.root, fixture.seed.root);
                    assert_eq!(actual.workspace, fixture.seed.workspace);
                    assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
                }
                #[test]
                fn separates_each_exact_coverage_driver(build in "[a-z]{1,16}") {
                    let fixture = coverage_fixture(&build, Some(ToolName::CargoLlvmCov), "nightly-pinned", false);

                    let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                    assert_eq!(actual.snapshot, fixture.expected_snapshot);
                    assert_eq!(actual.root, fixture.seed.root);
                    assert_eq!(actual.workspace, fixture.seed.workspace);
                    assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
                }
                #[test]
                fn separates_each_declared_driver_authority(build in "[a-z]{1,16}") {
                    let fixture = coverage_fixture(&build, None, "nightly-pinned", true);

                    let actual = fixture.seed.for_coverage(&fixture.tools, fixture.toolchain);

                    assert_eq!(actual.snapshot, fixture.expected_snapshot);
                    assert_eq!(actual.root, fixture.seed.root);
                    assert_eq!(actual.workspace, fixture.seed.workspace);
                    assert_eq!(actual.immutable_roots, fixture.seed.immutable_roots);
                }
            }
        }

        mod try_new {
            use super::super::super::Seed;
            use super::super::super::tests::{
                CompatibilityFixture, compatibility_fixture, configuration_fixture,
                environment_fixture, lockfile_fixture, rustc_fixture, target_fixture,
                workspace_fixture,
            };
            #[cfg(unix)]
            use super::super::super::tests::{PERSISTENT_ARTIFACT, epoch_fixture};
            use crate::model::repository::{ToolName, ToolProbe, ToolVersions};
            use proptest::prelude::*;
            #[cfg(unix)]
            use std::{fs, io};
            const COMPATIBILITY_ARRANGEMENTS: [(fn() -> CompatibilityFixture, bool); 7] = [
                (workspace_fixture, false),
                (configuration_fixture, false),
                (environment_fixture, false),
                (rustc_fixture, false),
                (target_fixture, false),
                (lockfile_fixture, false),
                (compatibility_fixture, true),
            ];
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(7))]
                #[test]
                fn separates_each_effective_input((arrange, matches) in prop::sample::select(COMPATIBILITY_ARRANGEMENTS.to_vec())) {
                    let fixture = arrange();

                    let actual = Seed::try_new(&fixture.root, &fixture.workspace, &fixture.lock,
                        &fixture.build, &fixture.tools, fixture.inputs, &[]).expect("admission");

                    assert_eq!(actual.snapshot == fixture.expected_snapshot, matches);
                    assert_eq!(actual.workspace, fixture.workspace);
                    assert_eq!(actual.root, fixture.root);
                assert!(fixture.owned.path().is_dir());
                    assert!(actual.immutable_roots.is_empty());
                }
                #[test]
                fn separates_every_captured_cargo_build(build in "[a-z]{1,16}") {
                    let mut fixture = compatibility_fixture();
                    fixture.tools = ToolVersions::from_probes(vec![
                        ToolProbe::parse(ToolName::Cargo, &format!("cargo 1.98.1 (other-{build})")).expect("changed Cargo"),
                        ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (first)").expect("Rustc"),
                    ]).expect("tools");

                    let actual = Seed::try_new(&fixture.root, &fixture.workspace, &fixture.lock,
                        &fixture.build, &fixture.tools, fixture.inputs, &[]).expect("admission");

                    assert_ne!(actual.snapshot, fixture.expected_snapshot);
                    assert_eq!(actual.workspace, fixture.workspace);
                    assert_eq!(actual.root, fixture.root);
                assert!(fixture.owned.path().is_dir());
                    assert!(actual.immutable_roots.is_empty());
                }
            }
            #[cfg(unix)]
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn refuses_every_valid_legacy_epoch_payload(bytes in prop::collection::vec(any::<u8>(), 0..40)) {
                    let fixture = epoch_fixture(&bytes);

                    let actual = Seed::try_new(&fixture.root, &fixture.workspace, &fixture.lock,
                        &fixture.build, &fixture.tools, fixture.inputs,
                        &[fixture.source.path().to_path_buf()]).expect("current admission");

                    assert_ne!(actual.snapshot, fixture.legacy.snapshot);
                    assert_eq!(actual.snapshot, fixture.current.snapshot);
                    assert_eq!(fs::symlink_metadata(&actual.snapshot).expect_err("current snapshot absent").kind(),
                        io::ErrorKind::NotFound);
                    assert_eq!(fs::read(fixture.legacy.snapshot.join(PERSISTENT_ARTIFACT)).expect("legacy retained"), bytes);
                    assert!(fixture.owned.path().is_dir());
                }
            }
        }
        #[cfg(unix)]
        mod publish {
            use super::super::super::tests::{
                PERSISTENT_ARTIFACT, candidate_retention, locked_fixture, persistent_fixture,
                prior_snapshots, reaped_fixture, snapshot_fixture,
            };
            use proptest::prelude::*;
            use std::ffi::OsString;
            use std::os::unix::fs::MetadataExt as _;
            use std::path::PathBuf;
            use std::{fs, io};

            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn publishes_independent_bytes_without_replacing_complete_snapshots(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = persistent_fixture(bytes);
                    let source = fixture.source.path().join("lib.rs");
                    let owned = fixture.owned.path().to_path_buf();


                    let result = fixture.seed.publish(&fixture.donor);

                    result.expect("publication");
                    assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("published payload"), bytes);
                    assert!(fixture.seed.snapshot.join("rti-seed-manifest.json").is_file());
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                    assert_eq!(fs::read(source).expect("immutable source retained"), b"pub fn value() -> u8 { 7 }");
                    assert!(owned.is_dir());
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                    (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                }).collect::<Vec<_>>(), fixture.artifact_files);
                let mut manifest_rows: Vec<(PathBuf, u64)> =
                    serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                        .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("snapshot entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (relative.clone(), entries)
                }).collect::<Vec<_>>(), fixture.snapshot_directories);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }
            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn repairs_a_reaped_snapshot_from_the_pristine_donor(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = reaped_fixture(bytes);
                    let source = fixture.source.path().join("lib.rs");
                    let owned = fixture.owned.path().to_path_buf();


                    let result = fixture.seed.publish(&fixture.donor);

                    result.expect("replacement publication");
                    assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("repaired payload"), bytes);
                    assert!(fixture.seed.snapshot.join("rti-seed-manifest.json").is_file());
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                    assert_eq!(fs::read(source).expect("immutable source retained"), b"pub fn value() -> u8 { 7 }");
                    assert!(owned.is_dir());
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                    (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                }).collect::<Vec<_>>(), fixture.artifact_files);
                let mut manifest_rows: Vec<(PathBuf, u64)> =
                    serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                        .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("snapshot entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (relative.clone(), entries)
                }).collect::<Vec<_>>(), fixture.snapshot_directories);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }
            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn preserves_a_complete_snapshot_when_the_worker_was_modified(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let mut fixture = snapshot_fixture(bytes);
                    let source = fixture.source.path().join("lib.rs");
                    let owned = fixture.owned.path().to_path_buf();
                    fs::create_dir_all(fixture.worker.join("debug/deps")).expect("worker directory");
                    fs::write(fixture.worker.join(PERSISTENT_ARTIFACT), b"private write").expect("modified worker");

                                    let parent_frame = fixture.input_directories.iter_mut()
                    .find(|entry| entry.0 == fixture.seed.workspace).expect("worker parent frame");
                parent_frame.1.push((OsString::from("worker"), 0o040_000));
                parent_frame.1.sort_unstable();

                let result = fixture.seed.publish(&fixture.worker);

                    result.expect("complete snapshot retained");
                    assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("pristine snapshot"), bytes);
                    assert_eq!(fs::read(fixture.worker.join(PERSISTENT_ARTIFACT)).expect("worker unchanged"), b"private write");
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                    assert_eq!(fs::read(source).expect("immutable source retained"), b"pub fn value() -> u8 { 7 }");
                    assert!(owned.is_dir());
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                    (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                }).collect::<Vec<_>>(), fixture.artifact_files);
                let mut manifest_rows: Vec<(PathBuf, u64)> =
                    serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                        .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("snapshot entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (relative.clone(), entries)
                }).collect::<Vec<_>>(), fixture.snapshot_directories);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }
            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn refuses_publication_while_the_exclusive_lock_is_held(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let (fixture, _held) = locked_fixture(bytes);
                    let source = fixture.source.path().join("lib.rs");
                    let owned = fixture.owned.path().to_path_buf();


                    let result = fixture.seed.publish(&fixture.donor);

                    let refusal = result.expect_err("exclusive publication lock");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert!(matches!(
                    refusal.get_ref().expect("lock contention cause").downcast_ref::<fs::TryLockError>(),
                    Some(fs::TryLockError::WouldBlock)
                ));
                    assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("snapshot unchanged"), bytes);
                    assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                    assert_eq!(fs::read(source).expect("immutable source retained"), b"pub fn value() -> u8 { 7 }");
                    assert!(owned.is_dir());
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                    (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                }).collect::<Vec<_>>(), fixture.artifact_files);
                let mut manifest_rows: Vec<(PathBuf, u64)> =
                    serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                        .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("snapshot entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (relative.clone(), entries)
                }).collect::<Vec<_>>(), fixture.snapshot_directories);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"held publication".as_slice());
            }
            }

            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn admits_the_eighth_snapshot_beside_seven_retained_snapshots(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = persistent_fixture(bytes);
                    let size = 1;
                    let prior = prior_snapshots(&fixture, 7, size);

                    let prior_identity = prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>();

                let result = fixture.seed.publish(&fixture.donor);

                    result.expect("supported retention");
                    assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("published dependency"), bytes);
                    assert_eq!(prior.iter().map(|path| fs::metadata(path).expect("prior retained").len()).collect::<Vec<_>>(), vec![size; prior.len()]);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                    (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                }).collect::<Vec<_>>(), fixture.artifact_files);
                let mut manifest_rows: Vec<(PathBuf, u64)> =
                    serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                        .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("snapshot entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (relative.clone(), entries)
                }).collect::<Vec<_>>(), fixture.snapshot_directories);
                assert_eq!( prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>(), prior_identity);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)] .into_iter().chain(prior.iter().map(|path| (path.parent().expect("prior parent").file_name().expect("prior name").to_os_string(), 0o040_000))).collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }

            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn refuses_a_ninth_snapshot_without_removing_eight_retained_snapshots(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = persistent_fixture(bytes);
                    let size = 1;
                    let prior = prior_snapshots(&fixture, 8, size);

                    let prior_identity = prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>();

                let result = fixture.seed.publish(&fixture.donor);

                    assert_eq!(result.expect_err("bounded retention").to_string(), "dependency cache publication budget exhausted");
                    assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect_err("snapshot absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(prior.iter().map(|path| fs::metadata(path).expect("prior retained").len()).collect::<Vec<_>>(), vec![size; prior.len()]);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect_err("snapshot absent").kind(), io::ErrorKind::NotFound);
                assert_eq!( prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>(), prior_identity);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(OsString::from("publication.lock"), 0o100_000)] .into_iter().chain(prior.iter().map(|path| (path.parent().expect("prior parent").file_name().expect("prior name").to_os_string(), 0o040_000))).collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }

            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn retains_multiple_snapshots_and_larger_payloads_with_finite_limits(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = persistent_fixture(bytes);
                    let size = 16 * 1024 * 1024;
                    let prior = prior_snapshots(&fixture, 1, size);

                    let prior_identity = prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>();

                let result = fixture.seed.publish(&fixture.donor);

                    result.expect("supported retention");
                    assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("published dependency"), bytes);
                    assert_eq!(prior.iter().map(|path| fs::metadata(path).expect("prior retained").len()).collect::<Vec<_>>(), vec![size; prior.len()]);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                    (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                }).collect::<Vec<_>>(), fixture.artifact_files);
                let mut manifest_rows: Vec<(PathBuf, u64)> =
                    serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                        .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("snapshot entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (relative.clone(), entries)
                }).collect::<Vec<_>>(), fixture.snapshot_directories);
                assert_eq!( prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>(), prior_identity);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)] .into_iter().chain(prior.iter().map(|path| (path.parent().expect("prior parent").file_name().expect("prior name").to_os_string(), 0o040_000))).collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }

            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn admits_exactly_two_gibibytes_of_prior_and_staged_artifacts(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = persistent_fixture(bytes);
                    let limit: u64 = 2 * 1024 * 1024 * 1024;
                let size = limit.checked_sub(candidate_retention(&fixture)).expect("small candidate");
                    let prior = prior_snapshots(&fixture, 1, size);
                    assert_eq!(size.checked_add(candidate_retention(&fixture)).expect("finite retention"), 2 * 1024 * 1024 * 1024);

                    let prior_identity = prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>();

                let result = fixture.seed.publish(&fixture.donor);

                    result.expect("supported retention");
                    assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("published dependency"), bytes);
                    assert_eq!(prior.iter().map(|path| fs::metadata(path).expect("prior retained").len()).collect::<Vec<_>>(), vec![size; prior.len()]);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                    (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                }).collect::<Vec<_>>(), fixture.artifact_files);
                let mut manifest_rows: Vec<(PathBuf, u64)> =
                    serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                        .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("snapshot entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (relative.clone(), entries)
                }).collect::<Vec<_>>(), fixture.snapshot_directories);
                assert_eq!( prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>(), prior_identity);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)] .into_iter().chain(prior.iter().map(|path| (path.parent().expect("prior parent").file_name().expect("prior name").to_os_string(), 0o040_000))).collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }

            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn refuses_the_byte_after_two_gibibytes_without_removing_retained_artifacts(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = persistent_fixture(bytes);
                    let limit: u64 = 2 * 1024 * 1024 * 1024;
                let size = limit.checked_sub(candidate_retention(&fixture)).expect("small candidate").checked_add(1).expect("next byte");
                    let prior = prior_snapshots(&fixture, 1, size);

                    let prior_identity = prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>();

                let result = fixture.seed.publish(&fixture.donor);

                    assert_eq!(result.expect_err("bounded retention").to_string(), "dependency traversal payload bytes exhausted");
                    assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect_err("snapshot absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(prior.iter().map(|path| fs::metadata(path).expect("prior retained").len()).collect::<Vec<_>>(), vec![size; prior.len()]);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect_err("snapshot absent").kind(), io::ErrorKind::NotFound);
                assert_eq!( prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>(), prior_identity);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(OsString::from("publication.lock"), 0o100_000)] .into_iter().chain(prior.iter().map(|path| (path.parent().expect("prior parent").file_name().expect("prior name").to_os_string(), 0o040_000))).collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }
        }
        #[cfg(unix)]
        mod restore {
            use super::super::super::tests::{
                PERSISTENT_ARTIFACT, locked_fixture, snapshot_fixture,
            };
            use proptest::prelude::*;
            use std::ffi::OsString;
            use std::os::unix::fs::MetadataExt as _;
            use std::path::PathBuf;
            use std::{fs, io};
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn restores_every_valid_legacy_snapshot_as_a_positive_control(bytes in prop::collection::vec(any::<u8>(), 0..40)) {
                    let fixture = super::super::super::tests::epoch_fixture(&bytes);
                    let worker = fixture.workspace.join("legacy-worker");

                    fixture.legacy.restore(&worker).expect("legacy snapshot otherwise admissible");

                    assert_eq!(fs::read(worker.join(PERSISTENT_ARTIFACT)).expect("legacy copy"), bytes);
                    assert_eq!(fs::read(fixture.legacy.snapshot.join(PERSISTENT_ARTIFACT)).expect("legacy retained"), bytes);
                    assert!(fixture.source.path().is_dir());
                    assert!(fixture.owned.path().is_dir());
                }
                #[test]
                fn keeps_every_rejected_epoch_payload_cold(bytes in prop::collection::vec(any::<u8>(), 0..40)) {
                    let fixture = super::super::super::tests::epoch_fixture(&bytes);
                    let worker = fixture.workspace.join("current-worker");

                    let refusal = fixture.current.restore(&worker).expect_err("rejected epoch remains cold");

                    assert_eq!(refusal.kind(), io::ErrorKind::NotFound);
                    assert_eq!(fs::symlink_metadata(&worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(fs::read(fixture.legacy.snapshot.join(PERSISTENT_ARTIFACT)).expect("legacy retained"), bytes);
                    assert!(fixture.source.path().is_dir());
                    assert!(fixture.owned.path().is_dir());
                }
            }
            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                            #[test]
                            fn restores_only_complete_snapshots_under_a_shared_lock(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                                let bytes = payload.as_slice();
                                let mut fixture = snapshot_fixture(bytes);
                                let source = fixture.source.path().join("lib.rs");
                                let owned = fixture.owned.path().to_path_buf();


                                                let parent_frame = fixture.input_directories.iter_mut()
                    .find(|entry| entry.0 == fixture.seed.workspace).expect("worker parent frame");
                parent_frame.1.push((OsString::from("worker"), 0o040_000));
                parent_frame.1.sort_unstable();

                let result = fixture.seed.restore(&fixture.worker);

                                result.expect("warm restoration");
                                assert_eq!(fs::read(fixture.worker.join(PERSISTENT_ARTIFACT)).expect("private copy"), bytes);
                                                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                                let path = fixture.worker.join(relative);
                                assert_eq!(fs::symlink_metadata(&path).expect("regular worker artifact").mode() & 0o170_000, 0o100_000);
                                (relative.clone(), fs::read(path).expect("worker artifact bytes"))
                            }).collect::<Vec<_>>(), fixture.artifact_files);
                            assert_eq!(fixture.worker_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                                let path = fixture.worker.join(relative);
                                assert_eq!(fs::symlink_metadata(&path).expect("real worker directory").mode() & 0o170_000, 0o040_000);
                                let mut entries = fs::read_dir(path).expect("worker entries").map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("worker entry");
                                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("worker entry kind").mode() & 0o170_000)
                                }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                (relative.clone(), entries)
                            }).collect::<Vec<_>>(), fixture.worker_directories);
            fs::write(fixture.worker.join(PERSISTENT_ARTIFACT), b"private write").expect("private mutation");
                                assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("pristine snapshot"), bytes);
                                assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                                assert_eq!(fs::read(source).expect("immutable source retained"), b"pub fn value() -> u8 { 7 }");
                                assert!(owned.is_dir());
                            assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                                let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                                (path.clone(), fs::read(path).expect("retained input bytes"), [
                                    i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                                ])
                            }).collect::<Vec<_>>(), fixture.input_files);
                            assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                                assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                                let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                                }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                (path.clone(), entries)
                            }).collect::<Vec<_>>(), fixture.input_directories);
                            assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                            assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                                let path = fixture.seed.snapshot.join(relative);
                                assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                                (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                            }).collect::<Vec<_>>(), fixture.artifact_files);
                            let mut manifest_rows: Vec<(PathBuf, u64)> =
                                serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                                    .expect("manifest rows");
                            manifest_rows.sort_unstable();
                            assert_eq!(manifest_rows, fixture.snapshot_rows);
                            assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                                let path = fixture.seed.snapshot.join(relative);
                                assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                                let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                                }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                (relative.clone(), entries)
                            }).collect::<Vec<_>>(), fixture.snapshot_directories);
                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                                let entry = dir_entry_result.expect("cache entry");
                                (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                            }).collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                            let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)];
                            expected_cache_entries.sort_unstable();
                            assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
                        }
            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn refuses_restoration_while_the_exclusive_lock_is_held(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let (fixture, _held) = locked_fixture(bytes);
                    let source = fixture.source.path().join("lib.rs");
                    let owned = fixture.owned.path().to_path_buf();


                    let result = fixture.seed.restore(&fixture.worker);

                    let refusal = result.expect_err("exclusive restoration lock");
                assert_eq!(refusal.kind(), io::ErrorKind::Other);
                assert!(matches!(
                    refusal.get_ref().expect("lock contention cause").downcast_ref::<fs::TryLockError>(),
                    Some(fs::TryLockError::WouldBlock)
                ));
                    assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("snapshot unchanged"), bytes);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                    assert_eq!(fs::read(source).expect("immutable source retained"), b"pub fn value() -> u8 { 7 }");
                    assert!(owned.is_dir());
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                    (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                }).collect::<Vec<_>>(), fixture.artifact_files);
                let mut manifest_rows: Vec<(PathBuf, u64)> =
                    serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                        .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("snapshot entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (relative.clone(), entries)
                }).collect::<Vec<_>>(), fixture.snapshot_directories);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"held publication".as_slice());
            }
            }
        }
        #[cfg(unix)]
        mod prepare {
            use super::super::super::tests::{
                PERSISTENT_ARTIFACT, candidate_retention, foreign_fixture, persistent_fixture,
                prior_snapshots, reaped_fixture, snapshot_fixture,
            };
            use proptest::prelude::*;
            use std::ffi::OsString;
            use std::os::unix::fs::MetadataExt as _;
            use std::path::{Path, PathBuf};
            use std::{fs, io};

            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn preserves_foreign_targets_and_falls_back_cold_on_invalid_snapshots(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = foreign_fixture(bytes);
                    let source = fixture.source.path().join("lib.rs");
                    let owned = fixture.owned.path().to_path_buf();


                    let result = fixture.seed.prepare(&fixture.worker);

                    let refusal = result.expect_err("fresh target required");
                assert_eq!(refusal.kind(), io::ErrorKind::AlreadyExists);
                assert_eq!(refusal.to_string(), "cache target must be fresh");
                    assert_eq!(fs::read(&fixture.worker).expect("foreign target retained"), b"foreign target");
                    assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("snapshot unchanged"), bytes);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                    assert_eq!(fs::read(source).expect("immutable source retained"), b"pub fn value() -> u8 { 7 }");
                    assert!(owned.is_dir());
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                    (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                }).collect::<Vec<_>>(), fixture.artifact_files);
                let mut manifest_rows: Vec<(PathBuf, u64)> =
                    serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                        .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("snapshot entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (relative.clone(), entries)
                }).collect::<Vec<_>>(), fixture.snapshot_directories);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000)];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
            }
            }
            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn keeps_a_missing_snapshot_as_a_cold_cache_miss(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = persistent_fixture(bytes);
                    let source = fixture.source.path().join("lib.rs");
                    let owned = fixture.owned.path().to_path_buf();


                    let result = fixture.seed.prepare(&fixture.worker);

                    result.expect("cold preparation");
                    assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect_err("snapshot absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                    assert_eq!(fs::read(source).expect("immutable source retained"), b"pub fn value() -> u8 { 7 }");
                    assert!(owned.is_dir());
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect_err("snapshot absent").kind(), io::ErrorKind::NotFound);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(OsString::from("publication.lock"), 0o100_000)];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }
            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn keeps_a_reaped_snapshot_as_a_cold_cache_miss(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = reaped_fixture(bytes);
                    let source = fixture.source.path().join("lib.rs");
                    let owned = fixture.owned.path().to_path_buf();


                    let mut expected_directories = fixture.snapshot_directories.clone();
                expected_directories.get_mut(4).expect("dependency directory").1.retain(|entry| entry.0 != "libdependency-000000000000abcd.rlib");

                let result = fixture.seed.prepare(&fixture.worker);

                    result.expect("reaped preparation is cold");
                    assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                    assert!(!fixture.seed.snapshot.join(PERSISTENT_ARTIFACT).exists());
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                    assert_eq!(fs::read(source).expect("immutable source retained"), b"pub fn value() -> u8 { 7 }");
                    assert!(owned.is_dir());
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                assert_eq!(fixture.artifact_files.iter().filter(|artifact| artifact.0.as_path() != Path::new(PERSISTENT_ARTIFACT)).map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                    (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                }).collect::<Vec<_>>(), fixture.artifact_files.iter().filter(|artifact| artifact.0.as_path() != Path::new(PERSISTENT_ARTIFACT)).cloned().collect::<Vec<_>>());
                let mut manifest_rows: Vec<(PathBuf, u64)> =
                    serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                        .expect("manifest rows");
                manifest_rows.sort_unstable();
                assert_eq!(manifest_rows, fixture.snapshot_rows);
                assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                    let path = fixture.seed.snapshot.join(relative);
                    assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("snapshot entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (relative.clone(), entries)
                }).collect::<Vec<_>>(), expected_directories);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)];
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }
            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                            #[test]
                            fn restores_a_complete_snapshot_to_a_private_worker(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                                let bytes = payload.as_slice();
                                let mut fixture = snapshot_fixture(bytes);
                                let source = fixture.source.path().join("lib.rs");
                                let owned = fixture.owned.path().to_path_buf();


                                                let parent_frame = fixture.input_directories.iter_mut()
                    .find(|entry| entry.0 == fixture.seed.workspace).expect("worker parent frame");
                parent_frame.1.push((OsString::from("worker"), 0o040_000));
                parent_frame.1.sort_unstable();

                let result = fixture.seed.prepare(&fixture.worker);

                                result.expect("warm preparation");
                                assert_eq!(fs::read(fixture.worker.join(PERSISTENT_ARTIFACT)).expect("private copy"), bytes);
                                                assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                                let path = fixture.worker.join(relative);
                                assert_eq!(fs::symlink_metadata(&path).expect("regular worker artifact").mode() & 0o170_000, 0o100_000);
                                (relative.clone(), fs::read(path).expect("worker artifact bytes"))
                            }).collect::<Vec<_>>(), fixture.artifact_files);
                            assert_eq!(fixture.worker_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                                let path = fixture.worker.join(relative);
                                assert_eq!(fs::symlink_metadata(&path).expect("real worker directory").mode() & 0o170_000, 0o040_000);
                                let mut entries = fs::read_dir(path).expect("worker entries").map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("worker entry");
                                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("worker entry kind").mode() & 0o170_000)
                                }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                (relative.clone(), entries)
                            }).collect::<Vec<_>>(), fixture.worker_directories);
            fs::write(fixture.worker.join(PERSISTENT_ARTIFACT), b"private write").expect("private mutation");
                                assert_eq!(fs::read(fixture.seed.snapshot.join(PERSISTENT_ARTIFACT)).expect("snapshot unchanged"), bytes);
                                assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                                assert_eq!(fs::read(source).expect("immutable source retained"), b"pub fn value() -> u8 { 7 }");
                                assert!(owned.is_dir());
                            assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                                let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                                (path.clone(), fs::read(path).expect("retained input bytes"), [
                                    i128::from(metadata.dev()), i128::from(metadata.ino()),
                                    i128::from(metadata.mode()), i128::from(metadata.len()),
                                    i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                                ])
                            }).collect::<Vec<_>>(), fixture.input_files);
                            assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                                assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                                let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("retained entry");
                                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                                }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                (path.clone(), entries)
                            }).collect::<Vec<_>>(), fixture.input_directories);
                            assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect("real snapshot").mode() & 0o170_000, 0o040_000);
                            assert_eq!(fixture.artifact_files.iter().map(|artifact| {
                    let relative = &artifact.0;
                                let path = fixture.seed.snapshot.join(relative);
                                assert_eq!(fs::symlink_metadata(&path).expect("regular snapshot artifact").mode() & 0o170_000, 0o100_000);
                                (relative.clone(), fs::read(path).expect("snapshot artifact bytes"))
                            }).collect::<Vec<_>>(), fixture.artifact_files);
                            let mut manifest_rows: Vec<(PathBuf, u64)> =
                                serde_json::from_slice(&fs::read(fixture.seed.snapshot.join("rti-seed-manifest.json")).expect("manifest bytes"))
                                    .expect("manifest rows");
                            manifest_rows.sort_unstable();
                            assert_eq!(manifest_rows, fixture.snapshot_rows);
                            assert_eq!(fixture.snapshot_directories.iter().map(|artifact| {
                    let relative = &artifact.0;
                                let path = fixture.seed.snapshot.join(relative);
                                assert_eq!(fs::symlink_metadata(&path).expect("real snapshot directory").mode() & 0o170_000, 0o040_000);
                                let mut entries = fs::read_dir(path).expect("snapshot entries").map(|dir_entry_result| {
                                    let entry = dir_entry_result.expect("snapshot entry");
                                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("snapshot entry kind").mode() & 0o170_000)
                                }).collect::<Vec<_>>();
                                entries.sort_unstable();
                                (relative.clone(), entries)
                            }).collect::<Vec<_>>(), fixture.snapshot_directories);
                            let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                                let entry = dir_entry_result.expect("cache entry");
                                (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                            }).collect::<Vec<_>>();
                            cache_entries.sort_unstable();
                            let mut expected_cache_entries = vec![(fixture.seed.snapshot.file_name().expect("snapshot name").to_os_string(), 0o040_000), (OsString::from("publication.lock"), 0o100_000)];
                            expected_cache_entries.sort_unstable();
                            assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
                        }

            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn keeps_cold_preparation_available_beside_eight_snapshots(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = persistent_fixture(bytes);
                    let size = 1;
                    let prior = prior_snapshots(&fixture, 8, size);

                    let prior_identity = prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>();

                let result = fixture.seed.prepare(&fixture.worker);

                    result.expect("cold preparation remains available");
                    assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect_err("snapshot absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(prior.iter().map(|path| fs::metadata(path).expect("prior retained").len()).collect::<Vec<_>>(), vec![size; prior.len()]);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect_err("snapshot absent").kind(), io::ErrorKind::NotFound);
                assert_eq!( prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>(), prior_identity);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(OsString::from("publication.lock"), 0o100_000)] .into_iter().chain(prior.iter().map(|path| (path.parent().expect("prior parent").file_name().expect("prior name").to_os_string(), 0o040_000))).collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }

            proptest! { #![proptest_config(ProptestConfig::with_cases(4))]
                #[test]
                fn keeps_cold_preparation_available_beyond_the_publication_byte_ceiling(payload in prop::collection::vec(any::<u8>(), 0..80)) {
                    let bytes = payload.as_slice();
                    let fixture = persistent_fixture(bytes);
                    let limit: u64 = 2 * 1024 * 1024 * 1024;
                let size = limit.checked_sub(candidate_retention(&fixture)).expect("small candidate").checked_add(1).expect("next byte");
                    let prior = prior_snapshots(&fixture, 1, size);

                    let prior_identity = prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>();

                let result = fixture.seed.prepare(&fixture.worker);

                    result.expect("cold preparation remains available");
                    assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect_err("snapshot absent").kind(), io::ErrorKind::NotFound);
                    assert_eq!(prior.iter().map(|path| fs::metadata(path).expect("prior retained").len()).collect::<Vec<_>>(), vec![size; prior.len()]);
                    assert_eq!(fs::read(fixture.donor.join(PERSISTENT_ARTIFACT)).expect("donor unchanged"), bytes);
                assert_eq!(fixture.input_files.iter().map(|input| {
                    let path = &input.0;
                    let metadata = fs::symlink_metadata(path).expect("retained input metadata");
                    (path.clone(), fs::read(path).expect("retained input bytes"), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ])
                }).collect::<Vec<_>>(), fixture.input_files);
                assert_eq!(fixture.input_directories.iter().map(|input| {
                    let path = &input.0;
                    assert_eq!(fs::symlink_metadata(path).expect("retained directory").mode() & 0o170_000, 0o040_000);
                    let mut entries = fs::read_dir(path).expect("retained directory entries").map(|dir_entry_result| {
                        let entry = dir_entry_result.expect("retained entry");
                        (entry.file_name(), fs::symlink_metadata(entry.path()).expect("retained entry kind").mode() & 0o170_000)
                    }).collect::<Vec<_>>();
                    entries.sort_unstable();
                    (path.clone(), entries)
                }).collect::<Vec<_>>(), fixture.input_directories);
                assert_eq!(fs::symlink_metadata(&fixture.seed.snapshot).expect_err("snapshot absent").kind(), io::ErrorKind::NotFound);
                assert_eq!( prior.iter().map(|path| {
                    let metadata = fs::symlink_metadata(path).expect("prior metadata");
                    let mut sentinel = [0; 1];
                    io::Read::read_exact(&mut fs::File::open(path).expect("prior open"), &mut sentinel).expect("prior sentinel");
                    (path.clone(), [
                        i128::from(metadata.dev()), i128::from(metadata.ino()),
                        i128::from(metadata.mode()), i128::from(metadata.len()),
                        i128::from(metadata.mtime()), i128::from(metadata.mtime_nsec()),
                    ], sentinel)
                }).collect::<Vec<_>>(), prior_identity);
                let mut cache_entries = fs::read_dir(&fixture.cache).expect("cache entries").map(|dir_entry_result| {
                    let entry = dir_entry_result.expect("cache entry");
                    (entry.file_name(), fs::symlink_metadata(entry.path()).expect("cache entry kind").mode() & 0o170_000)
                }).collect::<Vec<_>>();
                cache_entries.sort_unstable();
                let mut expected_cache_entries = vec![(OsString::from("publication.lock"), 0o100_000)] .into_iter().chain(prior.iter().map(|path| (path.parent().expect("prior parent").file_name().expect("prior name").to_os_string(), 0o040_000))).collect::<Vec<_>>();
                expected_cache_entries.sort_unstable();
                assert_eq!(cache_entries, expected_cache_entries);
                assert_eq!(fs::symlink_metadata(&fixture.worker).expect_err("worker absent").kind(), io::ErrorKind::NotFound);
                assert_eq!(fs::read(fixture.cache.join("publication.lock")).expect("publication lock bytes"),
                    b"".as_slice());
            }
            }
        }
    }
    #[cfg(unix)]
    mod private_root {
        use proptest::prelude::*;
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;
        proptest! { #![proptest_config(ProptestConfig::with_cases(4))] #[test] fn refuses_each_shared_permission_bit(bit in prop::sample::select(vec![1, 2, 4, 8, 16, 32])) {
            let temporary = tempfile::tempdir().expect("fixture");
            let root = fs::canonicalize(temporary.path()).expect("canonical parent")
                .join(format!("rust-test-isolator-build-cache-{}", super::super::geteuid().as_raw()));
            fs::create_dir_all(&root).expect("existing root");
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700 | bit)).expect("shared permission");

            let result = super::super::private_root(temporary.path());

            prop_assert_eq!(result.expect_err("shared root").to_string(), "build cache must be an owner-only real directory");
            prop_assert!(root.is_dir());
            prop_assert_eq!(fs::metadata(root).expect("retained mode").permissions().mode() & 0o777, 0o700 | bit);
        } }
    }
}
