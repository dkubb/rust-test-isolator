//! Checkout ownership of compiled Cargo artifacts.

use std::io;
use std::path::{Path, PathBuf, StripPrefixError};

/// Failure resolving Cargo target directories or validating cached local Cargo artifacts.
#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::module_name_repetitions,
    reason = "ArtifactsError is the public module error type"
)]
pub enum ArtifactsError {
    /// Cargo artifact filename has no parent directory.
    #[error("Cargo artifact has no directory")]
    ArtifactDirectoryMissing,
    /// Cargo compiler-artifact record omitted its `filenames` field.
    #[error("Cargo omitted the artifact filenames")]
    ArtifactFilenamesMissing,
    /// Cargo compiler-artifact record omitted its `fresh` boolean.
    #[error("Cargo omitted artifact freshness")]
    ArtifactFreshnessMissing,
    /// Cargo artifact filename had no valid UTF-8 file stem.
    #[error("invalid Cargo artifact stem")]
    ArtifactStemInvalid,
    /// Build-script artifact directory did not contain exactly one `.d` file.
    #[error("expected one build-script dependency file in {}", dir.display())]
    BuildScriptDepfileAmbiguous {
        /// Build-script output directory inspected for `.d` files.
        dir: PathBuf,
    },
    /// Canonicalized build-script `OUT_DIR` had no parent directory.
    #[error("build-script OUT_DIR has no parent directory: {}", path.display())]
    BuildScriptOutDirMissingParent {
        /// Canonical `OUT_DIR` path.
        path: PathBuf,
    },
    /// Failed to canonicalize a build-script `OUT_DIR`.
    #[error("cannot resolve build-script OUT_DIR {}", path.display())]
    BuildScriptOutDirResolve {
        /// Reported build-script `OUT_DIR`.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Failed to read build-script `run/stdout` or `output` file.
    #[error("cannot read build-script output under {}", dir.display())]
    BuildScriptOutputRead {
        /// Build-script unit directory.
        dir: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Cached compiler-artifact record omitted its `filenames` field.
    #[error("Cargo omitted the cached filenames")]
    CachedFilenamesMissing,
    /// Cached local Cargo artifact dependency file points to a foreign target directory.
    #[error(
        "cached local Cargo output belongs to a different target at {}; choose an empty Cargo target and rerun RTI",
        depfile.display()
    )]
    CachedOutputForeignOrigin {
        /// Dependency file whose recorded origin disagreed with this target.
        depfile: PathBuf,
    },
    /// Failed to create the configured Cargo target directory.
    #[error("cannot create Cargo target {}", path.display())]
    CargoTargetCreate {
        /// Target directory path that could not be created.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Failed to canonicalize a Cargo target directory.
    #[error("cannot resolve Cargo target {}", path.display())]
    CargoTargetResolve {
        /// Target directory path that could not be resolved.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Failed to canonicalize the checkout root directory.
    #[error("invalid checkout {}", path.display())]
    CheckoutInvalid {
        /// Checkout path supplied by the caller.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Failed to read a rustc or Cargo `.d` dependency file.
    #[error("cannot read compiler origins from {}", path.display())]
    DepfileRead {
        /// Dependency file path.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Failed to read a directory entry while walking build artifacts or inputs.
    #[error(transparent)]
    DirEntryRead {
        /// Underlying filesystem error.
        source: io::Error,
    },
    /// Failed to read a build-script directory.
    #[error("cannot read {}", path.display())]
    DirRead {
        /// Directory path that could not be listed.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// No hashed compiler artifact or matching top-level binary depfile was found.
    #[error("Cargo omitted the hashed compiler output for a cached local target")]
    HashedOutputMissing,
    /// An entry in Cargo's `filenames` array was not a string.
    #[error("invalid Cargo artifact filename")]
    InvalidArtifactFilename,
    /// Cargo `filenames` value for a local artifact was not a JSON array.
    #[error("Cargo omitted the local artifact filenames")]
    LocalFilenamesMissing,
    /// Cargo compiler-artifact record omitted its `manifest_path` string.
    #[error("Cargo omitted the compiled manifest path")]
    ManifestPathMissing,
    /// Cargo compiler-artifact record reported a non-absolute `manifest_path`.
    #[error("Cargo reported a relative compiled manifest path: {manifest}")]
    ManifestPathRelative {
        /// Raw relative `manifest_path` string from Cargo.
        manifest: String,
    },
    /// Failed to canonicalize a compiled package manifest path.
    #[error("cannot resolve compiled manifest {manifest}")]
    ManifestResolve {
        /// Raw `manifest_path` string from Cargo.
        manifest: String,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Cargo reported no compiler-artifact record belonging to this checkout.
    #[error("Cargo reported no compiled target for this checkout")]
    NoCompiledLocalTarget,
    /// Failed to canonicalize a directory discovered during `rerun-if-changed` traversal.
    #[error("cannot resolve {}", path.display())]
    PathResolve {
        /// Directory path that could not be canonicalized.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Failed to stat a file or directory during `rerun-if-changed` traversal.
    #[error("cannot stat {}", path.display())]
    PathStat {
        /// Path whose metadata could not be read.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Failed to read a `cargo:rerun-if-changed` directory.
    #[error("cannot read rerun-if-changed directory {}", path.display())]
    RerunDirRead {
        /// Directory declared via `cargo:rerun-if-changed`.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Canonical checkout path could not be stripped of its root prefix for cache partitioning.
    #[error("cannot name target cache for {}", path.display())]
    TargetCacheName {
        /// Canonical checkout path.
        path: PathBuf,
        /// Underlying prefix-strip error.
        #[source]
        source: StripPrefixError,
    },
}

/// Resolved configured Cargo target directory and the checkout-owned effective cache directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CargoTargetDirs {
    /// Canonicalized Cargo target directory requested by the caller.
    configured: PathBuf,
    /// Checkout-isolated effective Cargo target directory used for builds.
    effective: PathBuf,
}

impl CargoTargetDirs {
    /// Canonicalized Cargo target directory requested by the caller.
    #[inline]
    #[must_use]
    pub fn configured(&self) -> &Path {
        &self.configured
    }

    /// Checkout-isolated effective Cargo target directory used for builds.
    #[inline]
    #[must_use]
    pub fn effective(&self) -> &Path {
        &self.effective
    }
}

/// Presence and rule target of a local artifact's rustc or Cargo `.d` dependency file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DepfileState {
    /// Expected `.d` file is absent on disk, requiring stale-artifact eviction.
    Missing(PathBuf),
    /// `.d` file is present on disk alongside its expected dependency-rule target path.
    Present {
        /// Path to the existing `.d` file.
        depfile: PathBuf,
        /// Left-hand side target path expected in `depfile`'s dependency rule.
        rule_target: PathBuf,
    },
}

impl DepfileState {
    /// Construct a present or missing depfile state whose rule target is the depfile itself.
    fn from_self_targeted(depfile: PathBuf) -> Self {
        if depfile.is_file() {
            Self::Present {
                rule_target: depfile.clone(),
                depfile,
            }
        } else {
            Self::Missing(depfile)
        }
    }

    /// Whether the expected `.d` file is missing on disk.
    const fn is_missing(&self) -> bool {
        matches!(self, Self::Missing(_))
    }

    /// Return the `.d` file path regardless of whether it is present on disk.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow path fields cleanly without ref patterns"
    )]
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Missing(depfile) => depfile,
            Self::Present {
                depfile,
                rule_target: _rule_target,
            } => depfile,
        }
    }

    /// Return `(depfile, rule_target)` when the `.d` file is present on disk.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow path fields cleanly without ref patterns"
    )]
    pub(crate) fn present(&self) -> Option<(&Path, &Path)> {
        match self {
            Self::Missing(_) => None,
            Self::Present {
                depfile,
                rule_target,
            } => Some((depfile, rule_target)),
        }
    }
}

/// Whether Cargo reused a local artifact from cache or freshly compiled it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ArtifactFreshness {
    /// Reused from Cargo's build cache (`fresh: true`).
    Cached,
    /// Compiled during this invocation (`fresh: false`).
    Rebuilt,
}

/// Resolved dep-info state and companion outputs for a compiled Cargo artifact.
struct ArtifactDepfile {
    /// Presence and rule target of the artifact's `.d` dependency file.
    depfile: DepfileState,
    /// Additional companion outputs tied to this artifact.
    extra_outputs: Vec<PathBuf>,
}

/// Metadata for one local workspace `compiler-artifact` reported by Cargo.
#[derive(Debug)]
pub(crate) struct LocalArtifact {
    /// Presence and rule target of the rustc or Cargo dep-info file for this artifact.
    pub depfile: DepfileState,
    /// Additional companion outputs (for example `build/<pkg>/<hash>/out/<bin>`) tied to this artifact.
    pub extra_outputs: Vec<PathBuf>,
    /// All output filenames emitted by Cargo for this artifact.
    pub filenames: Vec<PathBuf>,
    /// Whether Cargo reused this artifact from cache or rebuilt it.
    pub freshness: ArtifactFreshness,
    /// Owning package manifest path (`Cargo.toml`) inside the checkout.
    pub manifest_path: PathBuf,
}

/// Resolve Cargo's configured artifact path and the directory owned by this checkout.
/// Local targets stay warm across invocations. An external target has one namespace per checkout.
///
/// # Errors
///
/// Returns [`ArtifactsError`] when the root or configured target cannot be resolved.
#[inline]
#[expect(
    clippy::question_mark_used,
    reason = "preserve the filesystem error and its path for the caller"
)]
pub fn cargo_target(root: &Path, configured: &Path) -> Result<CargoTargetDirs, ArtifactsError> {
    use std::fs;

    let checkout = root
        .canonicalize()
        .map_err(|source| ArtifactsError::CheckoutInvalid {
            path: root.to_path_buf(),
            source,
        })?;
    let configured_path = checkout.join(configured);
    fs::create_dir_all(&configured_path).map_err(|source| ArtifactsError::CargoTargetCreate {
        path: configured_path.clone(),
        source,
    })?;
    let resolved =
        configured_path
            .canonicalize()
            .map_err(|source| ArtifactsError::CargoTargetResolve {
                path: configured_path,
                source,
            })?;
    let effective = if resolved.starts_with(checkout.join("target")) {
        resolved.clone()
    } else {
        let relative =
            checkout
                .strip_prefix("/")
                .map_err(|source| ArtifactsError::TargetCacheName {
                    path: checkout.clone(),
                    source,
                })?;
        resolved.join("rti-checkouts").join(relative)
    };
    Ok(CargoTargetDirs {
        configured: resolved,
        effective,
    })
}

/// Build a companion-output record for one matching binary artifact and its `.d` file.
fn companion_bin_depfile(
    dep_path: PathBuf,
    candidate_bin: PathBuf,
    direct: &Path,
) -> ArtifactDepfile {
    let mut extra_outputs = vec![candidate_bin];
    if direct.is_file() {
        extra_outputs.push(direct.to_path_buf());
    }
    ArtifactDepfile {
        depfile: DepfileState::from_self_targeted(dep_path),
        extra_outputs,
    }
}

/// Locate the dep-info file for a top-level binary artifact (`target/<profile>/<bin>`), supporting
/// both classic Cargo (`<bin>.d` / `deps/<bin>-*.d`) and Cargo's per-unit `build/<pkg>/<hash>/out/<bin>.d`,
/// including crate-normalized (`-` -> `_`) binary names.
#[expect(
    clippy::question_mark_used,
    clippy::single_call_fn,
    reason = "isolate top-level binary depfile lookup across Cargo target directory layouts"
)]
fn find_top_level_bin_depfile(path: &Path) -> Option<ArtifactDepfile> {
    use std::fs;

    let direct = path.with_added_extension("d");
    let parent = path.parent()?;
    let file_name = path.file_name()?.to_str()?;
    let stem = path.file_stem()?.to_str()?;
    let target_len = fs::metadata(path).ok()?.len();
    let target_bytes = fs::read(path).ok()?;

    let mut name_variants = vec![(file_name.to_owned(), stem.to_owned())];
    if stem.contains('-') {
        let underscored_stem = stem.replace('-', "_");
        let underscored_name = file_name.replacen(stem, &underscored_stem, 1);
        name_variants.push((underscored_name, underscored_stem));
    }

    let build_root = parent.join("build");
    let mut missing_fallback: Option<ArtifactDepfile> = None;
    if let Ok(pkgs) = fs::read_dir(&build_root) {
        for pkg_entry in pkgs.flatten() {
            let Ok(units) = fs::read_dir(pkg_entry.path()) else {
                continue;
            };
            for unit_entry in units.flatten() {
                let out_dir = unit_entry.path().join("out");
                for variant in &name_variants {
                    let candidate_bin = out_dir.join(&variant.0);
                    if fs::metadata(&candidate_bin).is_ok_and(|meta| meta.len() == target_len)
                        && fs::read(&candidate_bin).is_ok_and(|bytes| bytes == target_bytes)
                    {
                        let found = companion_bin_depfile(
                            out_dir.join(format!("{}.d", variant.1)),
                            candidate_bin,
                            &direct,
                        );
                        if !found.depfile.is_missing() {
                            return Some(found);
                        }
                        if missing_fallback.is_none() {
                            missing_fallback = Some(found);
                        }
                    }
                }
            }
        }
    }

    let deps_dir = parent.join("deps");
    let hashed_prefixes: Vec<String> = name_variants
        .iter()
        .map(|variant| format!("{}-", variant.1))
        .collect();
    if let Ok(entries) = fs::read_dir(&deps_dir) {
        for entry in entries.flatten() {
            let candidate_bin = entry.path();
            if candidate_bin.extension().is_some_and(|ext| ext == "d") {
                continue;
            }
            let Some(cand_stem) = candidate_bin.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            if !hashed_prefixes
                .iter()
                .any(|prefix| cand_stem.starts_with(prefix))
            {
                continue;
            }
            if fs::metadata(&candidate_bin).is_ok_and(|meta| meta.len() == target_len)
                && fs::read(&candidate_bin).is_ok_and(|bytes| bytes == target_bytes)
            {
                let found = companion_bin_depfile(
                    deps_dir.join(format!("{cand_stem}.d")),
                    candidate_bin,
                    &direct,
                );
                if !found.depfile.is_missing() {
                    return Some(found);
                }
                if missing_fallback.is_none() {
                    missing_fallback = Some(found);
                }
            }
        }
    }
    if missing_fallback.is_some() {
        return missing_fallback;
    }
    if direct.is_file() {
        return Some(ArtifactDepfile {
            depfile: DepfileState::Present {
                depfile: direct,
                rule_target: path.to_path_buf(),
            },
            extra_outputs: Vec::new(),
        });
    }
    None
}

/// Find rustc's or Cargo's dependency file, expected rule target, companion outputs, and presence.
#[expect(
    clippy::question_mark_used,
    reason = "isolate Cargo filename conventions and retain the failing path"
)]
fn artifact_depfile_and_target(
    paths: &[serde_json::Value],
) -> Result<ArtifactDepfile, ArtifactsError> {
    use std::fs;

    for filename in paths {
        let path = Path::new(
            filename
                .as_str()
                .ok_or(ArtifactsError::InvalidArtifactFilename)?,
        );
        let parent = path
            .parent()
            .ok_or(ArtifactsError::ArtifactDirectoryMissing)?;
        if path
            .file_stem()
            .is_some_and(|name| name == "build-script-build")
        {
            let mut candidates = Vec::new();
            for entry in fs::read_dir(parent).map_err(|source| ArtifactsError::DirRead {
                path: parent.to_path_buf(),
                source,
            })? {
                let file = entry
                    .map_err(|source| ArtifactsError::DirEntryRead { source })?
                    .path();
                if file.extension().is_some_and(|ext| ext == "d") && file.is_file() {
                    candidates.push(file);
                }
            }
            let mut found = candidates.into_iter();
            return match (found.next(), found.next()) {
                (Some(file), None) => Ok(ArtifactDepfile {
                    depfile: DepfileState::Present {
                        rule_target: file.clone(),
                        depfile: file,
                    },
                    extra_outputs: Vec::new(),
                }),
                _ => Err(ArtifactsError::BuildScriptDepfileAmbiguous {
                    dir: parent.to_path_buf(),
                }),
            };
        }
        if parent
            .file_name()
            .is_some_and(|name| name == "deps" || name == "out")
        {
            let stem = path
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or(ArtifactsError::ArtifactStemInvalid)?;
            let name = if path.extension().is_some() {
                stem.strip_prefix("lib").unwrap_or(stem)
            } else {
                stem
            };
            let depfile = DepfileState::from_self_targeted(parent.join(format!("{name}.d")));
            return Ok(ArtifactDepfile {
                depfile,
                extra_outputs: Vec::new(),
            });
        }
    }
    for filename in paths {
        let path = Path::new(
            filename
                .as_str()
                .ok_or(ArtifactsError::InvalidArtifactFilename)?,
        );
        if let Some(found) = find_top_level_bin_depfile(path) {
            return Ok(found);
        }
    }
    Err(ArtifactsError::HashedOutputMissing)
}

/// Find rustc's dependency file for a hashed crate artifact, top-level binary, or local build script.
#[expect(
    clippy::question_mark_used,
    clippy::single_call_fn,
    reason = "isolate Cargo filename conventions and retain the failing path"
)]
fn artifact_dependencies(files: &serde_json::Value) -> Result<PathBuf, ArtifactsError> {
    let paths = files
        .as_array()
        .ok_or(ArtifactsError::LocalFilenamesMissing)?;
    Ok(artifact_depfile_and_target(paths)?
        .depfile
        .path()
        .to_path_buf())
}

/// Compare two paths literally or via canonicalization when absolute.
fn same_origin_path(origin: &Path, candidate: &Path) -> bool {
    origin == candidate
        || (origin.is_absolute()
            && origin
                .canonicalize()
                .ok()
                .zip(candidate.canonicalize().ok())
                .is_some_and(|(source, current)| source == current))
}

/// Resolve equivalent filesystem spellings of the exact dependency rule rustc or Cargo recorded.
#[expect(
    clippy::single_call_fn,
    reason = "isolate the compiler-origin identity from artifact discovery"
)]
fn dependency_origin_matches(dependency_file: &Path, data: &str) -> bool {
    let Some((recorded, _)) = data.lines().next().and_then(|line| line.split_once(": ")) else {
        return false;
    };
    let origin = Path::new(recorded);
    same_origin_path(origin, dependency_file)
        || same_origin_path(origin, &dependency_file.with_extension(""))
}

/// Collect every local workspace `compiler-artifact` (including build scripts, binaries, and dependencies).
#[expect(
    clippy::question_mark_used,
    reason = "propagate incomplete Cargo artifact metadata from the shared artifacts module"
)]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "propagate incomplete Cargo artifact metadata from the shared artifacts module"
    )
)]
pub(crate) fn local_artifacts(
    root: &Path,
    records: &[serde_json::Value],
) -> Result<Vec<LocalArtifact>, ArtifactsError> {
    let checkout = root
        .canonicalize()
        .map_err(|source| ArtifactsError::CheckoutInvalid {
            path: root.to_path_buf(),
            source,
        })?;
    let mut found = Vec::new();
    for row in records {
        if row.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let manifest = row
            .get("manifest_path")
            .and_then(serde_json::Value::as_str)
            .ok_or(ArtifactsError::ManifestPathMissing)?;
        let manifest_path = Path::new(manifest);
        if !manifest_path.is_absolute() {
            return Err(ArtifactsError::ManifestPathRelative {
                manifest: manifest.to_owned(),
            });
        }
        let canonical_manifest =
            manifest_path
                .canonicalize()
                .map_err(|source| ArtifactsError::ManifestResolve {
                    manifest: manifest.to_owned(),
                    source,
                })?;
        if !canonical_manifest.starts_with(&checkout) {
            continue;
        }
        let freshness = if row
            .get("fresh")
            .and_then(serde_json::Value::as_bool)
            .ok_or(ArtifactsError::ArtifactFreshnessMissing)?
        {
            ArtifactFreshness::Cached
        } else {
            ArtifactFreshness::Rebuilt
        };
        let paths = row
            .get("filenames")
            .ok_or(ArtifactsError::ArtifactFilenamesMissing)?
            .as_array()
            .ok_or(ArtifactsError::LocalFilenamesMissing)?;
        let resolved = artifact_depfile_and_target(paths)?;
        let filenames = paths
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .map(PathBuf::from)
                    .ok_or(ArtifactsError::InvalidArtifactFilename)
            })
            .collect::<Result<Vec<_>, _>>()?;
        found.push(LocalArtifact {
            depfile: resolved.depfile,
            extra_outputs: resolved.extra_outputs,
            filenames,
            freshness,
            manifest_path: canonical_manifest,
        });
    }
    Ok(found)
}

/// Recursively collect every file and symlink inside `dir` in deterministic sorted order,
/// following directory symlinks with cycle detection while preserving every symlink entry
/// (including already-visited directory aliases and dangling symlinks) for caller validation.
#[expect(
    clippy::question_mark_used,
    clippy::single_call_fn,
    clippy::std_instead_of_alloc,
    reason = "walk declared cargo:rerun-if-changed directories fail-closed with cycle detection"
)]
fn collect_dir_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), ArtifactsError> {
    use std::collections::BTreeSet;
    use std::fs;

    let mut visited = BTreeSet::new();
    if fs::symlink_metadata(dir)
        .map_err(|source| ArtifactsError::PathStat {
            path: dir.to_path_buf(),
            source,
        })?
        .file_type()
        .is_symlink()
    {
        out.push(dir.to_path_buf());
    }
    if let Ok(canon) = dir.canonicalize() {
        let _inserted = visited.insert(canon);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut children = Vec::new();
        for entry in fs::read_dir(&current).map_err(|source| ArtifactsError::RerunDirRead {
            path: current.clone(),
            source,
        })? {
            children.push(
                entry
                    .map_err(|source| ArtifactsError::DirEntryRead { source })?
                    .path(),
            );
        }
        children.sort();
        for child in children {
            let link_meta =
                fs::symlink_metadata(&child).map_err(|source| ArtifactsError::PathStat {
                    path: child.clone(),
                    source,
                })?;
            let is_symlink = link_meta.file_type().is_symlink();
            if is_symlink {
                out.push(child.clone());
            }
            match fs::metadata(&child) {
                Ok(meta) if meta.is_dir() => {
                    let canon =
                        child
                            .canonicalize()
                            .map_err(|source| ArtifactsError::PathResolve {
                                path: child.clone(),
                                source,
                            })?;
                    if visited.insert(canon) {
                        stack.push(child);
                    }
                }
                Ok(_) => {
                    if !is_symlink {
                        out.push(child);
                    }
                }
                Err(_) if is_symlink => {
                    // Dangling, self-referencing, or non-directory symlink was already collected above.
                }
                Err(source) => {
                    return Err(ArtifactsError::PathStat {
                        path: child,
                        source,
                    });
                }
            }
        }
    }
    Ok(())
}

/// Collect `cargo:rerun-if-changed` input paths declared by local build scripts in `records`.
#[expect(
    clippy::question_mark_used,
    clippy::std_instead_of_alloc,
    reason = "propagate build-script rerun-if-changed path validation errors using std collections"
)]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "propagate build-script rerun-if-changed path validation errors using std collections"
    )
)]
pub(crate) fn build_script_rerun_inputs(
    root: &Path,
    target_dir: &Path,
    records: &[serde_json::Value],
) -> Result<Vec<PathBuf>, ArtifactsError> {
    use std::collections::BTreeMap;
    use std::fs;

    let checkout = root
        .canonicalize()
        .map_err(|source| ArtifactsError::CheckoutInvalid {
            path: root.to_path_buf(),
            source,
        })?;
    let canonical_target =
        target_dir
            .canonicalize()
            .map_err(|source| ArtifactsError::CargoTargetResolve {
                path: target_dir.to_path_buf(),
                source,
            })?;
    let mut pkg_dirs: BTreeMap<&str, PathBuf> = BTreeMap::new();
    for row in records {
        if row.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        if let (Some(pkg_id), Some(manifest)) = (
            row.get("package_id").and_then(serde_json::Value::as_str),
            row.get("manifest_path").and_then(serde_json::Value::as_str),
        ) && let Ok(canonical_manifest) = Path::new(manifest).canonicalize()
            && canonical_manifest.starts_with(&checkout)
            && let Some(dir) = canonical_manifest.parent()
        {
            let _prev = pkg_dirs.insert(pkg_id, dir.to_path_buf());
        }
    }
    let mut inputs = Vec::new();
    for row in records {
        if row.get("reason").and_then(serde_json::Value::as_str) != Some("build-script-executed") {
            continue;
        }
        let Some(pkg_id) = row.get("package_id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(pkg_dir) = pkg_dirs.get(pkg_id) else {
            continue;
        };
        let Some(out_dir) = row.get("out_dir").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let canonical_out = Path::new(out_dir).canonicalize().map_err(|source| {
            ArtifactsError::BuildScriptOutDirResolve {
                path: PathBuf::from(out_dir),
                source,
            }
        })?;
        if !canonical_out.starts_with(&canonical_target) {
            continue;
        }
        let build_dir = canonical_out.parent().ok_or_else(|| {
            ArtifactsError::BuildScriptOutDirMissingParent {
                path: canonical_out.clone(),
            }
        })?;
        let raw_output = fs::read_to_string(build_dir.join("run").join("stdout"))
            .or_else(|_| fs::read_to_string(build_dir.join("output")))
            .map_err(|source| ArtifactsError::BuildScriptOutputRead {
                dir: build_dir.to_path_buf(),
                source,
            })?;
        for line in raw_output.lines() {
            let trimmed = line.trim();
            let candidate = trimmed
                .strip_prefix("cargo::rerun-if-changed=")
                .or_else(|| trimmed.strip_prefix("cargo:rerun-if-changed="));
            let Some(rel) = candidate.filter(|text| !text.is_empty()) else {
                continue;
            };
            let resolved = pkg_dir.join(rel);
            if resolved.is_dir() {
                collect_dir_files(&resolved, &mut inputs)?;
            } else {
                inputs.push(resolved);
            }
        }
    }
    Ok(inputs)
}

/// Collect canonical `out_dir` paths inside `target_dir` emitted by local workspace
/// `build-script-executed` records.
#[expect(
    clippy::question_mark_used,
    clippy::std_instead_of_alloc,
    reason = "propagate invalid build-script target paths from the shared artifacts module"
)]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "propagate invalid build-script target paths from the shared artifacts module"
    )
)]
pub(crate) fn build_script_out_dirs(
    root: &Path,
    target_dir: &Path,
    records: &[serde_json::Value],
) -> Result<Vec<PathBuf>, ArtifactsError> {
    use std::collections::BTreeSet;

    let checkout = root
        .canonicalize()
        .map_err(|source| ArtifactsError::CheckoutInvalid {
            path: root.to_path_buf(),
            source,
        })?;
    let canonical_target =
        target_dir
            .canonicalize()
            .map_err(|source| ArtifactsError::CargoTargetResolve {
                path: target_dir.to_path_buf(),
                source,
            })?;
    let mut local_pkg_ids: BTreeSet<&str> = BTreeSet::new();
    for row in records {
        if row.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        if let (Some(pkg_id), Some(manifest)) = (
            row.get("package_id").and_then(serde_json::Value::as_str),
            row.get("manifest_path").and_then(serde_json::Value::as_str),
        ) && let Ok(canonical_manifest) = Path::new(manifest).canonicalize()
            && canonical_manifest.starts_with(&checkout)
        {
            let _inserted = local_pkg_ids.insert(pkg_id);
        }
    }
    let mut dirs = Vec::new();
    for row in records {
        if row.get("reason").and_then(serde_json::Value::as_str) != Some("build-script-executed") {
            continue;
        }
        let Some(pkg_id) = row.get("package_id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !local_pkg_ids.contains(pkg_id) {
            continue;
        }
        let Some(raw) = row.get("out_dir").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let path = Path::new(raw);
        if let Ok(canonical) = path.canonicalize()
            && canonical.starts_with(&canonical_target)
            && !dirs.contains(&canonical)
        {
            dirs.push(canonical);
        }
    }
    Ok(dirs)
}

/// Verify the origin recorded by rustc before trusting cached local Cargo outputs.
///
/// # Errors
///
/// Returns the invalid Cargo record or dependency file that prevents attribution to this checkout.
#[inline]
#[expect(
    clippy::question_mark_used,
    reason = "propagate incomplete Cargo evidence"
)]
pub fn validate_cached_targets(
    root: &Path,
    records: &[serde_json::Value],
) -> Result<(), ArtifactsError> {
    use std::fs;

    let checkout = root
        .canonicalize()
        .map_err(|source| ArtifactsError::CheckoutInvalid {
            path: root.to_path_buf(),
            source,
        })?;
    let mut compiled_local_target = false;
    for row in records {
        if row.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let manifest = row
            .get("manifest_path")
            .and_then(serde_json::Value::as_str)
            .ok_or(ArtifactsError::ManifestPathMissing)?;
        let manifest_path = Path::new(manifest);
        if !manifest_path.is_absolute() {
            return Err(ArtifactsError::ManifestPathRelative {
                manifest: manifest.to_owned(),
            });
        }
        let canonical_manifest =
            manifest_path
                .canonicalize()
                .map_err(|source| ArtifactsError::ManifestResolve {
                    manifest: manifest.to_owned(),
                    source,
                })?;
        if !canonical_manifest.starts_with(&checkout) {
            continue;
        }
        compiled_local_target = true;
        if !row
            .get("fresh")
            .and_then(serde_json::Value::as_bool)
            .ok_or(ArtifactsError::ArtifactFreshnessMissing)?
        {
            continue;
        }
        let files = row
            .get("filenames")
            .ok_or(ArtifactsError::CachedFilenamesMissing)?;
        let dependency_file = artifact_dependencies(files)?;
        let data =
            fs::read_to_string(&dependency_file).map_err(|source| ArtifactsError::DepfileRead {
                path: dependency_file.clone(),
                source,
            })?;
        if !dependency_origin_matches(&dependency_file, &data) {
            return Err(ArtifactsError::CachedOutputForeignOrigin {
                depfile: dependency_file,
            });
        }
    }
    if compiled_local_target {
        Ok(())
    } else {
        Err(ArtifactsError::NoCompiledLocalTarget)
    }
}

#[cfg(test)]
mod test_support {
    use std::{fs, path::Path};

    /// A compiler-reported fresh file can only use its own recorded output path.
    #[expect(
        clippy::expect_used,
        reason = "set up real dependency information for the Cargo fixture"
    )]
    pub(super) fn cached_rules(name: &str) {
        use serde_json::{Value, json};
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().expect("cache fixture");
        let root = temp.path().join("project");
        let deps = root.join("target/debug/deps");
        fs::create_dir_all(&deps).expect("artifact directory");
        let modern = root.join("target/debug/build/fixture/hash/out");
        fs::create_dir_all(&modern).expect("Cargo 1.100 output directory");
        let manifest = root
            .canonicalize()
            .expect("Cargo reports the resolved workspace path")
            .join("Cargo.toml");
        fs::write(&manifest, "").expect("physical manifest");
        let checkout_alias = temp.path().join("alias");
        symlink(&root, &checkout_alias).expect("checkout alias");
        super::validate_cached_targets(
            &root,
            &[
                json!({"reason":"compiler-artifact","manifest_path":checkout_alias.join("Cargo.toml"),"fresh":false}),
            ],
        )
        .expect("aliased checkout manifest");
        let rmeta = deps.join(format!("lib{name}-hash.rmeta"));
        let exe = deps.join(format!("{name}-hash"));
        let dep = deps.join(format!("{name}-hash.d"));
        let build = root.join("target/debug/build/name-hash");
        fs::create_dir_all(&build).expect("build script directory");
        let script = build.join("build-script-build");
        let script_dep = build.join("build_script_build-hash.d");
        let declare = |path: &Path| {
            fs::write(path, format!("{}: src/lib.rs\n", path.display())).expect("dependency rule");
        };
        let row = |names: Value| json!({"reason":"compiler-artifact","fresh":true,"manifest_path":manifest,"filenames":names});
        let check = |item| super::validate_cached_targets(&root, &[item]);
        assert!(matches!(
            check(json!({"reason":"build-finished"})),
            Err(super::ArtifactsError::NoCompiledLocalTarget)
        ));
        assert!(matches!(
            check(json!({"reason":"compiler-artifact","manifest_path":"external/Cargo.toml"})),
            Err(super::ArtifactsError::ManifestPathRelative { manifest: raw })
                if raw == "external/Cargo.toml"
        ));
        check(json!({"reason":"compiler-artifact","manifest_path":manifest,"fresh":false}))
            .expect("non-fresh artifact");
        for bad in [
            json!({"reason":"compiler-artifact"}),
            json!({"reason":"compiler-artifact","manifest_path":manifest}),
            json!({"reason":"compiler-artifact","manifest_path":manifest,"fresh":"true"}),
            json!({"reason":"compiler-artifact","manifest_path":manifest,"fresh":true}),
            row(json!(null)),
            row(json!([])),
            row(json!([false])),
            row(json!(["/"])),
            row(json!([root.join("target/debug/unknown")])),
            row(json!([rmeta])),
            row(json!([script])),
        ] {
            let _err = check(bad).expect_err("invalid artifact record");
        }
        for filename in [&dep, &script_dep] {
            declare(filename);
        }
        for file in [&rmeta, &exe, &script] {
            check(row(json!([file]))).expect("same-checkout cached target");
        }
        check(row(json!([root.join("target/debug/example.rlib"), rmeta])))
            .expect("mixed local filenames");
        fs::write(&dep, "/foreign/debug/deps/old.d: src/lib.rs\n").expect("foreign origin");
        assert!(matches!(
            check(row(json!([rmeta]))),
            Err(super::ArtifactsError::CachedOutputForeignOrigin { depfile }) if depfile == dep
        ));
        let output = modern.join(format!("lib{name}-hash.rmeta"));
        let modern_dep = modern.join(format!("{name}-hash.d"));
        declare(&modern_dep);
        check(row(json!([output]))).expect("modern cargo layout");
        let spelling = modern.join("alias");
        symlink(&modern, &spelling).expect("equivalent directory spelling");
        let alias = spelling.join(format!("{name}-hash.d"));
        fs::write(&modern_dep, format!("{}: src/lib.rs\n", alias.display())).expect("alias origin");
        check(row(json!([output]))).expect("aliased origin");
        fs::write(&modern_dep, format!("{}: src/lib.rs\n", dep.display()))
            .expect("other existing origin");
        let _err = check(row(json!([output]))).expect_err("other existing origin rejected");
        for invalid in [
            "",
            "not-a-rule",
            "relative/file.d: src/lib.rs",
            "/missing/file.d: src/lib.rs",
        ] {
            fs::write(&modern_dep, invalid).expect("unsupported origins");
            let _unsupported_err =
                check(row(json!([output]))).expect_err("unsupported origin rejected");
        }
        declare(&build.join("other.d"));
        assert!(matches!(
            check(row(json!([script]))),
            Err(super::ArtifactsError::BuildScriptDepfileAmbiguous { dir }) if dir == build
        ));
    }

    /// Resolve one shared cache for two independent repositories and a local Cargo subdirectory.
    #[expect(
        clippy::expect_used,
        reason = "temporary cache fixture paths must exist"
    )]
    pub(super) fn target_directories(root_name: &str) {
        use core::error::Error as _;
        let dir = tempfile::tempdir().expect("fixture");
        let folder = dir.path().canonicalize().expect("fixture path");
        let left = folder.join(root_name);
        let right = folder.join("sibling");
        let shared = folder.join("cache");
        for repo in [&left, &right] {
            fs::create_dir_all(repo).expect("checkout");
            let local = repo.join("target/subdir");
            assert_eq!(
                super::cargo_target(repo, Path::new("target/subdir")).ok(),
                Some(super::CargoTargetDirs {
                    configured: local.clone(),
                    effective: local,
                })
            );
            let prefix = repo.strip_prefix("/").expect("absolute checkout");
            assert_eq!(
                super::cargo_target(repo, &shared).ok(),
                Some(super::CargoTargetDirs {
                    configured: shared.clone(),
                    effective: shared.join("rti-checkouts").join(prefix),
                })
            );
        }
        let prefix_neighbor = left.join("target-foreign");
        let expected = prefix_neighbor
            .join("rti-checkouts")
            .join(left.strip_prefix("/").expect("absolute checkout"));
        assert_eq!(
            super::cargo_target(&left, &prefix_neighbor).ok(),
            Some(super::CargoTargetDirs {
                configured: prefix_neighbor,
                effective: expected,
            })
        );
        let missing = folder.join("missing");
        let missing_err = super::cargo_target(&missing, &shared).expect_err("missing checkout");
        let source_msg = missing_err
            .source()
            .expect("checkout invalid source")
            .to_string();
        assert_eq!(
            missing_err.to_string(),
            format!("invalid checkout {}", missing.display())
        );
        assert!(matches!(
            missing_err,
            super::ArtifactsError::CheckoutInvalid { path, source }
                if path == missing && !source.to_string().is_empty()
        ));
        let missing_chain = crate::format_error_chain(
            &super::cargo_target(&missing, &shared).expect_err("missing checkout"),
        );
        assert_eq!(missing_chain.matches(&source_msg).count(), 1);
        let ordinary = folder.join("file");
        fs::write(&ordinary, "source").expect("fixture file");
        let create_err = super::cargo_target(&left, &ordinary).expect_err("plain target file");
        assert_eq!(
            create_err.to_string(),
            format!("cannot create Cargo target {}", ordinary.display())
        );
        assert!(matches!(
            create_err,
            super::ArtifactsError::CargoTargetCreate { path, source }
                if path == ordinary && !source.to_string().is_empty()
        ));
    }
}

#[cfg(test)]
mod tests {
    /// Formatting and error-chain rendering for `ArtifactsError` variants.
    mod artifacts_error {
        use super::super::ArtifactsError;
        use std::{io, path::PathBuf};

        #[test]
        fn formats_messages_without_duplicating_causes() {
            let foreign = ArtifactsError::CachedOutputForeignOrigin {
                depfile: PathBuf::from("target/debug/deps/lib.d"),
            };
            assert_eq!(
                foreign.to_string(),
                "cached local Cargo output belongs to a different target at target/debug/deps/lib.d; choose an empty Cargo target and rerun RTI"
            );

            let dep_read = ArtifactsError::DepfileRead {
                path: PathBuf::from("target/debug/deps/lib.d"),
                source: io::Error::other("disk failure"),
            };
            assert_eq!(
                dep_read.to_string(),
                "cannot read compiler origins from target/debug/deps/lib.d"
            );
            let chain = crate::format_error_chain(&dep_read);
            assert_eq!(
                chain,
                "cannot read compiler origins from target/debug/deps/lib.d: disk failure"
            );
            assert_eq!(chain.matches("disk failure").count(), 1);

            let entry_read = ArtifactsError::DirEntryRead {
                source: io::Error::other("entry failure"),
            };
            assert_eq!(entry_read.to_string(), "entry failure");
            let entry_chain = crate::format_error_chain(&entry_read);
            assert_eq!(entry_chain, "entry failure");
            assert_eq!(entry_chain.matches("entry failure").count(), 1);

            assert_eq!(
                ArtifactsError::NoCompiledLocalTarget.to_string(),
                "Cargo reported no compiled target for this checkout"
            );
        }
    }

    /// Same-checkout, absent and foreign compiler dependencies.
    mod validate_cached_targets {
        #[test]
        fn rejects_a_foreign_dependency_file() {
            super::super::test_support::cached_rules("library");
        }
    }

    /// Local paths preserve Cargo's current cache and a shared path partitions the checkouts.
    mod cargo_target {
        #[test]
        fn keeps_checkouts_separate() {
            super::super::test_support::target_directories("project");
        }
    }

    mod build_script_out_dirs {
        #![expect(
            clippy::expect_used,
            reason = "fixture directories and Cargo JSON records must initialize cleanly"
        )]
        use super::super::{ArtifactsError, build_script_out_dirs};
        use serde_json::json;
        use std::fs;

        #[test]
        fn collects_deduplicated_local_out_dirs_and_excludes_foreign_and_external_dirs() {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().join("repo");
            let outside = dir.path().join("external");
            let target = root.join("target");
            let local_out_a = target.join("debug/build/demo-a-123/out");
            let local_out_b = target.join("debug/build/demo-b-789/out");
            let foreign_in_target_out = target.join("debug/build/ext-456/out");
            let external_out = outside.join("out");
            fs::create_dir_all(&local_out_a).expect("local out a");
            fs::create_dir_all(&local_out_b).expect("local out b");
            fs::create_dir_all(&foreign_in_target_out).expect("foreign out");
            fs::create_dir_all(&external_out).expect("external out");
            fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("manifest");
            fs::write(outside.join("Cargo.toml"), "[package]\nname = \"ext\"\n")
                .expect("ext manifest");

            let records = vec![
                json!({ "reason": "build-finished", "success": true }),
                json!({
                    "reason": "compiler-artifact",
                    "manifest_path": root.join("Cargo.toml"),
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "missing-manifest-pkg",
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "nonexistent-manifest-pkg",
                    "manifest_path": root.join("missing/Cargo.toml"),
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "demo-a-pkg",
                    "manifest_path": root.join("Cargo.toml"),
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "demo-b-pkg",
                    "manifest_path": root.join("Cargo.toml"),
                }),
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "ext-pkg",
                    "manifest_path": outside.join("Cargo.toml"),
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "demo-a-pkg",
                    "out_dir": local_out_a,
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "demo-b-pkg",
                    "out_dir": local_out_b,
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "demo-a-pkg",
                    "out_dir": local_out_a,
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "demo-a-pkg",
                    "out_dir": "",
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "demo-a-pkg",
                    "out_dir": target.join("debug/build/nonexistent/out"),
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "demo-a-pkg",
                    "out_dir": external_out,
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "ext-pkg",
                    "out_dir": foreign_in_target_out,
                }),
                json!({
                    "reason": "build-script-executed",
                    "out_dir": local_out_a,
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "demo-a-pkg",
                }),
            ];

            let found = build_script_out_dirs(&root, &target, &records).expect("out dirs");
            assert_eq!(
                found,
                vec![
                    local_out_a.canonicalize().expect("canonical local out a"),
                    local_out_b.canonicalize().expect("canonical local out b"),
                ]
            );
        }

        #[test]
        fn rejects_missing_checkout_root_and_target_directory() {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().join("repo");
            let target = root.join("target");
            fs::create_dir_all(&target).expect("target");
            let missing_root = dir.path().join("no_repo");
            assert!(matches!(
                build_script_out_dirs(&missing_root, &target, &[]).expect_err("missing root"),
                ArtifactsError::CheckoutInvalid { path, source }
                    if path == missing_root && !source.to_string().is_empty()
            ));
            let missing_target = root.join("no_target");
            assert!(matches!(
                build_script_out_dirs(&root, &missing_target, &[]).expect_err("missing target"),
                ArtifactsError::CargoTargetResolve { path, source }
                    if path == missing_target && !source.to_string().is_empty()
            ));
        }
    }

    mod build_script_rerun_inputs {
        #![expect(
            clippy::expect_used,
            reason = "fixture build-script output files must initialize cleanly"
        )]
        use super::super::{ArtifactsError, build_script_rerun_inputs};
        use serde_json::json;
        use std::fs;

        #[test]
        fn parses_single_and_double_colon_rerun_directives_and_expands_dirs() {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().join("repo");
            let outside = dir.path().join("outside");
            let target = root.join("target");
            let build_dir = target.join("debug/build/demo-123");
            let out_dir = build_dir.join("out");
            let stdout_build = target.join("debug/build/demo-modern");
            let stdout_out = stdout_build.join("out");
            let foreign_out = outside.join("out");
            let data_dir = root.join("assets");
            fs::create_dir_all(&out_dir).expect("out dir");
            fs::create_dir_all(&stdout_out).expect("stdout out dir");
            fs::create_dir_all(stdout_build.join("run")).expect("run dir");
            fs::create_dir_all(&foreign_out).expect("foreign out");
            fs::create_dir_all(&data_dir).expect("data dir");
            fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("manifest");
            fs::write(outside.join("Cargo.toml"), "[package]\nname = \"ext\"\n")
                .expect("foreign manifest");
            fs::write(root.join("build.rs"), "fn main() {}\n").expect("build.rs");
            fs::write(root.join("modern.rs"), "fn m() {}\n").expect("modern.rs");
            fs::write(root.join("stale.rs"), "fn s() {}\n").expect("stale.rs");
            fs::write(data_dir.join("a.txt"), "alpha").expect("a.txt");
            fs::write(
                build_dir.join("output"),
                "cargo:rerun-if-changed=build.rs\ncargo::rerun-if-changed=assets\ncargo:rerun-if-changed=\ncargo:rustc-env=FOO=bar\n",
            )
            .expect("build script output");
            fs::write(
                stdout_build.join("run/stdout"),
                "cargo::rerun-if-changed=modern.rs\n",
            )
            .expect("modern run/stdout");
            fs::write(
                stdout_build.join("output"),
                "cargo:rerun-if-changed=stale.rs\n",
            )
            .expect("shadowed legacy output");

            let records = vec![
                json!({ "reason": "build-finished", "success": true }),
                json!({ "reason": "compiler-artifact", "manifest_path": root.join("Cargo.toml") }),
                json!({ "reason": "compiler-artifact", "package_id": "missing-manifest-pkg" }),
                json!({ "reason": "compiler-artifact", "package_id": "nonexistent-manifest-pkg", "manifest_path": root.join("missing/Cargo.toml") }),
                json!({ "reason": "compiler-artifact", "package_id": "foreign-pkg", "manifest_path": outside.join("Cargo.toml") }),
                json!({ "reason": "compiler-artifact", "package_id": "demo-pkg", "manifest_path": root.join("Cargo.toml") }),
                json!({ "reason": "build-script-executed", "package_id": "demo-pkg", "out_dir": out_dir }),
                json!({ "reason": "build-script-executed", "package_id": "demo-pkg", "out_dir": stdout_out }),
                json!({ "reason": "build-script-executed", "package_id": "demo-pkg", "out_dir": foreign_out }),
                json!({ "reason": "build-script-executed", "package_id": "foreign-pkg", "out_dir": out_dir }),
                json!({ "reason": "build-script-executed", "out_dir": out_dir }),
                json!({ "reason": "build-script-executed", "package_id": "demo-pkg" }),
            ];

            let inputs = build_script_rerun_inputs(&root, &target, &records).expect("rerun inputs");
            let canon_root = root.canonicalize().expect("canonical root");
            assert_eq!(
                inputs,
                vec![
                    canon_root.join("build.rs"),
                    canon_root.join("assets/a.txt"),
                    canon_root.join("modern.rs"),
                ]
            );
        }

        #[test]
        fn resolves_relative_rerun_directive_against_nested_member_manifest_dir() {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().join("repo");
            let member_dir = root.join("crates/member");
            let target = root.join("target");
            let member_build = target.join("debug/build/member-456");
            let member_out = member_build.join("out");
            fs::create_dir_all(&member_dir).expect("member dir");
            fs::create_dir_all(&member_out).expect("member out dir");
            fs::write(
                member_dir.join("Cargo.toml"),
                "[package]\nname = \"member\"\n",
            )
            .expect("member manifest");
            fs::write(member_dir.join("member.dat"), "member-data").expect("member.dat");
            fs::write(
                member_build.join("output"),
                "cargo:rerun-if-changed=member.dat\n",
            )
            .expect("member output");

            let records = vec![
                json!({
                    "reason": "compiler-artifact",
                    "package_id": "member-pkg",
                    "manifest_path": member_dir.join("Cargo.toml"),
                }),
                json!({
                    "reason": "build-script-executed",
                    "package_id": "member-pkg",
                    "out_dir": member_out,
                }),
            ];
            let inputs = build_script_rerun_inputs(&root, &target, &records).expect("member rerun");
            let canon_root = root.canonicalize().expect("canonical root");
            assert_eq!(inputs, vec![canon_root.join("crates/member/member.dat")]);
        }

        #[test]
        fn rejects_missing_root_target_out_dir_and_output_files() {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().join("repo");
            let target = root.join("target");
            fs::create_dir_all(&target).expect("target");
            fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("manifest");

            let missing_root = dir.path().join("missing_repo");
            assert!(matches!(
                build_script_rerun_inputs(&missing_root, &target, &[]).expect_err("missing root"),
                ArtifactsError::CheckoutInvalid { path, source }
                    if path == missing_root && !source.to_string().is_empty()
            ));
            let missing_target = root.join("missing_target");
            assert!(matches!(
                build_script_rerun_inputs(&root, &missing_target, &[]).expect_err("missing target"),
                ArtifactsError::CargoTargetResolve { path, source }
                    if path == missing_target && !source.to_string().is_empty()
            ));
            let absent_out = target.join("debug/build/demo-123/absent");
            assert!(matches!(
                build_script_rerun_inputs(
                    &root,
                    &target,
                    &[
                        json!({
                            "reason": "compiler-artifact",
                            "package_id": "demo-pkg",
                            "manifest_path": root.join("Cargo.toml"),
                        }),
                        json!({
                            "reason": "build-script-executed",
                            "package_id": "demo-pkg",
                            "out_dir": absent_out,
                        }),
                    ],
                )
                .expect_err("absent out_dir"),
                ArtifactsError::BuildScriptOutDirResolve { path, source }
                    if path == absent_out && !source.to_string().is_empty()
            ));
            let empty_build = target.join("debug/build/demo-empty");
            let empty_out = empty_build.join("out");
            fs::create_dir_all(&empty_out).expect("empty out");
            assert!(matches!(
                build_script_rerun_inputs(
                    &root,
                    &target,
                    &[
                        json!({
                            "reason": "compiler-artifact",
                            "package_id": "demo-pkg",
                            "manifest_path": root.join("Cargo.toml"),
                        }),
                        json!({
                            "reason": "build-script-executed",
                            "package_id": "demo-pkg",
                            "out_dir": empty_out,
                        }),
                    ],
                )
                .expect_err("missing build script output"),
                ArtifactsError::BuildScriptOutputRead { dir: seen, source }
                    if seen == empty_build.canonicalize().expect("canon empty build")
                        && !source.to_string().is_empty()
            ));
        }
    }

    mod local_artifacts {
        #![expect(
            clippy::expect_used,
            reason = "fixture manifests and artifact JSON records must initialize cleanly"
        )]
        use super::super::{ArtifactFreshness, ArtifactsError, DepfileState, local_artifacts};
        use serde_json::json;
        use std::fs;
        use std::path::PathBuf;

        #[test]
        fn collects_local_artifacts_with_complete_fields_and_skips_unrelated_and_external() {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().join("repo");
            let outside = dir.path().join("other");
            let deps_dir = root.join("target/debug/deps");
            let debug_dir = root.join("target/debug");
            fs::create_dir_all(&deps_dir).expect("deps");
            fs::create_dir_all(&outside).expect("other");
            fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("manifest");
            fs::write(outside.join("Cargo.toml"), "[package]\nname = \"other\"\n")
                .expect("other manifest");
            let canon_manifest = root.join("Cargo.toml").canonicalize().expect("canon");

            let rlib = deps_dir.join("libdemo-deadbeef.rlib");
            let rlib_dep = deps_dir.join("demo-deadbeef.d");
            fs::write(&rlib_dep, format!("{}: src/lib.rs\n", rlib_dep.display())).expect("dep");

            let missing_rlib = deps_dir.join("libabsent-cafe.rlib");
            let missing_dep = deps_dir.join("absent-cafe.d");

            let top_bin = debug_dir.join("demo");
            let hashed_bin = deps_dir.join("demo-0123");
            let hashed_bin_dep = deps_dir.join("demo-0123.d");
            fs::write(&top_bin, b"binary-bytes").expect("top bin");
            fs::write(&hashed_bin, b"binary-bytes").expect("hashed bin");
            fs::write(
                &hashed_bin_dep,
                format!("{}: src/main.rs\n", hashed_bin_dep.display()),
            )
            .expect("hashed bin dep");

            let records = vec![
                json!({ "reason": "build-finished", "success": true }),
                json!({
                    "reason": "compiler-artifact",
                    "manifest_path": root.join("Cargo.toml"),
                    "fresh": true,
                    "filenames": [rlib],
                }),
                json!({
                    "reason": "compiler-artifact",
                    "manifest_path": root.join("Cargo.toml"),
                    "fresh": false,
                    "filenames": [missing_rlib],
                }),
                json!({
                    "reason": "compiler-artifact",
                    "manifest_path": root.join("Cargo.toml"),
                    "fresh": false,
                    "filenames": [top_bin],
                }),
                json!({
                    "reason": "compiler-artifact",
                    "manifest_path": outside.join("Cargo.toml"),
                    "fresh": false,
                    "filenames": [outside.join("target/debug/deps/libother-1234.rlib")],
                }),
            ];

            let locals = local_artifacts(&root, &records).expect("local artifacts");
            assert_eq!(locals.len(), 3);
            let first = locals.first().expect("first local artifact");
            assert_eq!(first.freshness, ArtifactFreshness::Cached);
            assert_eq!(
                first.depfile,
                DepfileState::Present {
                    depfile: rlib_dep.clone(),
                    rule_target: rlib_dep,
                }
            );
            assert_eq!(first.filenames, vec![rlib]);
            assert_eq!(first.extra_outputs, Vec::<PathBuf>::new());
            assert_eq!(first.manifest_path, canon_manifest);

            let second = locals.get(1).expect("second local artifact");
            assert_eq!(second.freshness, ArtifactFreshness::Rebuilt);
            assert_eq!(second.depfile, DepfileState::Missing(missing_dep));
            assert_eq!(second.filenames, vec![missing_rlib]);
            assert_eq!(second.extra_outputs, Vec::<PathBuf>::new());
            assert_eq!(second.manifest_path, canon_manifest);

            let third = locals.get(2).expect("third local artifact");
            assert_eq!(third.freshness, ArtifactFreshness::Rebuilt);
            assert_eq!(
                third.depfile,
                DepfileState::Present {
                    depfile: hashed_bin_dep.clone(),
                    rule_target: hashed_bin_dep,
                }
            );
            assert_eq!(third.filenames, vec![top_bin]);
            assert_eq!(third.extra_outputs, vec![hashed_bin]);
            assert_eq!(third.manifest_path, canon_manifest);
        }

        #[test]
        fn rejects_build_script_depfile_directory_as_ambiguous() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().join("repo");
            let build_dir = root.join("target/debug/build/demo-0123");
            fs::create_dir_all(build_dir.join("spurious.d")).expect("spurious .d dir");
            fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("manifest");
            let build_bin = build_dir.join("build-script-build");
            fs::write(&build_bin, b"build-script").expect("build script");
            assert!(matches!(
                local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": root.join("Cargo.toml"),
                        "fresh": false,
                        "filenames": [build_bin],
                    })],
                )
                .expect_err("directory ending in .d must not construct DepfileState::Present"),
                ArtifactsError::BuildScriptDepfileAmbiguous { dir } if dir == build_dir
            ));
        }

        #[test]
        fn rejects_invalid_or_incomplete_local_artifact_records() {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().join("repo");
            fs::create_dir_all(&root).expect("repo");
            let manifest = root.join("Cargo.toml");
            fs::write(&manifest, "[package]\nname = \"demo\"\n").expect("manifest");
            let missing_root = dir.path().join("no_such_repo");
            assert!(matches!(
                local_artifacts(&missing_root, &[]).expect_err("missing root"),
                ArtifactsError::CheckoutInvalid { path, source }
                    if path == missing_root && !source.to_string().is_empty()
            ));
            assert!(matches!(
                local_artifacts(&root, &[json!({ "reason": "compiler-artifact" })])
                    .expect_err("missing manifest"),
                ArtifactsError::ManifestPathMissing
            ));
            assert!(matches!(
                local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": "Cargo.toml",
                        "fresh": true,
                        "filenames": [],
                    })],
                )
                .expect_err("relative manifest"),
                ArtifactsError::ManifestPathRelative { manifest: raw } if raw == "Cargo.toml"
            ));
            let nonexistent_manifest = root.join("missing/Cargo.toml");
            assert!(matches!(
                local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": nonexistent_manifest,
                    })],
                )
                .expect_err("nonexistent manifest"),
                ArtifactsError::ManifestResolve { manifest: seen, source }
                    if seen == nonexistent_manifest.to_string_lossy()
                        && !source.to_string().is_empty()
            ));
            assert!(matches!(
                local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": manifest,
                    })],
                )
                .expect_err("missing fresh"),
                ArtifactsError::ArtifactFreshnessMissing
            ));
        }

        #[test]
        fn rejects_missing_or_invalid_local_artifact_filenames() {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().join("repo");
            fs::create_dir_all(&root).expect("repo");
            let manifest = root.join("Cargo.toml");
            fs::write(&manifest, "[package]\nname = \"demo\"\n").expect("manifest");

            assert!(matches!(
                local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": manifest,
                        "fresh": true,
                    })],
                )
                .expect_err("missing filenames"),
                ArtifactsError::ArtifactFilenamesMissing
            ));
            assert!(matches!(
                local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": manifest,
                        "fresh": true,
                        "filenames": "not-an-array",
                    })],
                )
                .expect_err("non-array filenames"),
                ArtifactsError::LocalFilenamesMissing
            ));
            assert!(matches!(
                local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": manifest,
                        "fresh": true,
                        "filenames": [root.join("target/debug/deps/libdemo-1.rlib"), false],
                    })],
                )
                .expect_err("non-string filename entry"),
                ArtifactsError::InvalidArtifactFilename
            ));
            assert!(matches!(
                local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": manifest,
                        "fresh": true,
                        "filenames": [],
                    })],
                )
                .expect_err("empty filenames"),
                ArtifactsError::HashedOutputMissing
            ));
        }
    }

    /// Accessors for `CargoTargetDirs` produced by `cargo_target`.
    mod cargo_target_dirs {
        mod configured {
            #![expect(
                clippy::expect_used,
                reason = "temporary checkout directories must resolve through cargo_target"
            )]
            use super::super::super::cargo_target;
            use std::fs;

            #[test]
            fn returns_canonical_configured_directory_distinct_from_shared_effective_dir() {
                let dir = tempfile::tempdir().expect("tempdir");
                let root = dir.path().join("repo");
                let shared = dir.path().join("shared-target");
                fs::create_dir_all(&root).expect("mkdir root");
                fs::create_dir_all(&shared).expect("mkdir shared");
                let expected = shared.canonicalize().expect("canon shared");
                let dirs = cargo_target(&root, &shared).expect("cargo_target");
                assert_eq!(dirs.configured(), expected.as_path());
                assert_ne!(dirs.configured(), dirs.effective());
            }
        }

        mod effective {
            #![expect(
                clippy::expect_used,
                reason = "temporary checkout directories must resolve through cargo_target"
            )]
            use super::super::super::cargo_target;
            use std::fs;

            #[test]
            fn returns_partitioned_effective_directory_under_shared_target() {
                let dir = tempfile::tempdir().expect("tempdir");
                let root = dir.path().join("repo");
                let shared = dir.path().join("shared-target");
                fs::create_dir_all(&root).expect("mkdir root");
                fs::create_dir_all(&shared).expect("mkdir shared");
                let canonical_root = root.canonicalize().expect("canon root");
                let expected_configured = shared.canonicalize().expect("canon shared");
                let dirs = cargo_target(&root, &shared).expect("cargo_target");
                assert_eq!(dirs.configured(), expected_configured.as_path());
                assert!(
                    dirs.effective()
                        .starts_with(expected_configured.join("rti-checkouts"))
                );
                assert_ne!(dirs.effective(), canonical_root.join("target").as_path());
            }
        }
    }

    /// Unit tests for `DepfileState` accessors.
    mod depfile_state {
        mod path {
            use super::super::super::DepfileState;
            use std::path::{Path, PathBuf};

            #[test]
            fn returns_depfile_path_for_both_variants() {
                let missing = DepfileState::Missing(PathBuf::from("missing.d"));
                let present = DepfileState::Present {
                    depfile: PathBuf::from("present.d"),
                    rule_target: PathBuf::from("present.rlib"),
                };
                assert_eq!(missing.path(), Path::new("missing.d"));
                assert_eq!(present.path(), Path::new("present.d"));
            }
        }

        mod present {
            use super::super::super::DepfileState;
            use std::path::{Path, PathBuf};

            #[test]
            fn returns_depfile_and_rule_target_only_when_present() {
                let missing = DepfileState::Missing(PathBuf::from("missing.d"));
                let present = DepfileState::Present {
                    depfile: PathBuf::from("present.d"),
                    rule_target: PathBuf::from("target.rlib"),
                };
                assert_eq!(missing.present(), None);
                assert_eq!(
                    present.present(),
                    Some((Path::new("present.d"), Path::new("target.rlib")))
                );
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    /// Path ownership is independent of the library or binary name.
    mod validate_cached_targets {
        use proptest::test_runner::{Config, FileFailurePersistence};

        proptest::proptest! {
            #![proptest_config(Config {
                cases:8,
                failure_persistence:Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                ..Config::default()
            })]
            #[test]
            fn verifies_each_generated_dependency(name in "lib[a-z]{1,8}") {
                super::super::test_support::cached_rules(&name);
            }
        }
    }

    /// Generated path names give distinct owners of the shared Cargo cache.
    mod cargo_target {
        use proptest::test_runner::{Config, FileFailurePersistence};

        proptest::proptest! {
            #![proptest_config(Config {
                cases: 8,
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                ..Config::default()
            })]
            #[test]
            fn separates_generated_roots(name in "project[a-z]{1,9}") {
                super::super::test_support::target_directories(&name);
            }
        }
    }

    mod build_script_out_dirs {
        #![expect(
            clippy::expect_used,
            reason = "generated ASCII names create valid temporary build-script directories"
        )]
        use super::super::{ArtifactsError, build_script_out_dirs};
        use proptest::prelude::*;
        use proptest::test_runner::{Config, FileFailurePersistence};
        use serde_json::json;
        use std::fs;

        proptest! {
            #![proptest_config(Config {
                cases: 8,
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                ..Config::default()
            })]
            #[test]
            fn returns_only_canonical_local_out_dir_excluding_distinct_foreign_out_dir(
                pkg in "[a-z]{2,8}",
                hash in "[a-f0-9]{6}",
            ) {
                let dir = tempfile::tempdir().expect("tempdir");
                let root = dir.path().join("repo");
                let outside = dir.path().join("outside");
                let target = root.join("target");
                let out_dir_a = target.join(format!("debug/build/{pkg}-a-{hash}/out"));
                let out_dir_b = target.join(format!("debug/build/{pkg}-b-{hash}/out"));
                let foreign_out = target.join(format!("debug/build/ext-{hash}/out"));
                let external_out = outside.join("out");
                fs::create_dir_all(&out_dir_a).expect("mkdir out a");
                fs::create_dir_all(&out_dir_b).expect("mkdir out b");
                fs::create_dir_all(&foreign_out).expect("mkdir foreign out");
                fs::create_dir_all(&external_out).expect("mkdir external out");
                fs::write(root.join("Cargo.toml"), "[package]\n").expect("manifest");
                fs::write(outside.join("Cargo.toml"), "[package]\n").expect("foreign manifest");
                let pkg_b = format!("{pkg}-b");

                let records = vec![
                    json!({ "reason": "build-finished", "success": true }),
                    json!({
                        "reason": "compiler-artifact",
                        "manifest_path": root.join("Cargo.toml"),
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": "missing-manifest-pkg",
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": "nonexistent-manifest-pkg",
                        "manifest_path": root.join("missing/Cargo.toml"),
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": pkg,
                        "manifest_path": root.join("Cargo.toml"),
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": pkg_b,
                        "manifest_path": root.join("Cargo.toml"),
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": "foreign-pkg",
                        "manifest_path": outside.join("Cargo.toml"),
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": pkg,
                        "out_dir": out_dir_a,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": pkg_b,
                        "out_dir": out_dir_b,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": pkg,
                        "out_dir": out_dir_a,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": pkg,
                        "out_dir": "",
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": pkg,
                        "out_dir": target.join(format!("debug/build/nonexistent-{hash}/out")),
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": pkg,
                        "out_dir": external_out,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": "foreign-pkg",
                        "out_dir": foreign_out,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "out_dir": out_dir_a,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": pkg,
                    }),
                ];
                let found = build_script_out_dirs(&root, &target, &records).expect("out dirs");
                prop_assert_eq!(
                    found,
                    vec![
                        out_dir_a.canonicalize().expect("canonical out a"),
                        out_dir_b.canonicalize().expect("canonical out b"),
                    ]
                );

                let missing_root = dir.path().join(format!("missing_root_{pkg}"));
                let root_err =
                    build_script_out_dirs(&missing_root, &target, &[]).expect_err("missing root");
                let is_root_err = matches!(
                    root_err,
                    ArtifactsError::CheckoutInvalid { path, source }
                        if path == missing_root && !source.to_string().is_empty()
                );
                prop_assert!(is_root_err);

                let missing_target = root.join(format!("missing_target_{pkg}"));
                let target_err =
                    build_script_out_dirs(&root, &missing_target, &[]).expect_err("missing target");
                let is_target_err = matches!(
                    target_err,
                    ArtifactsError::CargoTargetResolve { path, source }
                        if path == missing_target && !source.to_string().is_empty()
                );
                prop_assert!(is_target_err);
            }
        }
    }

    mod build_script_rerun_inputs {
        #![expect(
            clippy::expect_used,
            reason = "generated ASCII filenames create valid temporary rerun-if-changed fixtures"
        )]
        use super::super::{ArtifactsError, build_script_rerun_inputs};
        use proptest::prelude::*;
        use proptest::test_runner::{Config, FileFailurePersistence};
        use serde_json::json;
        use std::fs;

        proptest! {
            #![proptest_config(Config {
                cases: 8,
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                ..Config::default()
            })]
            #[test]
            fn resolves_generated_rerun_file_and_dir_ignoring_foreign_and_non_rerun_lines(
                file in "[a-z]{2,8}\\.dat",
                sub_dir in "dir_[a-z]{1,6}",
                sub_file in "[a-z]{2,6}\\.txt",
            ) {
                let dir = tempfile::tempdir().expect("tempdir");
                let root = dir.path().join("repo");
                let member_dir = root.join("crates/member");
                let outside = dir.path().join("outside");
                let target = root.join("target");
                let build_dir = target.join("debug/build/demo-1");
                let out_dir = build_dir.join("out");
                let modern_build = target.join("debug/build/demo-modern");
                let modern_out = modern_build.join("out");
                let member_build = target.join("debug/build/member-1");
                let member_out = member_build.join("out");
                let external_out = outside.join("out");
                let asset_dir = root.join(&sub_dir);
                fs::create_dir_all(&member_dir).expect("mkdir member");
                fs::create_dir_all(&out_dir).expect("mkdir out");
                fs::create_dir_all(&modern_out).expect("mkdir modern out");
                fs::create_dir_all(modern_build.join("run")).expect("mkdir run");
                fs::create_dir_all(&member_out).expect("mkdir member out");
                fs::create_dir_all(&external_out).expect("mkdir external out");
                fs::create_dir_all(&asset_dir).expect("mkdir asset dir");
                fs::write(root.join("Cargo.toml"), "[package]\n").expect("manifest");
                fs::write(member_dir.join("Cargo.toml"), "[package]\n").expect("member manifest");
                fs::write(outside.join("Cargo.toml"), "[package]\n").expect("foreign manifest");
                fs::write(root.join(&file), b"payload").expect("data file");
                let modern_file = format!("modern_{file}");
                let shadowed_file = format!("stale_{file}");
                let member_file = format!("member_{file}");
                fs::write(root.join(&modern_file), b"modern").expect("modern file");
                fs::write(root.join(&shadowed_file), b"stale").expect("stale file");
                fs::write(member_dir.join(&member_file), b"member").expect("member file");
                fs::write(asset_dir.join(&sub_file), b"nested").expect("nested file");
                fs::write(
                    build_dir.join("output"),
                    format!(
                        "cargo:rerun-if-changed={file}\ncargo::rerun-if-changed={sub_dir}\ncargo:rerun-if-changed=\ncargo:rustc-env=K=V\n"
                    ),
                )
                .expect("output");
                fs::write(
                    modern_build.join("run/stdout"),
                    format!("cargo::rerun-if-changed={modern_file}\n"),
                )
                .expect("run/stdout");
                fs::write(
                    modern_build.join("output"),
                    format!("cargo:rerun-if-changed={shadowed_file}\n"),
                )
                .expect("shadowed output");
                fs::write(
                    member_build.join("output"),
                    format!("cargo:rerun-if-changed={member_file}\n"),
                )
                .expect("member output");

                let records = vec![
                    json!({ "reason": "build-finished", "success": true }),
                    json!({
                        "reason": "compiler-artifact",
                        "manifest_path": root.join("Cargo.toml"),
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": "missing-manifest-pkg",
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": "nonexistent-manifest-pkg",
                        "manifest_path": root.join("missing/Cargo.toml"),
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": "demo",
                        "manifest_path": root.join("Cargo.toml"),
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": "member",
                        "manifest_path": member_dir.join("Cargo.toml"),
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "package_id": "foreign",
                        "manifest_path": outside.join("Cargo.toml"),
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": "demo",
                        "out_dir": out_dir,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": "demo",
                        "out_dir": modern_out,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": "member",
                        "out_dir": member_out,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": "demo",
                        "out_dir": external_out,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": "foreign",
                        "out_dir": out_dir,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "out_dir": out_dir,
                    }),
                    json!({
                        "reason": "build-script-executed",
                        "package_id": "demo",
                    }),
                ];
                let inputs = build_script_rerun_inputs(&root, &target, &records).expect("inputs");
                let canon_root = root.canonicalize().expect("canonical root");
                prop_assert_eq!(
                    inputs,
                    vec![
                        canon_root.join(&file),
                        canon_root.join(&sub_dir).join(&sub_file),
                        canon_root.join(&modern_file),
                        canon_root.join("crates/member").join(&member_file),
                    ]
                );

                let missing_root = dir.path().join(format!("missing_{sub_dir}"));
                let root_err =
                    build_script_rerun_inputs(&missing_root, &target, &[]).expect_err("root");
                let is_root = matches!(
                    root_err,
                    ArtifactsError::CheckoutInvalid { path, source }
                        if path == missing_root && !source.to_string().is_empty()
                );
                prop_assert!(is_root);

                let missing_target = root.join(format!("missing_target_{sub_dir}"));
                let target_err =
                    build_script_rerun_inputs(&root, &missing_target, &[]).expect_err("target");
                let is_target = matches!(
                    target_err,
                    ArtifactsError::CargoTargetResolve { path, source }
                        if path == missing_target && !source.to_string().is_empty()
                );
                prop_assert!(is_target);

                let absent_out = target.join(format!("debug/build/absent_{sub_dir}/out"));
                let out_err = build_script_rerun_inputs(
                    &root,
                    &target,
                    &[
                        json!({
                            "reason": "compiler-artifact",
                            "package_id": "demo",
                            "manifest_path": root.join("Cargo.toml"),
                        }),
                        json!({
                            "reason": "build-script-executed",
                            "package_id": "demo",
                            "out_dir": absent_out,
                        }),
                    ],
                )
                .expect_err("absent out_dir");
                let is_out = matches!(
                    out_err,
                    ArtifactsError::BuildScriptOutDirResolve { path, source }
                        if path == absent_out && !source.to_string().is_empty()
                );
                prop_assert!(is_out);

                let empty_build = target.join(format!("debug/build/empty_{sub_dir}"));
                let empty_out = empty_build.join("out");
                fs::create_dir_all(&empty_out).expect("mkdir empty out");
                let read_err = build_script_rerun_inputs(
                    &root,
                    &target,
                    &[
                        json!({
                            "reason": "compiler-artifact",
                            "package_id": "demo",
                            "manifest_path": root.join("Cargo.toml"),
                        }),
                        json!({
                            "reason": "build-script-executed",
                            "package_id": "demo",
                            "out_dir": empty_out,
                        }),
                    ],
                )
                .expect_err("missing output");
                let canon_empty = empty_build.canonicalize().expect("canon empty");
                let is_read = matches!(
                    read_err,
                    ArtifactsError::BuildScriptOutputRead { dir: seen, source }
                        if seen == canon_empty && !source.to_string().is_empty()
                );
                prop_assert!(is_read);
            }
        }
    }

    mod local_artifacts {
        #![expect(
            clippy::expect_used,
            reason = "generated crate names form valid temporary artifact fixtures"
        )]
        use super::super::{ArtifactFreshness, ArtifactsError, DepfileState, local_artifacts};
        use proptest::prelude::*;
        use proptest::test_runner::{Config, FileFailurePersistence};
        use serde_json::json;
        use std::fs;
        use std::path::PathBuf;

        proptest! {
            #![proptest_config(Config {
                cases: 8,
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                ..Config::default()
            })]
            #[test]
            fn collects_local_artifacts_with_depfile_presence_and_companion_outputs(
                crate_name in "pkg_[a-z]{1,6}",
                hash in "[a-f0-9]{8}",
                fresh in any::<bool>(),
                rlib_dep_exists in any::<bool>(),
                bin_dep_exists in any::<bool>(),
            ) {
                let dir = tempfile::tempdir().expect("tempdir");
                let root = dir.path().join("repo");
                let outside = dir.path().join("outside");
                let deps_dir = root.join("target/debug/deps");
                let debug_dir = root.join("target/debug");
                fs::create_dir_all(&deps_dir).expect("mkdir deps");
                fs::create_dir_all(&outside).expect("mkdir outside");
                fs::write(root.join("Cargo.toml"), "[package]\n").expect("manifest");
                fs::write(outside.join("Cargo.toml"), "[package]\n").expect("outside manifest");
                let canon_manifest = root.join("Cargo.toml").canonicalize().expect("canon");

                let rlib = deps_dir.join(format!("lib{crate_name}-{hash}.rlib"));
                let expected_dep = deps_dir.join(format!("{crate_name}-{hash}.d"));
                if rlib_dep_exists {
                    fs::write(&expected_dep, format!("{}: src/lib.rs\n", expected_dep.display()))
                        .expect("write rlib depfile");
                }
                let bin_name = format!("cli_{crate_name}");
                let top_bin = debug_dir.join(&bin_name);
                let hashed_bin = deps_dir.join(format!("{bin_name}-{hash}"));
                let hashed_dep = deps_dir.join(format!("{bin_name}-{hash}.d"));
                fs::write(&top_bin, b"bin").expect("top bin");
                fs::write(&hashed_bin, b"bin").expect("hashed bin");
                if bin_dep_exists {
                    fs::write(&hashed_dep, format!("{}: src/main.rs\n", hashed_dep.display()))
                        .expect("write bin depfile");
                }

                let records = vec![
                    json!({ "reason": "build-finished", "success": true }),
                    json!({
                        "reason": "compiler-artifact",
                        "manifest_path": root.join("Cargo.toml"),
                        "fresh": fresh,
                        "filenames": [rlib],
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "manifest_path": root.join("Cargo.toml"),
                        "fresh": false,
                        "filenames": [top_bin],
                    }),
                    json!({
                        "reason": "compiler-artifact",
                        "manifest_path": outside.join("Cargo.toml"),
                        "fresh": true,
                        "filenames": [outside.join("target/debug/deps/libext-1.rlib")],
                    }),
                ];
                let locals = local_artifacts(&root, &records).expect("locals");
                prop_assert_eq!(locals.len(), 2);
                let first = locals.first().expect("rlib artifact");
                let expected_freshness = if fresh {
                    ArtifactFreshness::Cached
                } else {
                    ArtifactFreshness::Rebuilt
                };
                let expected_rlib_dep = if rlib_dep_exists {
                    DepfileState::Present {
                        depfile: expected_dep.clone(),
                        rule_target: expected_dep,
                    }
                } else {
                    DepfileState::Missing(expected_dep)
                };
                prop_assert_eq!(first.freshness, expected_freshness);
                prop_assert_eq!(&first.depfile, &expected_rlib_dep);
                prop_assert_eq!(&first.filenames, &vec![rlib]);
                prop_assert_eq!(&first.extra_outputs, &Vec::<PathBuf>::new());
                prop_assert_eq!(&first.manifest_path, &canon_manifest);

                let second = locals.get(1).expect("bin artifact");
                let expected_bin_dep = if bin_dep_exists {
                    DepfileState::Present {
                        depfile: hashed_dep.clone(),
                        rule_target: hashed_dep,
                    }
                } else {
                    DepfileState::Missing(hashed_dep)
                };
                prop_assert_eq!(second.freshness, ArtifactFreshness::Rebuilt);
                prop_assert_eq!(&second.depfile, &expected_bin_dep);
                prop_assert_eq!(&second.filenames, &vec![top_bin]);
                prop_assert_eq!(&second.extra_outputs, &vec![hashed_bin]);
                prop_assert_eq!(&second.manifest_path, &canon_manifest);
            }

            #[test]
            fn rejects_malformed_or_relative_manifest_records(
                rel_manifest in "[a-z]{2,8}/Cargo\\.toml",
            ) {
                let dir = tempfile::tempdir().expect("tempdir");
                let root = dir.path().join("repo");
                fs::create_dir_all(&root).expect("mkdir");
                let manifest = root.join("Cargo.toml");
                fs::write(&manifest, "[package]\n").expect("manifest");
                let rel_err = local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": rel_manifest,
                        "fresh": true,
                        "filenames": [],
                    })],
                )
                .expect_err("relative manifest rejected");
                let is_rel = matches!(
                    rel_err,
                    ArtifactsError::ManifestPathRelative { manifest: seen } if seen == rel_manifest
                );
                prop_assert!(is_rel);
                let missing_manifest_err =
                    local_artifacts(&root, &[json!({ "reason": "compiler-artifact" })])
                        .expect_err("missing manifest");
                let is_missing_manifest =
                    matches!(missing_manifest_err, ArtifactsError::ManifestPathMissing);
                prop_assert!(is_missing_manifest);

                let missing_fresh_err = local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": manifest,
                    })],
                )
                .expect_err("missing fresh");
                let is_missing_fresh =
                    matches!(missing_fresh_err, ArtifactsError::ArtifactFreshnessMissing);
                prop_assert!(is_missing_fresh);

                let missing_filenames_err = local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": manifest,
                        "fresh": true,
                    })],
                )
                .expect_err("missing filenames");
                let is_missing_filenames = matches!(
                    missing_filenames_err,
                    ArtifactsError::ArtifactFilenamesMissing
                );
                prop_assert!(is_missing_filenames);

                let bad_filenames_err = local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": manifest,
                        "fresh": true,
                        "filenames": "bad",
                    })],
                )
                .expect_err("non-array filenames");
                let is_bad_filenames =
                    matches!(bad_filenames_err, ArtifactsError::LocalFilenamesMissing);
                prop_assert!(is_bad_filenames);

                let non_str_err = local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": manifest,
                        "fresh": true,
                        "filenames": [root.join("target/debug/deps/libdemo-1.rlib"), false],
                    })],
                )
                .expect_err("non-string filename");
                let is_non_str =
                    matches!(non_str_err, ArtifactsError::InvalidArtifactFilename);
                prop_assert!(is_non_str);

                let missing_root = dir.path().join("no_such_repo");
                let root_err = local_artifacts(&missing_root, &[]).expect_err("missing root");
                let is_root = matches!(
                    root_err,
                    ArtifactsError::CheckoutInvalid { path, source }
                        if path == missing_root && !source.to_string().is_empty()
                );
                prop_assert!(is_root);

                let nonexistent_manifest = root.join("missing/Cargo.toml");
                let resolve_err = local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": nonexistent_manifest,
                    })],
                )
                .expect_err("nonexistent manifest");
                let is_resolve = matches!(
                    resolve_err,
                    ArtifactsError::ManifestResolve { manifest: seen, source }
                        if seen == nonexistent_manifest.to_string_lossy()
                            && !source.to_string().is_empty()
                );
                prop_assert!(is_resolve);

                let empty_files_err = local_artifacts(
                    &root,
                    &[json!({
                        "reason": "compiler-artifact",
                        "manifest_path": manifest,
                        "fresh": true,
                        "filenames": [],
                    })],
                )
                .expect_err("empty filenames");
                let is_empty_files =
                    matches!(empty_files_err, ArtifactsError::HashedOutputMissing);
                prop_assert!(is_empty_files);
            }
        }
    }

    /// Property tests for `CargoTargetDirs` accessors via `cargo_target`.
    mod cargo_target_dirs {
        mod configured {
            #![expect(
                clippy::expect_used,
                reason = "generated directory names resolve cleanly through cargo_target"
            )]
            use super::super::super::cargo_target;
            use proptest::prelude::*;
            use proptest::test_runner::{Config, FileFailurePersistence};
            use std::fs;

            proptest! {
                #![proptest_config(Config {
                    cases: 16,
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                    ..Config::default()
                })]
                #[test]
                fn matches_canonical_configured_target(
                    repo_name in "repo_[a-z]{1,6}",
                    target_name in "target_[a-z]{1,6}",
                ) {
                    let dir = tempfile::tempdir().expect("tempdir");
                    let root = dir.path().join(&repo_name);
                    let shared = dir.path().join(&target_name);
                    fs::create_dir_all(&root).expect("mkdir root");
                    fs::create_dir_all(&shared).expect("mkdir shared");
                    let expected = shared.canonicalize().expect("canon shared");
                    let dirs = cargo_target(&root, &shared).expect("cargo_target");
                    prop_assert_eq!(dirs.configured(), expected.as_path());
                }
            }
        }

        mod effective {
            #![expect(
                clippy::expect_used,
                reason = "generated directory names resolve cleanly through cargo_target"
            )]
            use super::super::super::cargo_target;
            use proptest::prelude::*;
            use proptest::test_runner::{Config, FileFailurePersistence};
            use std::fs;

            proptest! {
                #![proptest_config(Config {
                    cases: 16,
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                    ..Config::default()
                })]
                #[test]
                fn partitions_shared_target_and_preserves_local_target(
                    repo_name in "repo_[a-z]{1,6}",
                    target_name in "target_[a-z]{1,6}",
                ) {
                    let dir = tempfile::tempdir().expect("tempdir");
                    let root = dir.path().join(&repo_name);
                    let local = root.join("target");
                    let shared = dir.path().join(&target_name);
                    fs::create_dir_all(&local).expect("mkdir local");
                    fs::create_dir_all(&shared).expect("mkdir shared");
                    let local_dirs = cargo_target(&root, &local).expect("local cargo_target");
                    prop_assert_eq!(local_dirs.effective(), local_dirs.configured());
                    let shared_dirs = cargo_target(&root, &shared).expect("shared cargo_target");
                    prop_assert!(
                        shared_dirs
                            .effective()
                            .starts_with(shared_dirs.configured().join("rti-checkouts"))
                    );
                }
            }
        }
    }

    /// Property tests for `DepfileState` accessors.
    mod depfile_state {
        mod path {
            use super::super::super::DepfileState;
            use proptest::prelude::*;
            use proptest::test_runner::{Config, FileFailurePersistence};
            use std::path::{Path, PathBuf};

            proptest! {
                #![proptest_config(Config {
                    cases: 32,
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                    ..Config::default()
                })]
                #[test]
                fn preserves_depfile_path_across_variants(
                    depfile in "[a-z]{1,8}\\.d",
                    rule_target in "[a-z]{1,8}\\.rlib",
                ) {
                    let missing = DepfileState::Missing(PathBuf::from(&depfile));
                    let present = DepfileState::Present {
                        depfile: PathBuf::from(&depfile),
                        rule_target: PathBuf::from(&rule_target),
                    };
                    prop_assert_eq!(missing.path(), Path::new(&depfile));
                    prop_assert_eq!(present.path(), Path::new(&depfile));
                }
            }
        }

        mod present {
            use super::super::super::DepfileState;
            use proptest::prelude::*;
            use proptest::test_runner::{Config, FileFailurePersistence};
            use std::path::{Path, PathBuf};

            proptest! {
                #![proptest_config(Config {
                    cases: 32,
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                    ..Config::default()
                })]
                #[test]
                fn returns_present_pair_or_none_when_missing(
                    depfile in "[a-z]{1,8}\\.d",
                    rule_target in "[a-z]{1,8}\\.rlib",
                ) {
                    let missing = DepfileState::Missing(PathBuf::from(&depfile));
                    let present = DepfileState::Present {
                        depfile: PathBuf::from(&depfile),
                        rule_target: PathBuf::from(&rule_target),
                    };
                    prop_assert_eq!(missing.present(), None);
                    prop_assert_eq!(
                        present.present(),
                        Some((Path::new(&depfile), Path::new(&rule_target)))
                    );
                }
            }
        }
    }
}
