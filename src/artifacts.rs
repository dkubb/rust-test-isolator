//! Checkout ownership of compiled Cargo artifacts.

use std::io;
use std::path::{Path, PathBuf, StripPrefixError};

/// Failure resolving Cargo target directories or validating cached local Cargo artifacts.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
#[expect(
    clippy::module_name_repetitions,
    reason = "ArtifactsError is the public module error type"
)]
pub enum ArtifactsError {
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

/// Candidate `(depfile, rule_target, companion_outputs, depfile_missing)` for a top-level binary.
type TopLevelBinDep = (PathBuf, PathBuf, Vec<PathBuf>, bool);

/// Metadata for one local workspace `compiler-artifact` reported by Cargo.
#[derive(Debug)]
pub(crate) struct LocalArtifact {
    /// Rustc or Cargo dep-info file listing every compile-time input for this artifact.
    pub depfile: PathBuf,
    /// Whether the expected dep-info file was absent on disk (forcing stale-cache refresh).
    pub depfile_missing: bool,
    /// Additional companion outputs (for example `build/<pkg>/<hash>/out/<bin>`) tied to this artifact.
    pub extra_outputs: Vec<PathBuf>,
    /// All output filenames emitted by Cargo for this artifact.
    pub filenames: Vec<PathBuf>,
    /// Whether Cargo reused this artifact from cache without recompiling.
    pub fresh: bool,
    /// Owning package manifest path (`Cargo.toml`) inside the checkout.
    pub manifest_path: PathBuf,
    /// Left-hand side target path expected in `depfile`'s dependency rule.
    pub rule_target: PathBuf,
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
pub fn cargo_target(root: &Path, configured: &Path) -> Result<(PathBuf, PathBuf), ArtifactsError> {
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
    Ok((resolved, effective))
}

/// Locate the dep-info file for a top-level binary artifact (`target/<profile>/<bin>`), supporting
/// both classic Cargo (`<bin>.d` / `deps/<bin>-*.d`) and Cargo's per-unit `build/<pkg>/<hash>/out/<bin>.d`,
/// including crate-normalized (`-` -> `_`) binary names.
#[expect(
    clippy::question_mark_used,
    clippy::single_call_fn,
    reason = "isolate top-level binary depfile lookup across Cargo target directory layouts"
)]
fn find_top_level_bin_depfile(path: &Path) -> Option<TopLevelBinDep> {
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
    let mut missing_fallback: Option<TopLevelBinDep> = None;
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
                        let dep = out_dir.join(format!("{}.d", variant.1));
                        let mut extras = vec![candidate_bin];
                        if direct.is_file() {
                            extras.push(direct.clone());
                        }
                        if dep.is_file() {
                            return Some((dep.clone(), dep, extras, false));
                        }
                        if missing_fallback.is_none() {
                            missing_fallback = Some((dep.clone(), dep, extras, true));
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
                let dep = deps_dir.join(format!("{cand_stem}.d"));
                let mut extras = vec![candidate_bin];
                if direct.is_file() {
                    extras.push(direct.clone());
                }
                if dep.is_file() {
                    return Some((dep.clone(), dep, extras, false));
                }
                if missing_fallback.is_none() {
                    missing_fallback = Some((dep.clone(), dep, extras, true));
                }
            }
        }
    }
    if missing_fallback.is_some() {
        return missing_fallback;
    }
    if direct.is_file() {
        return Some((direct, path.to_path_buf(), Vec::new(), false));
    }
    None
}

/// Find rustc's or Cargo's dependency file, expected rule target, companion outputs, and missing flag.
#[expect(
    clippy::question_mark_used,
    reason = "isolate Cargo filename conventions and retain the failing path"
)]
fn artifact_depfile_and_target(files: &serde_json::Value) -> Result<TopLevelBinDep, String> {
    use std::fs;

    let paths = files
        .as_array()
        .ok_or("Cargo omitted the local artifact filenames")?;
    for filename in paths {
        let path = Path::new(filename.as_str().ok_or("invalid Cargo artifact filename")?);
        let parent = path.parent().ok_or("Cargo artifact has no directory")?;
        if path
            .file_stem()
            .is_some_and(|name| name == "build-script-build")
        {
            let mut candidates = Vec::new();
            for entry in fs::read_dir(parent)
                .map_err(|err| format!("cannot read {}: {err}", parent.display()))?
            {
                let file = entry.map_err(|err| err.to_string())?.path();
                if file.extension().is_some_and(|ext| ext == "d") {
                    candidates.push(file);
                }
            }
            let mut found = candidates.into_iter();
            return match (found.next(), found.next()) {
                (Some(file), None) => Ok((file.clone(), file, Vec::new(), false)),
                _ => Err(format!(
                    "expected one build-script dependency file in {}",
                    parent.display()
                )),
            };
        }
        if parent
            .file_name()
            .is_some_and(|name| name == "deps" || name == "out")
        {
            let stem = path
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or("invalid Cargo artifact stem")?;
            let name = if path.extension().is_some() {
                stem.strip_prefix("lib").unwrap_or(stem)
            } else {
                stem
            };
            let dep = parent.join(format!("{name}.d"));
            let missing = !dep.is_file();
            return Ok((dep.clone(), dep, Vec::new(), missing));
        }
    }
    for filename in paths {
        let path = Path::new(filename.as_str().ok_or("invalid Cargo artifact filename")?);
        if let Some(found) = find_top_level_bin_depfile(path) {
            return Ok(found);
        }
    }
    Err("Cargo omitted the hashed compiler output for a cached local target".into())
}

/// Find rustc's dependency file for a hashed crate artifact, top-level binary, or local build script.
#[expect(
    clippy::question_mark_used,
    clippy::single_call_fn,
    reason = "isolate Cargo filename conventions and retain the failing path"
)]
pub(crate) fn artifact_dependencies(files: &serde_json::Value) -> Result<PathBuf, String> {
    Ok(artifact_depfile_and_target(files)?.0)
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
    clippy::single_call_fn,
    reason = "propagate incomplete Cargo artifact metadata from the shared artifacts module"
)]
pub(crate) fn local_artifacts(
    root: &Path,
    records: &[serde_json::Value],
) -> Result<Vec<LocalArtifact>, String> {
    let checkout = root
        .canonicalize()
        .map_err(|err| format!("invalid checkout {}: {err}", root.display()))?;
    let mut found = Vec::new();
    for row in records {
        if row.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let manifest = row
            .get("manifest_path")
            .and_then(serde_json::Value::as_str)
            .ok_or("Cargo omitted the compiled manifest path")?;
        let manifest_path = Path::new(manifest);
        if !manifest_path.is_absolute() {
            return Err(format!(
                "Cargo reported a relative compiled manifest path: {manifest}"
            ));
        }
        let canonical_manifest = manifest_path
            .canonicalize()
            .map_err(|err| format!("cannot resolve compiled manifest {manifest}: {err}"))?;
        if !canonical_manifest.starts_with(&checkout) {
            continue;
        }
        let fresh = row
            .get("fresh")
            .and_then(serde_json::Value::as_bool)
            .ok_or("Cargo omitted artifact freshness")?;
        let files = row
            .get("filenames")
            .ok_or("Cargo omitted the artifact filenames")?;
        let (depfile, rule_target, extra_outputs, depfile_missing) =
            artifact_depfile_and_target(files)?;
        let filenames = files
            .as_array()
            .ok_or("Cargo omitted the artifact filenames array")?
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .map(PathBuf::from)
                    .ok_or_else(|| String::from("invalid Cargo artifact filename"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        found.push(LocalArtifact {
            depfile,
            depfile_missing,
            extra_outputs,
            filenames,
            fresh,
            manifest_path: canonical_manifest,
            rule_target,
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
fn collect_dir_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    use std::collections::BTreeSet;
    use std::fs;

    let mut visited = BTreeSet::new();
    if fs::symlink_metadata(dir)
        .map_err(|err| format!("cannot stat {}: {err}", dir.display()))?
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
        for entry in fs::read_dir(&current).map_err(|err| {
            format!(
                "cannot read rerun-if-changed directory {}: {err}",
                current.display()
            )
        })? {
            children.push(entry.map_err(|err| err.to_string())?.path());
        }
        children.sort();
        for child in children {
            let link_meta = fs::symlink_metadata(&child)
                .map_err(|err| format!("cannot stat {}: {err}", child.display()))?;
            let is_symlink = link_meta.file_type().is_symlink();
            if is_symlink {
                out.push(child.clone());
            }
            match fs::metadata(&child) {
                Ok(meta) if meta.is_dir() => {
                    let canon = child
                        .canonicalize()
                        .map_err(|err| format!("cannot resolve {}: {err}", child.display()))?;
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
                Err(err) => return Err(format!("cannot stat {}: {err}", child.display())),
            }
        }
    }
    Ok(())
}

/// Collect `cargo:rerun-if-changed` input paths declared by local build scripts in `records`.
#[expect(
    clippy::question_mark_used,
    clippy::single_call_fn,
    clippy::std_instead_of_alloc,
    reason = "propagate build-script rerun-if-changed path validation errors using std collections"
)]
pub(crate) fn build_script_rerun_inputs(
    root: &Path,
    target_dir: &Path,
    records: &[serde_json::Value],
) -> Result<Vec<PathBuf>, String> {
    use std::collections::BTreeMap;
    use std::fs;

    let checkout = root
        .canonicalize()
        .map_err(|err| format!("invalid checkout {}: {err}", root.display()))?;
    let canonical_target = target_dir.canonicalize().map_err(|err| {
        format!(
            "cannot resolve Cargo target {}: {err}",
            target_dir.display()
        )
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
        let canonical_out = Path::new(out_dir)
            .canonicalize()
            .map_err(|err| format!("cannot resolve build-script OUT_DIR {out_dir}: {err}"))?;
        if !canonical_out.starts_with(&canonical_target) {
            continue;
        }
        let build_dir = canonical_out.parent().ok_or_else(|| {
            format!(
                "build-script OUT_DIR has no parent directory: {}",
                canonical_out.display()
            )
        })?;
        let raw_output = fs::read_to_string(build_dir.join("run").join("stdout"))
            .or_else(|_| fs::read_to_string(build_dir.join("output")))
            .map_err(|err| {
                format!(
                    "cannot read build-script output under {}: {err}",
                    build_dir.display()
                )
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
    clippy::single_call_fn,
    clippy::std_instead_of_alloc,
    reason = "propagate invalid build-script target paths from the shared artifacts module"
)]
pub(crate) fn build_script_out_dirs(
    root: &Path,
    target_dir: &Path,
    records: &[serde_json::Value],
) -> Result<Vec<PathBuf>, String> {
    use std::collections::BTreeSet;

    let checkout = root
        .canonicalize()
        .map_err(|err| format!("invalid checkout {}: {err}", root.display()))?;
    let canonical_target = target_dir.canonicalize().map_err(|err| {
        format!(
            "cannot resolve Cargo target {}: {err}",
            target_dir.display()
        )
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
pub fn validate_cached_targets(root: &Path, records: &[serde_json::Value]) -> Result<(), String> {
    use std::fs;

    let checkout = root
        .canonicalize()
        .map_err(|err| format!("invalid checkout {}: {err}", root.display()))?;
    let mut compiled_local_target = false;
    for row in records {
        if row.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let manifest = row
            .get("manifest_path")
            .and_then(serde_json::Value::as_str)
            .ok_or("Cargo omitted the compiled manifest path")?;
        let manifest_path = Path::new(manifest);
        if !manifest_path.is_absolute() {
            return Err(format!(
                "Cargo reported a relative compiled manifest path: {manifest}"
            ));
        }
        let canonical_manifest = manifest_path
            .canonicalize()
            .map_err(|err| format!("cannot resolve compiled manifest {manifest}: {err}"))?;
        if !canonical_manifest.starts_with(&checkout) {
            continue;
        }
        compiled_local_target = true;
        if !row
            .get("fresh")
            .and_then(serde_json::Value::as_bool)
            .ok_or("Cargo omitted artifact freshness")?
        {
            continue;
        }
        let files = row
            .get("filenames")
            .ok_or("Cargo omitted the cached filenames")?;
        let dependency_file = artifact_dependencies(files)?;
        let data = fs::read_to_string(&dependency_file).map_err(|err| {
            format!(
                "cannot read compiler origins from {}: {err}",
                dependency_file.display()
            )
        })?;
        if !dependency_origin_matches(&dependency_file, &data) {
            return Err(format!(
                "cached local Cargo output belongs to a different target at {}; choose an empty Cargo target and rerun RTI",
                dependency_file.display()
            ));
        }
    }
    if compiled_local_target {
        Ok(())
    } else {
        Err("Cargo reported no compiled target for this checkout".into())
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
        assert_eq!(
            super::validate_cached_targets(
                &root,
                &[
                    json!({"reason":"compiler-artifact","manifest_path":checkout_alias.join("Cargo.toml"),"fresh":false})
                ],
            ),
            Ok(())
        );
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
        assert_ne!(check(json!({"reason":"build-finished"})), Ok(()));
        assert_ne!(
            check(json!({"reason":"compiler-artifact","manifest_path":"external/Cargo.toml"})),
            Ok(())
        );
        assert_eq!(
            check(json!({"reason":"compiler-artifact","manifest_path":manifest,"fresh":false})),
            Ok(())
        );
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
            assert_ne!(check(bad), Ok(()));
        }
        for filename in [&dep, &script_dep] {
            declare(filename);
        }
        for file in [&rmeta, &exe, &script] {
            assert_eq!(check(row(json!([file]))), Ok(()));
        }
        assert_eq!(
            check(row(json!([root.join("target/debug/example.rlib"), rmeta]))),
            Ok(())
        );
        fs::write(&dep, "/foreign/debug/deps/old.d: src/lib.rs\n").expect("foreign origin");
        assert_ne!(check(row(json!([rmeta]))), Ok(()));
        let output = modern.join(format!("lib{name}-hash.rmeta"));
        let modern_dep = modern.join(format!("{name}-hash.d"));
        declare(&modern_dep);
        assert_eq!(check(row(json!([output]))), Ok(()));
        let spelling = modern.join("alias");
        symlink(&modern, &spelling).expect("equivalent directory spelling");
        let alias = spelling.join(format!("{name}-hash.d"));
        fs::write(&modern_dep, format!("{}: src/lib.rs\n", alias.display())).expect("alias origin");
        assert_eq!(check(row(json!([output]))), Ok(()));
        fs::write(&modern_dep, format!("{}: src/lib.rs\n", dep.display()))
            .expect("other existing origin");
        assert!(check(row(json!([output]))).is_err());
        for invalid in [
            "",
            "not-a-rule",
            "relative/file.d: src/lib.rs",
            "/missing/file.d: src/lib.rs",
        ] {
            fs::write(&modern_dep, invalid).expect("unsupported origins");
            assert!(check(row(json!([output]))).is_err());
        }
        declare(&build.join("other.d"));
        assert_ne!(check(row(json!([script]))), Ok(()));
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
                Some((local.clone(), local))
            );
            let prefix = repo.strip_prefix("/").expect("absolute checkout");
            assert_eq!(
                super::cargo_target(repo, &shared).ok(),
                Some((shared.clone(), shared.join("rti-checkouts").join(prefix)))
            );
        }
        let prefix_neighbor = left.join("target-foreign");
        let expected = prefix_neighbor
            .join("rti-checkouts")
            .join(left.strip_prefix("/").expect("absolute checkout"));
        assert_eq!(
            super::cargo_target(&left, &prefix_neighbor).ok(),
            Some((prefix_neighbor, expected))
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
        let missing_chain = format!(
            "{:#}",
            anyhow::Error::from(
                super::cargo_target(&missing, &shared).expect_err("missing checkout")
            )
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
}
