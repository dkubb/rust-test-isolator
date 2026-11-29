//! Checkout ownership of compiled Cargo artifacts.

use std::path::{Path, PathBuf};

/// Resolve Cargo's configured artifact path and the directory owned by this checkout.
/// Local targets stay warm across invocations. An external target has one namespace per checkout.
///
/// # Errors
///
/// Returns a filesystem error when the root or configured target cannot be resolved.
#[inline]
#[expect(
    clippy::question_mark_used,
    reason = "preserve the filesystem error and its path for the caller"
)]
pub fn cargo_target(root: &Path, configured: &Path) -> Result<(PathBuf, PathBuf), String> {
    use std::fs;

    let checkout = root
        .canonicalize()
        .map_err(|err| format!("invalid checkout {}: {err}", root.display()))?;
    let configured_path = checkout.join(configured);
    fs::create_dir_all(&configured_path).map_err(|err| {
        format!(
            "cannot create Cargo target {}: {err}",
            configured_path.display()
        )
    })?;
    let resolved = configured_path.canonicalize().map_err(|err| {
        format!(
            "cannot resolve Cargo target {}: {err}",
            configured_path.display()
        )
    })?;
    let effective = if resolved.starts_with(checkout.join("target")) {
        resolved.clone()
    } else {
        let relative = checkout
            .strip_prefix("/")
            .map_err(|err| format!("cannot name target cache for {}: {err}", checkout.display()))?;
        resolved.join("rti-checkouts").join(relative)
    };
    Ok((resolved, effective))
}

/// Find rustc's dependency file for a hashed crate artifact or a local build script.
#[expect(
    clippy::single_call_fn,
    clippy::question_mark_used,
    reason = "isolate Cargo filename conventions and retain the failing path"
)]
fn artifact_dependencies(files: &serde_json::Value) -> Result<PathBuf, String> {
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
                (Some(file), None) => Ok(file),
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
            return Ok(parent.join(format!("{name}.d")));
        }
    }
    Err("Cargo omitted the hashed compiler output for a cached local target".into())
}

/// Resolve equivalent filesystem spellings of the exact dependency rule rustc recorded.
#[expect(
    clippy::single_call_fn,
    reason = "isolate the compiler-origin identity from artifact discovery"
)]
fn dependency_origin_matches(dependency_file: &Path, data: &str) -> bool {
    let Some((recorded, _)) = data.lines().next().and_then(|line| line.split_once(": ")) else {
        return false;
    };
    let origin = Path::new(recorded);
    origin == dependency_file
        || (origin.is_absolute()
            && origin
                .canonicalize()
                .ok()
                .zip(dependency_file.canonicalize().ok())
                .is_some_and(|(source, current)| source == current))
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
        let dir = tempfile::tempdir().expect("fixture");
        let folder = dir.path().canonicalize().expect("fixture path");
        let left = folder.join(root_name);
        let right = folder.join("sibling");
        let shared = folder.join("cache");
        for repo in [&left, &right] {
            fs::create_dir_all(repo).expect("checkout");
            let local = repo.join("target/subdir");
            assert_eq!(
                super::cargo_target(repo, Path::new("target/subdir")),
                Ok((local.clone(), local))
            );
            let prefix = repo.strip_prefix("/").expect("absolute checkout");
            assert_eq!(
                super::cargo_target(repo, &shared),
                Ok((shared.clone(), shared.join("rti-checkouts").join(prefix)))
            );
        }
        let prefix_neighbor = left.join("target-foreign");
        let expected = prefix_neighbor
            .join("rti-checkouts")
            .join(left.strip_prefix("/").expect("absolute checkout"));
        assert_eq!(
            super::cargo_target(&left, &prefix_neighbor),
            Ok((prefix_neighbor, expected))
        );
        assert!(
            super::cargo_target(&folder.join("missing"), &shared)
                .expect_err("missing checkout")
                .contains("invalid checkout")
        );
        let ordinary = folder.join("file");
        fs::write(&ordinary, "source").expect("fixture file");
        assert!(
            super::cargo_target(&left, &ordinary)
                .expect_err("plain target file")
                .contains("cannot create Cargo target")
        );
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
