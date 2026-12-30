//! Boundary unit tests for Cargo module graph discovery.

#![expect(
    clippy::inline_modules,
    reason = "each nested module supplies an owning function name to the test harness"
)]

mod all_production_targets_at {
    #![expect(
        clippy::expect_used,
        reason = "fixture Cargo metadata and virtual sources must resolve"
    )]
    use super::super::all_production_targets_at;
    use crate::workspace::{
        BadPackageName, BadTargetName, PackageNameError, TargetNameError, WorkspaceError,
    };
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn enumerates_eligible_workspace_production_files() {
        let root = Path::new("/graph_all");
        let read = |rel: &Path| {
            Ok(match rel.to_str() {
                Some("src/lib.rs") => Some(b"mod child;\n#[cfg(test)] mod tests;\n".to_vec()),
                Some("src/child.rs") => Some(b"pub fn ok() {}\n".to_vec()),
                Some("src/enabled.rs" | "src/inactive.rs" | "src/no_tests.rs") => {
                    Some(b"pub fn target() {}\n".to_vec())
                }
                Some("src/tests.rs") => Some(b"#[test] fn t() {}\n".to_vec()),
                _ => None,
            })
        };
        let metadata = json!({
            "workspace_members": ["pkg"],
            "packages": [
                {
                    "id": "other",
                    "name": "other",
                    "targets": []
                },
                {
                    "id": "pkg",
                    "name": "pkg",
                    "features": {
                        "default": ["enabled"],
                        "enabled": [],
                        "inactive": []
                    },
                    "targets": [
                        {"name": "build", "kind": ["custom-build"], "src_path": root.join("build.rs")},
                        {"name": "pkg", "kind": ["lib"], "src_path": root.join("src/lib.rs")},
                        {"name": "enabled", "kind": ["bin"], "required-features": ["enabled"], "src_path": root.join("src/enabled.rs")},
                        {"name": "inactive", "kind": ["bin"], "required-features": ["inactive"], "src_path": root.join("src/inactive.rs")},
                        {"name": "no-tests", "kind": ["bin"], "test": false, "src_path": root.join("src/no_tests.rs")}
                    ]
                }
            ]
        });
        let targets = all_production_targets_at(root, &metadata, &read).expect("targets");
        let files: Vec<&Path> = targets
            .iter()
            .map(|target| target.source().file())
            .collect();
        assert_eq!(
            files,
            vec![
                root.join("src/enabled.rs").as_path(),
                root.join("src/lib.rs").as_path(),
                root.join("src/child.rs").as_path()
            ]
        );
        let _err1 = all_production_targets_at(root, &json!({}), &read).expect_err("no packages");
        let _err2 = all_production_targets_at(root, &json!({"packages": []}), &read)
            .expect_err("no members");
        let malformed_member = json!({
            "workspace_members": [null],
            "packages": [{"id": "pkg", "name": "pkg", "targets": []}]
        });
        let _err3 = all_production_targets_at(root, &malformed_member, &read)
            .expect_err("malformed member");
        let missing = json!({
            "workspace_members": ["pkg"],
            "packages": [{"id": "pkg", "name": "pkg", "targets": [{"name": "pkg", "kind": ["lib"], "src_path": root.join("src/missing.rs")}]}]
        });
        let _err4 = all_production_targets_at(root, &missing, &read).expect_err("missing source");
        let outside = json!({
            "workspace_members": ["pkg"],
            "packages": [{"id": "pkg", "name": "pkg", "targets": [{"name": "pkg", "kind": ["lib"], "src_path": "/elsewhere/lib.rs"}]}]
        });
        let _err5 = all_production_targets_at(root, &outside, &read).expect_err("outside root");
    }

    #[test]
    fn accepts_mixed_unicode_packages_and_reports_invalid_package_names() {
        let root = Path::new("/graph_unicode");
        let mixed_read = |rel: &Path| {
            Ok(match rel.to_str() {
                Some("plain/src/lib.rs" | "cafe/src/lib.rs") => Some(b"pub fn ok() {}\n".to_vec()),
                _ => None,
            })
        };
        let mixed = json!({
            "workspace_members": ["plain", "caf\u{e9}"],
            "packages": [
                {
                    "id": "plain",
                    "name": "plain",
                    "targets": [{"name": "plain", "kind": ["lib"], "src_path": root.join("plain/src/lib.rs")}]
                },
                {
                    "id": "caf\u{e9}",
                    "name": "caf\u{e9}",
                    "targets": [{"name": "caf\u{e9}", "kind": ["lib"], "src_path": root.join("cafe/src/lib.rs")}]
                }
            ]
        });
        let mixed_targets =
            all_production_targets_at(root, &mixed, &mixed_read).expect("mixed Unicode workspace");
        let mixed_pkgs: Vec<&str> = mixed_targets
            .iter()
            .map(|target| target.package.as_inner().as_str())
            .collect();
        assert_eq!(mixed_pkgs, vec!["caf\u{e9}", "plain"]);

        let bad_pkg = json!({
            "workspace_members": ["-foo"],
            "packages": [{
                "id": "-foo",
                "name": "-foo",
                "targets": [{"name": "ok", "kind": ["lib"], "src_path": root.join("plain/src/lib.rs")}]
            }]
        });
        let bad_pkg_err =
            all_production_targets_at(root, &bad_pkg, &mixed_read).expect_err("bad pkg name");
        assert!(matches!(
            bad_pkg_err,
            WorkspaceError::InvalidPackageName {
                value,
                source: PackageNameError::ValidPackageName(BadPackageName::InvalidStart),
            } if value == "-foo"
        ));

        let bad_tgt = json!({
            "workspace_members": ["plain"],
            "packages": [{
                "id": "plain",
                "name": "plain",
                "targets": [{"name": "bad\ntarget", "kind": ["lib"], "src_path": root.join("plain/src/lib.rs")}]
            }]
        });
        let bad_tgt_err =
            all_production_targets_at(root, &bad_tgt, &mixed_read).expect_err("bad target name");
        assert!(matches!(
            bad_tgt_err,
            WorkspaceError::InvalidTargetName {
                value,
                source: TargetNameError::ValidTargetName(BadTargetName),
            } if value == "bad\ntarget"
        ));
    }
}

mod configured_for_tests {
    #[test]
    fn requires_a_cfg_attribute_that_implies_test() {
        super::super::test_support::check_test_attribute("unix");
    }
}

mod configured_inactive_on_host {
    #![expect(
        clippy::expect_used,
        reason = "fixture cfg attributes must parse cleanly"
    )]
    use super::super::configured_inactive_on_host;
    use std::env::consts::OS;
    use verus_syn::{Attribute, parse::Parser as _};

    #[test]
    fn evaluates_host_platform_predicates_and_leaves_unknowns_active() {
        let inactive = |src: &str| {
            let attr = Attribute::parse_outer
                .parse_str(src)
                .expect("valid attribute")
                .pop()
                .expect("one attribute");
            configured_inactive_on_host(&attr)
        };
        let other_os = if OS == "linux" { "macos" } else { "linux" };
        assert!(!inactive(&format!("#[cfg(target_os = \"{OS}\")]")));
        assert!(inactive(&format!("#[cfg(target_os = \"{other_os}\")]")));
        assert!(!inactive(&format!(
            "#[cfg(not(target_os = \"{other_os}\"))]"
        )));
        assert!(inactive(&format!("#[cfg(not(target_os = \"{OS}\"))]")));
        assert_eq!(inactive("#[cfg(unix)]"), !cfg!(unix));
        assert_eq!(inactive("#[cfg(not(unix))]"), cfg!(unix));
        assert_eq!(inactive("#[cfg(windows)]"), !cfg!(windows));
        assert!(inactive("#[cfg(false)]"));
        assert!(!inactive("#[cfg(true)]"));
        assert!(inactive(&format!(
            "#[cfg(all(feature = \"x\", target_os = \"{other_os}\"))]"
        )));
        assert!(!inactive("#[cfg(any(feature = \"x\", false))]"));
        assert!(inactive("#[cfg(any(false, false))]"));
        assert!(!inactive("#[cfg(feature = \"custom\")]"));
        assert!(!inactive("#[allow(dead_code)]"));
    }
}

mod explicit_module_path {
    #[test]
    fn extracts_literal_paths_and_rejects_ambiguous_or_conditional_ones() {
        super::super::test_support::explicit_path_cases("leaf");
    }
}

mod is_test_module {
    #[test]
    fn recognizes_only_test_scoped_suite_names() {
        super::super::test_support::check_suite_module("production");
    }
}

mod module_file {
    mod directory {
        #[test]
        fn returns_the_child_module_directory() {
            super::super::super::test_support::owner_provenance("leaf");
        }
    }

    mod file {
        #[test]
        fn returns_the_resolved_source_file() {
            super::super::super::test_support::owner_provenance("leaf");
        }
    }

    mod module {
        #[test]
        fn returns_the_logical_module_path() {
            super::super::super::test_support::owner_provenance("leaf");
        }
    }
}

mod module_path {
    #[test]
    fn examines_attribute_names_instead_of_string_contents() {
        super::super::test_support::attribute_cases("file_path");
    }
}

mod normalize_relative {
    #[test]
    fn normalizes_current_and_parent_components() {
        super::super::test_support::path_controls::path_normalization("leaf");
    }
}

mod resolve_module_path {
    #[test]
    fn resolves_relative_paths_and_rejects_invalid_parent_steps() {
        super::super::test_support::resolve_path_cases("leaf");
    }
}

mod source_targets_at {
    #[test]
    fn resolves_an_earlier_module_image() {
        super::super::test_support::captured_target("original");
    }
}

mod source_targets_from {
    #[test]
    fn distinguishes_unique_ambiguous_and_excluded_targets() {
        super::super::test_support::target_graph("snapshot");
    }

    #[test]
    fn matches_cargo_module_layouts_and_detects_cycles_through_queried_files() {
        super::super::test_support::module_routing_controls("leaf");
    }

    #[test]
    fn enforces_default_feature_and_test_target_eligibility() {
        super::super::test_support::target_eligibility_controls("inference");
    }
}

mod target {
    mod key {
        #![expect(
            clippy::expect_used,
            reason = "fixture Cargo metadata and virtual sources must resolve"
        )]
        use super::super::super::source_targets_at;
        use crate::workspace::{PackageName, TargetKey, TargetKind, TargetName};
        use serde_json::json;
        use std::path::Path;

        #[test]
        fn projects_package_kind_and_target_name_into_target_key() {
            let root = Path::new("/graph_key");
            for (kind, rel_path, target_name) in [
                (TargetKind::Lib, "src/lib.rs", "lib_name"),
                (TargetKind::Bin, "src/main.rs", "cli_bin"),
                (TargetKind::ProcMacro, "src/macro.rs", "derive_macro"),
            ] {
                let metadata = json!({
                    "workspace_members": ["pkg"],
                    "packages": [{
                        "id": "pkg",
                        "name": "pkg",
                        "targets": [{
                            "name": target_name,
                            "kind": [kind.as_str()],
                            "src_path": root.join(rel_path)
                        }]
                    }]
                });
                let targets = source_targets_at(root, Path::new(rel_path), &metadata, &|rel| {
                    Ok((rel == Path::new(rel_path)).then_some(Vec::new()))
                })
                .expect("target");
                let target = targets.first().expect("one target");
                assert_eq!(
                    target.key(),
                    TargetKey::new(
                        PackageName::try_new("pkg".to_owned()).expect("pkg"),
                        kind,
                        TargetName::try_new(target_name.to_owned()).expect("target_name"),
                    )
                );
            }
        }
    }

    mod module {
        #[test]
        fn delegates_to_source_module_path() {
            super::super::super::test_support::owner_provenance("leaf");
        }
    }

    mod module_dir {
        #[test]
        fn roots_children_at_the_declared_source() {
            super::super::super::test_support::directory("reader");
        }
    }

    mod owner {
        #[test]
        fn binds_nested_and_inline_test_suites_to_their_production_file() {
            super::super::super::test_support::owner_provenance("leaf");
        }
    }

    mod source {
        #[test]
        fn exposes_read_only_target_provenance() {
            super::super::super::test_support::owner_provenance("leaf");
        }
    }

    mod ord {
        mod cmp {
            #![expect(
                clippy::expect_used,
                reason = "valid fixture package names must construct cleanly"
            )]
            use super::super::super::super::{ModuleFile, Target, TargetKind};
            use crate::workspace::{PackageName, TargetName};
            use core::cmp::Ordering;
            use std::path::PathBuf;

            #[test]
            fn matches_six_component_lexicographic_order_at_every_tie_break() {
                let make = |kind, module: &str, name: &str, pkg: &str, dir: &str, owner| Target {
                    kind,
                    name: TargetName::try_new(String::from(name)).expect("target"),
                    package: PackageName::try_new(String::from(pkg)).expect("pkg"),
                    source: ModuleFile {
                        directory: PathBuf::from(dir),
                        file: PathBuf::from(format!("{dir}/f.rs")),
                        module: vec![String::from(module)],
                    },
                    owner,
                };
                let owner_a = Some(ModuleFile {
                    directory: PathBuf::from("/oa"),
                    file: PathBuf::from("/oa/lib.rs"),
                    module: vec![String::from("oa")],
                });
                let owner_b = Some(ModuleFile {
                    directory: PathBuf::from("/ob"),
                    file: PathBuf::from("/ob/lib.rs"),
                    module: vec![String::from("ob")],
                });

                let pairs = [
                    // 1. kind dominates all trailing fields
                    (
                        make(TargetKind::Bin, "z", "z", "z", "/z", owner_b.clone()),
                        make(TargetKind::Lib, "a", "a", "a", "/a", None),
                    ),
                    // 2. module dominates name, package, source, owner
                    (
                        make(TargetKind::Lib, "a", "z", "z", "/z", owner_b.clone()),
                        make(TargetKind::Lib, "b", "a", "a", "/a", None),
                    ),
                    // 3. name dominates package, source, owner
                    (
                        make(TargetKind::Lib, "m", "a", "z", "/z", owner_b.clone()),
                        make(TargetKind::Lib, "m", "b", "a", "/a", None),
                    ),
                    // 4. package dominates source, owner
                    (
                        make(TargetKind::Lib, "m", "n", "a", "/z", owner_b.clone()),
                        make(TargetKind::Lib, "m", "n", "b", "/a", None),
                    ),
                    // 5. source dominates owner
                    (
                        make(TargetKind::Lib, "m", "n", "p", "/a", owner_b.clone()),
                        make(TargetKind::Lib, "m", "n", "p", "/b", None),
                    ),
                    // 6. owner breaks final ties (None < Some(a) < Some(b))
                    (
                        make(TargetKind::Lib, "m", "n", "p", "/s", None),
                        make(TargetKind::Lib, "m", "n", "p", "/s", owner_a.clone()),
                    ),
                    (
                        make(TargetKind::Lib, "m", "n", "p", "/s", owner_a),
                        make(TargetKind::Lib, "m", "n", "p", "/s", owner_b),
                    ),
                ];

                for (left, right) in &pairs {
                    let expected = (
                        left.kind,
                        left.module(),
                        &left.name,
                        &left.package,
                        &left.source,
                        &left.owner,
                    )
                        .cmp(&(
                            right.kind,
                            right.module(),
                            &right.name,
                            &right.package,
                            &right.source,
                            &right.owner,
                        ));
                    assert_eq!(expected, Ordering::Less);
                    assert_eq!(left.cmp(right), Ordering::Less);
                    assert_eq!(right.cmp(left), Ordering::Greater);
                    assert_eq!(left.cmp(left), Ordering::Equal);
                }
            }
        }
    }

    mod partial_ord {
        mod partial_cmp {
            #![expect(
                clippy::expect_used,
                reason = "valid fixture package names must construct cleanly"
            )]
            use super::super::super::super::{ModuleFile, Target, TargetKind};
            use crate::workspace::{PackageName, TargetName};
            use core::cmp::Ordering;
            use std::path::PathBuf;

            #[test]
            fn agrees_with_total_target_ordering() {
                let bin_target = Target {
                    kind: TargetKind::Bin,
                    name: TargetName::try_new(String::from("z")).expect("target"),
                    package: PackageName::try_new(String::from("z")).expect("pkg"),
                    source: ModuleFile {
                        directory: PathBuf::from("/z"),
                        file: PathBuf::from("/z/main.rs"),
                        module: vec![String::from("z")],
                    },
                    owner: None,
                };
                let lib_target = Target {
                    kind: TargetKind::Lib,
                    name: TargetName::try_new(String::from("a")).expect("target"),
                    package: PackageName::try_new(String::from("a")).expect("pkg"),
                    source: ModuleFile {
                        directory: PathBuf::from("/a"),
                        file: PathBuf::from("/a/lib.rs"),
                        module: Vec::new(),
                    },
                    owner: None,
                };
                assert_eq!(bin_target.partial_cmp(&lib_target), Some(Ordering::Less));
                assert_eq!(lib_target.partial_cmp(&bin_target), Some(Ordering::Greater));
            }
        }
    }
}

mod workspace_relative {
    #[test]
    fn strips_alias_or_canonical_root() {
        super::super::test_support::path_controls::alias_stripping("leaf");
    }
}

mod testable_target_sources {
    #[test]
    fn selects_normalized_testable_library_and_binary_sources() {
        super::super::test_support::testable_sources_controls("fuzz");
    }
}

mod external_test_targets {
    #![expect(
        clippy::expect_used,
        reason = "fixture Cargo metadata must parse cleanly"
    )]
    use super::super::external_test_targets;
    use crate::workspace::{ExternalTestTarget, PackageName};
    use serde_json::json;

    #[test]
    fn discovers_only_eligible_unit_and_property_test_targets() {
        let metadata = json!({
            "workspace_members": ["pkg"],
            "packages": [{
                "id": "pkg",
                "name": "pkg",
                "features": {"default": ["active"], "active": [], "off": []},
                "targets": [
                    {"name": "pkg", "kind": ["lib"], "src_path": "/r/src/lib.rs"},
                    {"name": "unit", "kind": ["test"], "required-features": ["active"], "src_path": "/r/tests/unit.rs"},
                    {"name": "property", "kind": ["test"], "test": false, "src_path": "/r/tests/property.rs"},
                    {"name": "integration", "kind": ["test"], "src_path": "/r/tests/integration.rs"}
                ]
            }]
        });
        let pkg = PackageName::try_new("pkg".to_owned()).expect("pkg");
        let found = external_test_targets(&metadata, &pkg).expect("external targets");
        assert_eq!(found.unit(), Some(ExternalTestTarget::Unit));
        assert_eq!(found.property(), None);
        assert!(found.has_any());

        let unknown = PackageName::try_new("unknown".to_owned()).expect("unknown");
        let missing = external_test_targets(&metadata, &unknown).expect("missing pkg");
        assert!(!missing.has_any());
    }
}

mod workspace_member_packages {
    #[test]
    fn returns_only_validated_workspace_member_packages() {
        super::super::test_support::member_packages_controls("app");
    }
}

mod is_non_workspace_manifest {
    #![expect(
        clippy::expect_used,
        reason = "fixture Cargo metadata must resolve cleanly"
    )]
    use super::super::is_non_workspace_manifest;
    use crate::workspace::WorkspaceError;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    #[test]
    fn distinguishes_nested_standalone_manifests_from_workspace_members() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real_root = tmp.path().join("real_ws");
        fs::create_dir_all(&real_root).expect("real_ws");
        let link_root = tmp.path().join("link_ws");
        symlink(&real_root, &link_root).expect("link_ws");
        let canon_root = real_root.canonicalize().expect("canon_root");
        let real_metadata = json!({
            "workspace_members": ["root", "member"],
            "packages": [
                { "id": "root", "name": "root", "manifest_path": canon_root.join("Cargo.toml"), "targets": [] },
                { "id": "member", "name": "member", "manifest_path": canon_root.join("crates/member/Cargo.toml"), "targets": [] }
            ]
        });
        assert!(
            is_non_workspace_manifest(&link_root, Path::new("xtask/Cargo.toml"), &real_metadata)
                .expect("symlinked real workspace root resolves standalone manifest")
        );
        assert!(
            !is_non_workspace_manifest(
                &link_root,
                Path::new("crates/member/Cargo.toml"),
                &real_metadata,
            )
            .expect("symlinked real workspace root recognizes member manifest")
        );

        let root = Path::new("/graph_manifest");
        let metadata = json!({
            "workspace_members": ["root", "member"],
            "packages": [
                { "id": "root", "name": "root", "manifest_path": root.join("Cargo.toml"), "targets": [] },
                { "id": "member", "name": "member", "manifest_path": root.join("crates/member/Cargo.toml"), "targets": [] }
            ]
        });
        assert!(
            !is_non_workspace_manifest(root, Path::new("Cargo.toml"), &metadata).expect("root")
        );
        assert!(
            !is_non_workspace_manifest(root, Path::new("crates/member/Cargo.toml"), &metadata)
                .expect("member")
        );
        assert!(
            !is_non_workspace_manifest(
                root,
                Path::new("crates/member/fixtures/Cargo.toml"),
                &metadata,
            )
            .expect("nested manifest inside non-root member")
        );
        assert!(
            !is_non_workspace_manifest(root, Path::new("src/fixtures/Cargo.toml"), &metadata)
                .expect("under src")
        );
        assert!(
            !is_non_workspace_manifest(root, Path::new("xtask/src/main.rs"), &metadata)
                .expect("not manifest")
        );
        assert!(
            is_non_workspace_manifest(root, Path::new("xtask/Cargo.toml"), &metadata)
                .expect("standalone xtask")
        );
    }

    #[test]
    fn rejects_nonexistent_relative_workspace_root() {
        let metadata = json!({
            "workspace_members": [],
            "packages": []
        });
        let err = is_non_workspace_manifest(
            Path::new("nonexistent_relative_workspace_root"),
            Path::new("xtask/Cargo.toml"),
            &metadata,
        )
        .expect_err("nonexistent relative root must return Io error");
        assert!(matches!(err, WorkspaceError::Io(_)));

        let outside = is_non_workspace_manifest(
            Path::new("/graph_manifest"),
            Path::new("../outside/Cargo.toml"),
            &metadata,
        )
        .expect_err("parent escape must fail");
        assert!(matches!(
            outside,
            WorkspaceError::SourceOutsideWorkspace { path }
                if path == Path::new("../outside/Cargo.toml")
        ));

        let malformed = is_non_workspace_manifest(
            Path::new("/graph_manifest"),
            Path::new("xtask/Cargo.toml"),
            &json!({}),
        )
        .expect_err("malformed metadata must fail");
        assert!(matches!(
            malformed,
            WorkspaceError::InvalidMetadataField { field: "packages" }
        ));
    }
}

mod non_production_rust_reason {
    #![expect(
        clippy::expect_used,
        reason = "fixture Cargo metadata and virtual reads must resolve cleanly"
    )]
    use super::super::{NonProductionReason, non_production_rust_reason};
    use crate::workspace::WorkspaceError;
    use serde_json::json;
    use std::fs;
    use std::io;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    #[test]
    fn canonicalizes_existing_symlinked_workspace_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real_root = tmp.path().join("real_ws");
        fs::create_dir_all(&real_root).expect("real_ws");
        let link_root = tmp.path().join("link_ws");
        symlink(&real_root, &link_root).expect("link_ws");
        let canon_root = real_root.canonicalize().expect("canon_root");
        let real_metadata = json!({
            "workspace_members": ["demo"],
            "packages": [{
                "id": "demo",
                "name": "demo",
                "manifest_path": canon_root.join("Cargo.toml"),
                "targets": [
                    { "name": "demo", "kind": ["lib"], "src_path": canon_root.join("src/lib.rs") }
                ]
            }]
        });
        let empty_read = |_rel: &Path| Ok(None);
        assert_eq!(
            non_production_rust_reason(
                &link_root,
                Path::new("src/lib.rs"),
                &real_metadata,
                &empty_read,
            )
            .expect("symlinked real root resolves testable library"),
            None
        );
    }

    #[test]
    fn classifies_aux_targets_ineligible_targets_standalone_packages_and_orphans() {
        let root = Path::new("/graph_non_prod");
        let metadata = json!({
            "workspace_members": ["demo", "member"],
            "packages": [
                {
                    "id": "demo",
                    "name": "demo",
                    "manifest_path": root.join("Cargo.toml"),
                    "features": { "default": [], "extra": [] },
                    "targets": [
                        { "name": "build", "kind": ["custom-build"], "src_path": root.join("build.rs") },
                        { "name": "demo", "kind": ["lib"], "src_path": root.join("src/lib.rs") },
                        { "name": "gated", "kind": ["bin"], "required-features": ["extra"], "src_path": root.join("src/gated.rs") }
                    ]
                },
                {
                    "id": "member",
                    "name": "member",
                    "manifest_path": root.join("crates/member/Cargo.toml"),
                    "targets": [
                        { "name": "member", "kind": ["lib"], "src_path": root.join("crates/member/src/lib.rs") }
                    ]
                }
            ]
        });
        let read = |rel: &Path| {
            Ok((rel == Path::new("xtask/Cargo.toml")
                || rel == Path::new("crates/member/Cargo.toml"))
            .then(|| b"[package]\n".to_vec()))
        };

        assert_eq!(
            non_production_rust_reason(root, Path::new("build.rs"), &metadata, &read)
                .expect("build.rs"),
            Some(NonProductionReason::NonProductionCargoTarget)
        );
        assert_eq!(
            non_production_rust_reason(root, Path::new("tests/smoke.rs"), &metadata, &read)
                .expect("tests"),
            Some(NonProductionReason::NonProductionCargoTarget)
        );
        assert_eq!(
            non_production_rust_reason(
                root,
                Path::new("crates/member/tests/smoke.rs"),
                &metadata,
                &read,
            )
            .expect("non-root member tests"),
            Some(NonProductionReason::NonProductionCargoTarget)
        );
        assert_eq!(
            non_production_rust_reason(root, Path::new("src/gated.rs"), &metadata, &read)
                .expect("gated"),
            Some(NonProductionReason::IneligibleCargoTarget)
        );
        assert_eq!(
            non_production_rust_reason(root, Path::new("src/lib.rs"), &metadata, &read)
                .expect("testable lib"),
            None
        );
        assert_eq!(
            non_production_rust_reason(root, Path::new("xtask/src/main.rs"), &metadata, &read)
                .expect("xtask"),
            Some(NonProductionReason::NonWorkspaceCargoPackage)
        );
        assert_eq!(
            non_production_rust_reason(root, Path::new("src/orphan.rs"), &metadata, &read)
                .expect("orphan"),
            None
        );
        assert_eq!(
            non_production_rust_reason(
                root,
                Path::new("crates/member/src/orphan.rs"),
                &metadata,
                &read,
            )
            .expect("member orphan ignores member Cargo.toml"),
            None
        );
    }

    #[test]
    fn rejects_nonexistent_relative_workspace_root() {
        let metadata = json!({
            "workspace_members": [],
            "packages": []
        });
        let read = |_rel: &Path| Ok(None);
        let err = non_production_rust_reason(
            Path::new("nonexistent_relative_workspace_root"),
            Path::new("src/lib.rs"),
            &metadata,
            &read,
        )
        .expect_err("nonexistent relative root must return Io error");
        assert!(matches!(err, WorkspaceError::Io(_)));

        let bad_meta = json!({
            "workspace_members": ["demo"],
            "packages": [{
                "id": "demo",
                "name": "demo",
                "manifest_path": "/graph_non_prod/Cargo.toml",
            }]
        });
        let missing_targets = non_production_rust_reason(
            Path::new("/graph_non_prod"),
            Path::new("src/lib.rs"),
            &bad_meta,
            &read,
        )
        .expect_err("missing targets field must fail");
        assert!(matches!(
            missing_targets,
            WorkspaceError::InvalidMetadataField { field: "targets" }
        ));

        let failing_read = |_rel: &Path| Err(WorkspaceError::Io(io::Error::other("read failed")));
        let io_err = non_production_rust_reason(
            Path::new("/graph_non_prod"),
            Path::new("xtask/src/main.rs"),
            &metadata,
            &failing_read,
        )
        .expect_err("read closure error must propagate");
        assert!(matches!(io_err, WorkspaceError::Io(_)));

        let parent_err = non_production_rust_reason(
            Path::new("/graph_non_prod"),
            Path::new("../a.rs"),
            &metadata,
            &read,
        )
        .expect_err("parent component must fail");
        assert!(matches!(
            parent_err,
            WorkspaceError::CapturedParentComponent { path } if path == Path::new("../a.rs")
        ));
    }

    #[test]
    fn rejects_malformed_package_and_target_metadata_fields() {
        let read = |_rel: &Path| Ok(None);
        let missing_cases = [
            (
                json!({
                    "workspace_members": ["demo"],
                    "packages": [{ "id": "demo", "name": "demo", "targets": [] }]
                }),
                "manifest_path",
            ),
            (
                json!({
                    "workspace_members": ["demo"],
                    "packages": [{
                        "id": "demo",
                        "name": "demo",
                        "manifest_path": "/graph_non_prod/Cargo.toml",
                        "targets": [{ "name": "demo", "kind": ["lib"] }]
                    }]
                }),
                "src_path",
            ),
        ];
        for (bad, expected_key) in missing_cases {
            let key_err = non_production_rust_reason(
                Path::new("/graph_non_prod"),
                Path::new("src/lib.rs"),
                &bad,
                &read,
            )
            .expect_err("missing metadata field must fail");
            assert!(matches!(
                key_err,
                WorkspaceError::MissingMetadataField { key } if key == expected_key
            ));
        }
        let invalid_cases = [
            (
                json!({
                    "workspace_members": ["demo"],
                    "packages": [{
                        "id": "demo",
                        "name": "demo",
                        "manifest_path": "/graph_non_prod/Cargo.toml",
                        "features": "not-an-object",
                        "targets": []
                    }]
                }),
                "features",
            ),
            (
                json!({
                    "workspace_members": ["demo"],
                    "packages": [{
                        "id": "demo",
                        "name": "demo",
                        "manifest_path": "/graph_non_prod/Cargo.toml",
                        "targets": [{ "name": "demo", "src_path": "/graph_non_prod/src/lib.rs" }]
                    }]
                }),
                "kind",
            ),
            (
                json!({
                    "workspace_members": ["demo"],
                    "packages": [{
                        "id": "demo",
                        "name": "demo",
                        "manifest_path": "/graph_non_prod/Cargo.toml",
                        "targets": [{
                            "name": "demo",
                            "kind": ["lib"],
                            "src_path": "/graph_non_prod/src/lib.rs",
                            "required-features": "not-an-array"
                        }]
                    }]
                }),
                "required-features",
            ),
        ];
        for (bad, expected_field) in invalid_cases {
            let field_err = non_production_rust_reason(
                Path::new("/graph_non_prod"),
                Path::new("src/lib.rs"),
                &bad,
                &read,
            )
            .expect_err("invalid metadata field must fail");
            assert!(matches!(
                field_err,
                WorkspaceError::InvalidMetadataField { field } if field == expected_field
            ));
        }
    }
}

mod non_production_reason {
    mod as_str {
        use super::super::super::NonProductionReason;

        #[test]
        fn renders_stable_label_for_every_variant() {
            assert_eq!(
                NonProductionReason::IneligibleCargoTarget.as_str(),
                "ineligible Cargo target"
            );
            assert_eq!(
                NonProductionReason::NonProductionCargoTarget.as_str(),
                "non-production Cargo target"
            );
            assert_eq!(
                NonProductionReason::NonWorkspaceCargoPackage.as_str(),
                "non-workspace Cargo package"
            );
        }
    }
}
