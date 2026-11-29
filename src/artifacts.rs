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

#[cfg(test)]
mod test_support {
    use std::{fs, path::Path};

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
