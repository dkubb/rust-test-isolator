//! Path normalization, checkout alias, sibling target and target-kind test fixtures.

#![expect(
    clippy::expect_used,
    reason = "the temporary workspace fixture must be available"
)]
#![expect(
    clippy::assertions_on_result_states,
    reason = "the resolver must report unsupported path inputs"
)]

use super::super::super::{WorkspaceError, source_targets};
use super::super::{normalize_relative, source_targets_at, workspace_relative};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Strip alias and canonical roots while rejecting outside-workspace absolute paths.
pub(in crate::workspace) fn alias_stripping(name: &str) {
    let root = Path::new("/alias/ws");
    let canonical = Path::new("/real/ws");
    let relative = PathBuf::from(format!("src/{name}.rs"));
    assert_eq!(
        workspace_relative(root, canonical, &relative).expect("relative path"),
        relative.as_path()
    );
    assert_eq!(
        workspace_relative(root, canonical, &root.join(&relative)).expect("alias absolute"),
        relative.as_path()
    );
    assert_eq!(
        workspace_relative(root, canonical, &canonical.join(&relative))
            .expect("canonical absolute"),
        relative.as_path()
    );
    let outside = PathBuf::from(format!("/elsewhere/src/{name}.rs"));
    assert!(matches!(
        workspace_relative(root, canonical, &outside).expect_err("outside path"),
        WorkspaceError::SourceOutsideWorkspacePrefix { path, source }
            if path == outside && !source.to_string().is_empty()
    ));
}

/// Collapse current-dir components and enforce parent-dir policy.
pub(in crate::workspace) fn path_normalization(name: &str) {
    let dotted = PathBuf::from(format!("./src/./{name}.rs"));
    let expected = PathBuf::from(format!("src/{name}.rs"));
    assert_eq!(
        normalize_relative(&dotted, false, &dotted).expect("curdir normalized"),
        expected
    );
    let parented = PathBuf::from(format!("src/sub/../{name}.rs"));
    assert_eq!(
        normalize_relative(&parented, true, &parented).expect("parent collapsed"),
        expected
    );
    assert!(matches!(
        normalize_relative(&parented, false, &parented).expect_err("captured parent refused"),
        WorkspaceError::CapturedParentComponent { path } if path == parented
    ));
    let escaped = PathBuf::from(format!("src/../../{name}.rs"));
    assert!(matches!(
        normalize_relative(&escaped, true, &escaped).expect_err("workspace escape refused"),
        WorkspaceError::SourceOutsideWorkspace { path } if path == escaped
    ));
    let rooted = PathBuf::from(format!("/root/{name}.rs"));
    assert!(matches!(
        normalize_relative(&rooted, true, &rooted).expect_err("rooted relative refused"),
        WorkspaceError::SourceOutsideWorkspace { path } if path == rooted
    ));
}

/// Exercise live checkout aliases, relative parent paths, sibling Cargo targets and symlink refusal.
pub(in crate::workspace) fn live_path_controls(name: &str) {
    let tmp = tempfile::tempdir().expect("workspace");
    let root = tmp.path().canonicalize().expect("root");
    fs::create_dir_all(root.join("crates/a")).expect("member dir");
    fs::create_dir_all(root.join("crates/shared/sub/deep")).expect("sub dir");
    let shared_lib = root.join("crates/shared/lib.rs");
    fs::write(&shared_lib, format!("pub fn {name}() {{}}")).expect("shared lib");
    let declared = root.join("crates/a/../shared/lib.rs");
    let meta = json!({"workspace_members":["m"],"packages":[{"id":"m","name":"m","targets":[{"name":"m","kind":["lib"],"src_path":declared}]}]});

    // Live and snapshot both resolve a valid Cargo sibling lib target with `..` in src_path.
    let live =
        source_targets(&root, Path::new("crates/shared/lib.rs"), &meta).expect("live sibling lib");
    assert_eq!(live.first().expect("live target").name.as_inner(), "m");
    let snap = source_targets_at(&root, Path::new("crates/shared/lib.rs"), &meta, &|rel| {
        Ok((rel == Path::new("crates/shared/lib.rs")).then(Vec::new))
    })
    .expect("snapshot sibling lib");
    assert_eq!(snap.first().expect("snap target").name.as_inner(), "m");

    // Live accepts real nested directory parent steps; snapshot explicitly refuses `..`.
    let live_parent = source_targets(
        &root,
        Path::new("crates/shared/sub/deep/../../lib.rs"),
        &meta,
    )
    .expect("live parent step");
    assert_eq!(
        live_parent
            .first()
            .expect("live parent target")
            .name
            .as_inner(),
        "m"
    );
    assert!(source_targets(&root, Path::new("crates/missing/lib.rs"), &meta).is_err());
    assert!(matches!(
        source_targets_at(
            &root,
            Path::new("crates/shared/sub/../lib.rs"),
            &meta,
            &|rel| Ok((rel == Path::new("crates/shared/lib.rs")).then(Vec::new)),
        )
        .expect_err("snapshot refuses parent component"),
        WorkspaceError::CapturedParentComponent { path }
            if path == Path::new("crates/shared/sub/../lib.rs")
    ));

    // Stepping `..` or `.` through a regular file is rejected, and workspace escape fails before stat.
    assert!(matches!(
        source_targets(&root, Path::new("../outside.rs"), &meta)
            .expect_err("workspace escape rejected before stat"),
        WorkspaceError::SourceOutsideWorkspace { path } if path == Path::new("../outside.rs")
    ));
    assert!(matches!(
        source_targets(&root, Path::new("crates/shared/lib.rs/../lib.rs"), &meta)
            .expect_err("parent through regular file"),
        WorkspaceError::NonRegularPath { path } if path == root.join("crates/shared/lib.rs")
    ));
    assert!(source_targets(&root, Path::new("crates/shared/lib.rs/."), &meta).is_err());

    // Out-of-workspace Cargo target src_path (external absolute and escaping `..`) is rejected.
    for outside_src in [
        PathBuf::from("/outside/workspace/lib.rs"),
        root.join("crates/../../outside/lib.rs"),
    ] {
        let bad_target = json!({"workspace_members":["m"],"packages":[{"id":"m","name":"m","targets":[{"name":"m","kind":["lib"],"src_path":outside_src}]}]});
        assert!(matches!(
            source_targets(&root, Path::new("crates/shared/lib.rs"), &bad_target)
                .expect_err("out-of-workspace src_path"),
            WorkspaceError::TargetOutsideWorkspace { path, source }
                if path == outside_src && !source.to_string().is_empty()
        ));
    }

    // Cargo target-kind filtering admits bin/proc-macro and ignores test/example/bench/custom-build.
    let kinds_meta = json!({"workspace_members":["m"],"packages":[{"id":"m","name":"m","targets":[
        {"name":"bin_m","kind":["bin"],"src_path":shared_lib},
        {"name":"macro_m","kind":["proc-macro"],"src_path":shared_lib},
        {"name":"test_m","kind":["test"],"src_path":shared_lib},
        {"name":"ex_m","kind":["example"],"src_path":shared_lib},
        {"name":"bench_m","kind":["bench"],"src_path":shared_lib},
        {"name":"build_m","kind":["custom-build"],"src_path":shared_lib}
    ]}]});
    let filtered = source_targets(&root, Path::new("crates/shared/lib.rs"), &kinds_meta)
        .expect("kind filtering");
    let found_kinds: Vec<&str> = filtered.iter().map(|target| target.kind.as_str()).collect();
    assert_eq!(found_kinds, ["bin", "proc-macro"]);

    #[cfg(unix)]
    unix_live_path_controls(&root, &meta);
}

/// Exercise checkout aliases and symlinked parent directories on Unix hosts.
#[cfg(unix)]
fn unix_live_path_controls(root: &Path, meta: &serde_json::Value) {
    use std::os::unix::fs::symlink;
    let alias_holder = tempfile::tempdir().expect("alias holder");
    let alias = alias_holder.path().join("alias-link");
    symlink(root, &alias).expect("checkout alias");
    let alias_path = alias.join("crates/shared/lib.rs");
    let alias_live = source_targets(&alias, &alias_path, meta).expect("live alias");
    assert_eq!(alias_live.first().expect("alias live").name.as_inner(), "m");
    let alias_snap = source_targets_at(&alias, &alias_path, meta, &|rel| {
        Ok((rel == Path::new("crates/shared/lib.rs")).then(Vec::new))
    })
    .expect("snapshot alias");
    assert_eq!(alias_snap.first().expect("alias snap").name.as_inner(), "m");

    let linked_file = root.join("crates/shared/alias.rs");
    symlink("lib.rs", &linked_file).expect("symlinked source file");
    assert!(matches!(
        source_targets(root, Path::new("crates/shared/alias.rs"), meta)
            .expect_err("symlinked input file refused"),
        WorkspaceError::NonRegularPath { path } if path == linked_file
    ));

    let linked_dir = root.join("crates/linked");
    symlink(root.join("crates/a"), &linked_dir).expect("symlinked member dir");
    let bad_meta = json!({"workspace_members":["m"],"packages":[{"id":"m","name":"m","targets":[{"name":"m","kind":["lib"],"src_path":root.join("crates/linked/../shared/lib.rs")}]}]});
    assert!(matches!(
        source_targets(root, Path::new("crates/shared/lib.rs"), &bad_meta)
            .expect_err("symlinked parent dir refused"),
        WorkspaceError::NonRegularPath { path } if path == linked_dir
    ));

    fs::write(root.join("crates/shared/lib.rs"), "mod ghost;").expect("dangling module decl");
    fs::create_dir_all(root.join("crates/shared/ghost")).expect("nested ghost dir");
    fs::write(root.join("crates/shared/ghost/mod.rs"), "").expect("nested ghost mod");
    symlink("missing.rs", root.join("crates/shared/ghost.rs")).expect("dangling module symlink");
    assert!(matches!(
        source_targets(root, Path::new("crates/shared/ghost/mod.rs"), meta)
            .expect_err("dangling symlink cannot be silently skipped"),
        WorkspaceError::NonRegularPath { path } if path == root.join("crates/shared/ghost.rs")
    ));

    fs::write(root.join("crates/shared/lib.rs"), "mod linked_sub;").expect("symlinked subdir decl");
    fs::create_dir_all(root.join("crates/shared/real_sub")).expect("real subdir");
    fs::write(root.join("crates/shared/real_sub/mod.rs"), "").expect("real subdir mod");
    symlink("real_sub", root.join("crates/shared/linked_sub")).expect("symlinked child dir");
    assert!(matches!(
        source_targets(root, Path::new("crates/shared/lib.rs"), meta)
            .expect_err("symlinked child module directory refused"),
        WorkspaceError::NonRegularPath { path }
            if path == root.join("crates/shared/linked_sub/mod.rs")
    ));
}
