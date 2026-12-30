//! Property tests for Cargo module graph discovery.

#![expect(
    clippy::inline_modules,
    reason = "each nested module supplies an owning function name to the test harness"
)]

mod all_production_targets_at {
    #![expect(
        clippy::expect_used,
        reason = "generated module names must resolve cleanly"
    )]
    use super::super::all_production_targets_at;
    use super::super::test_support::cases;
    use crate::workspace::{
        BadPackageName, BadTargetName, PackageNameError, TargetNameError, WorkspaceError,
    };
    use proptest::{prop_assert, prop_assert_eq};
    use serde_json::json;
    use std::path::{Path, PathBuf};

    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn enumerates_generated_child_modules_without_test_files(
            child in "mod_[a-z]{1,6}",
            feature in "feat_[a-z]{1,6}",
        ) {
            let root = Path::new("/graph_all_prop");
            let child_rel = format!("src/{child}.rs");
            let lib_src = format!("mod {child};\n#[cfg(test)] mod tests;\n");
            let inactive_feature = format!("{feature}_off");
            let read = |rel: &Path| {
                Ok(if rel == Path::new("src/lib.rs") {
                    Some(lib_src.as_bytes().to_vec())
                } else if rel == Path::new(&child_rel) {
                    Some(b"pub fn ok() {}\n".to_vec())
                } else if matches!(
                    rel.to_str(),
                    Some("src/enabled.rs" | "src/inactive.rs" | "src/no_tests.rs")
                ) {
                    Some(b"pub fn target() {}\n".to_vec())
                } else if rel == Path::new("src/tests.rs") {
                    Some(b"#[test] fn t() {}\n".to_vec())
                } else {
                    None
                })
            };
            let metadata = json!({
                "workspace_members": ["pkg"],
                "packages": [
                    {
                        "id": "other",
                        "name": "other",
                        "targets": [{"name": "other", "kind": ["lib"], "src_path": root.join("src/inactive.rs")}]
                    },
                    {
                        "id": "pkg",
                        "name": "pkg",
                        "features": {
                            "default": [feature],
                            feature.clone(): [],
                            inactive_feature.clone(): []
                        },
                        "targets": [
                            {"name": "build", "kind": ["custom-build"], "src_path": root.join("build.rs")},
                            {"name": "pkg", "kind": ["lib"], "src_path": root.join("src/lib.rs")},
                            {"name": "enabled", "kind": ["bin"], "required-features": [feature], "src_path": root.join("src/enabled.rs")},
                            {"name": "inactive", "kind": ["bin"], "required-features": [inactive_feature], "src_path": root.join("src/inactive.rs")},
                            {"name": "no-tests", "kind": ["bin"], "test": false, "src_path": root.join("src/no_tests.rs")}
                        ]
                    }
                ]
            });
            let targets = all_production_targets_at(root, &metadata, &read).expect("targets");
            let mut files: Vec<&Path> = targets.iter().map(|target| target.source().file()).collect();
            files.sort();
            let mut expected = [
                root.join("src/enabled.rs"),
                root.join(&child_rel),
                root.join("src/lib.rs"),
            ];
            expected.sort();
            let expected_refs: Vec<&Path> = expected.iter().map(PathBuf::as_path).collect();
            prop_assert_eq!(files, expected_refs);
            let empty = json!({});
            prop_assert!(all_production_targets_at(root, &empty, &read).is_err());
            let malformed_member = json!({
                "workspace_members": [null],
                "packages": [{"id": "pkg", "name": "pkg", "targets": []}]
            });
            prop_assert!(all_production_targets_at(root, &malformed_member, &read).is_err());

            let bad_pkg_name = format!("-{child}");
            let bad_pkg = json!({
                "workspace_members": ["bad"],
                "packages": [{
                    "id": "bad",
                    "name": bad_pkg_name,
                    "targets": [{"name": "ok", "kind": ["lib"], "src_path": root.join("src/lib.rs")}]
                }]
            });
            let bad_pkg_rejected = matches!(
                all_production_targets_at(root, &bad_pkg, &read),
                Err(WorkspaceError::InvalidPackageName {
                    value,
                    source: PackageNameError::ValidPackageName(BadPackageName::InvalidStart),
                }) if value == bad_pkg_name
            );
            prop_assert!(bad_pkg_rejected);

            let bad_tgt_name = format!("{child}\nbin");
            let bad_tgt = json!({
                "workspace_members": ["pkg"],
                "packages": [{
                    "id": "pkg",
                    "name": "pkg",
                    "targets": [{"name": bad_tgt_name, "kind": ["lib"], "src_path": root.join("src/lib.rs")}]
                }]
            });
            let bad_tgt_rejected = matches!(
                all_production_targets_at(root, &bad_tgt, &read),
                Err(WorkspaceError::InvalidTargetName {
                    value,
                    source: TargetNameError::ValidTargetName(BadTargetName),
                }) if value == bad_tgt_name
            );
            prop_assert!(bad_tgt_rejected);
        }
    }
}

mod configured_for_tests {
    use super::super::test_support::{cases, check_test_attribute};

    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn classifies_conditions_with_another_configuration(flag in "platform_[a-z]{1,8}") {
            check_test_attribute(&flag);
        }
    }
}

mod configured_inactive_on_host {
    #![expect(
        clippy::expect_used,
        reason = "generated cfg attribute strings are valid Rust syntax"
    )]
    use super::super::configured_inactive_on_host;
    use super::super::test_support::cases;
    use proptest::prop_assert;
    use verus_syn::{Attribute, parse::Parser as _};

    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn marks_non_host_target_os_inactive_and_unknown_features_active(
            feature in "feat_[a-z]{1,8}",
            fake_os in "plan9_[a-z]{1,6}",
        ) {
            let parse = |src: &str| {
                Attribute::parse_outer
                    .parse_str(src)
                    .expect("valid attribute")
                    .pop()
                    .expect("one attribute")
            };
            let os_attr = format!("#[cfg(target_os = \"{fake_os}\")]");
            let not_os_attr = format!("#[cfg(not(target_os = \"{fake_os}\"))]");
            let all_attr = format!("#[cfg(all(feature = \"{feature}\", target_os = \"{fake_os}\"))]");
            let feat_attr = format!("#[cfg(feature = \"{feature}\")]");
            prop_assert!(configured_inactive_on_host(&parse(&os_attr)));
            prop_assert!(!configured_inactive_on_host(&parse(&not_os_attr)));
            prop_assert!(configured_inactive_on_host(&parse(&all_attr)));
            prop_assert!(!configured_inactive_on_host(&parse(&feat_attr)));
        }
    }
}

mod explicit_module_path {
    use super::super::test_support::{cases, explicit_path_cases};

    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn validates_generated_module_path_attributes(name in "leaf_[a-z]{1,7}") {
            explicit_path_cases(&name);
        }
    }
}

mod is_test_module {
    use super::super::test_support::{cases, check_suite_module};

    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn distinguishes_suite_names_from_other_modules(name in "module_[a-z]{1,8}") {
            check_suite_module(&name);
        }
    }
}

mod module_file {
    mod directory {
        use super::super::super::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn returns_the_generated_directory(name in "leaf_[a-z]{1,6}") {
                super::super::super::test_support::owner_provenance(&name);
            }
        }
    }

    mod file {
        use super::super::super::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn returns_the_generated_file(name in "leaf_[a-z]{1,6}") {
                super::super::super::test_support::owner_provenance(&name);
            }
        }
    }

    mod module {
        use super::super::super::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn returns_the_generated_module_path(name in "leaf_[a-z]{1,6}") {
                super::super::super::test_support::owner_provenance(&name);
            }
        }
    }
}

mod module_path {
    use super::super::test_support::cases;
    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn handles_generated_feature_names(feature in "path_[a-z]{1,7}") {
            super::super::test_support::attribute_cases(&feature);
        }
    }
}

mod normalize_relative {
    use super::super::test_support::cases;
    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn normalizes_generated_segments(name in "item_[a-z]{1,7}") {
            super::super::test_support::path_controls::path_normalization(&name);
        }
    }
}

mod resolve_module_path {
    use super::super::test_support::{cases, resolve_path_cases};

    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn resolves_generated_relative_module_paths(name in "item_[a-z]{1,7}") {
            resolve_path_cases(&name);
        }
    }
}

mod source_targets_at {
    use super::super::test_support::cases;
    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn selects_each_captured_module(name in "item_[a-z]{1,7}") {
            super::super::test_support::captured_target(&name);
        }
    }
}

mod source_targets_from {
    use super::super::test_support::cases;
    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn distinguishes_generated_target_owners(name in "snapshot_[a-z]{1,7}") {
            super::super::test_support::target_graph(&name);
            super::super::test_support::module_routing_controls(&name);
            super::super::test_support::target_eligibility_controls(&name);
        }
    }
}

mod target {
    mod key {
        #![expect(
            clippy::expect_used,
            reason = "generated Cargo package and target names must resolve cleanly"
        )]
        use super::super::super::source_targets_at;
        use super::super::super::test_support::cases;
        use crate::workspace::{PackageName, TargetKey, TargetKind, TargetName};
        use proptest::prelude::*;
        use serde_json::json;
        use std::path::Path;

        proptest! {
            #![proptest_config(cases())]
            #[test]
            fn projects_generated_package_kind_and_target_names(
                pkg in "pkg_[a-z]{1,6}",
                kind in any::<TargetKind>(),
                target_name in "tgt_[a-z]{1,6}",
            ) {
                let root = Path::new("/graph_key_prop");
                let metadata = json!({
                    "workspace_members": [pkg],
                    "packages": [{
                        "id": pkg,
                        "name": pkg,
                        "targets": [{
                            "name": target_name,
                            "kind": [kind.as_str()],
                            "src_path": root.join("src/entry.rs")
                        }]
                    }]
                });
                let targets = source_targets_at(root, Path::new("src/entry.rs"), &metadata, &|rel| {
                    Ok((rel == Path::new("src/entry.rs")).then_some(Vec::new()))
                })
                .expect("target");
                let target = targets.first().expect("one target");
                prop_assert_eq!(
                    target.key(),
                    TargetKey::new(
                        PackageName::try_new(pkg).expect("pkg"),
                        kind,
                        TargetName::try_new(target_name).expect("target_name"),
                    )
                );
            }
        }
    }

    mod module {
        use super::super::super::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn delegates_to_source_module_path(name in "leaf_[a-z]{1,6}") {
                super::super::super::test_support::owner_provenance(&name);
            }
        }
    }

    mod module_dir {
        use super::super::super::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn roots_each_named_source(name in "module_[a-z]{1,7}") {
                super::super::super::test_support::directory(&name);
            }
        }
    }

    mod owner {
        use super::super::super::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn binds_generated_nested_test_suites(name in "leaf_[a-z]{1,6}") {
                super::super::super::test_support::owner_provenance(&name);
            }
        }
    }

    mod source {
        use super::super::super::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn exposes_generated_target_provenance(name in "leaf_[a-z]{1,6}") {
                super::super::super::test_support::owner_provenance(&name);
            }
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
            use proptest::prelude::*;
            use std::path::PathBuf;

            proptest! {
                #![proptest_config(super::super::super::super::test_support::cases())]
                #[test]
                fn matches_six_component_tuple_order_for_all_generated_targets(
                    kind_a in any::<TargetKind>(),
                    kind_b in any::<TargetKind>(),
                    mod_a in "[a-c]",
                    mod_b in "[a-c]",
                    name_a in "[a-c]",
                    name_b in "[a-c]",
                    pkg_a in "[a-c]",
                    pkg_b in "[a-c]",
                    dir_a in "[a-c]",
                    dir_b in "[a-c]",
                    owner_a in prop::option::of("[a-c]"),
                    owner_b in prop::option::of("[a-c]"),
                ) {
                    let make = |kind, module_seg: String, name, package, dir: String, own: Option<String>| Target {
                        kind,
                        name: TargetName::try_new(name).expect("target"),
                        package: PackageName::try_new(package).expect("pkg"),
                        source: ModuleFile {
                            directory: PathBuf::from(format!("/{dir}")),
                            file: PathBuf::from(format!("/{dir}/f.rs")),
                            module: vec![module_seg],
                        },
                        owner: own.map(|label| ModuleFile {
                            directory: PathBuf::from(format!("/o/{label}")),
                            file: PathBuf::from(format!("/o/{label}/lib.rs")),
                            module: vec![label],
                        }),
                    };
                    let left = make(kind_a, mod_a, name_a, pkg_a, dir_a, owner_a);
                    let right = make(kind_b, mod_b, name_b, pkg_b, dir_b, owner_b);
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
                    prop_assert_eq!(left.cmp(&right), expected);
                    prop_assert_eq!(right.cmp(&left), expected.reverse());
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
            use proptest::prelude::*;
            use std::path::PathBuf;

            proptest! {
                #![proptest_config(super::super::super::super::test_support::cases())]
                #[test]
                fn matches_total_cmp_for_generated_targets(
                    mod_a in "[a-z]{1,4}",
                    mod_b in "[a-z]{1,4}",
                    name_a in "[a-z]{1,4}",
                    name_b in "[a-z]{1,4}",
                ) {
                    let left = Target {
                        kind: TargetKind::Lib,
                        name: TargetName::try_new(name_a).expect("target"),
                        package: PackageName::try_new(String::from("p")).expect("pkg"),
                        source: ModuleFile {
                            directory: PathBuf::from("/p"),
                            file: PathBuf::from("/p/a.rs"),
                            module: vec![mod_a],
                        },
                        owner: None,
                    };
                    let right = Target {
                        kind: TargetKind::Lib,
                        name: TargetName::try_new(name_b).expect("target"),
                        package: PackageName::try_new(String::from("p")).expect("pkg"),
                        source: ModuleFile {
                            directory: PathBuf::from("/p"),
                            file: PathBuf::from("/p/b.rs"),
                            module: vec![mod_b],
                        },
                        owner: None,
                    };
                    prop_assert_eq!(left.partial_cmp(&right), Some(left.cmp(&right)));
                }
            }
        }
    }
}

mod workspace_relative {
    use super::super::test_support::cases;
    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn strips_generated_alias_paths(name in "item_[a-z]{1,7}") {
            super::super::test_support::path_controls::alias_stripping(&name);
        }
    }
}

mod testable_target_sources {
    use super::super::test_support::cases;
    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn filters_ineligible_targets_for_generated_features(feature in "feat_[a-z]{1,6}") {
            super::super::test_support::testable_sources_controls(&feature);
        }
    }
}

mod external_test_targets {
    #![expect(
        clippy::expect_used,
        reason = "generated Cargo metadata must resolve cleanly"
    )]
    use super::super::external_test_targets;
    use super::super::test_support::cases;
    use crate::workspace::{ExternalTestTarget, PackageName};
    use proptest::prelude::*;
    use serde_json::json;

    proptest! {
        #![proptest_config(cases())]
        #[test]
        fn discovers_generated_unit_and_property_presence(
            pkg in "pkg_[a-z]{1,6}",
            has_unit in any::<bool>(),
            has_property in any::<bool>(),
        ) {
            let targets: Vec<_> = [
                Some(json!({"name": pkg, "kind": ["lib"], "src_path": "/r/src/lib.rs"})),
                has_unit.then(|| json!({"name": "unit", "kind": ["test"], "src_path": "/r/tests/unit.rs"})),
                has_property.then(|| json!({"name": "property", "kind": ["test"], "src_path": "/r/tests/property.rs"})),
                Some(json!({"name": "other", "kind": ["test"], "src_path": "/r/tests/other.rs"})),
            ]
            .into_iter()
            .flatten()
            .collect();
            let metadata = json!({
                "workspace_members": [pkg],
                "packages": [{"id": pkg, "name": pkg, "targets": targets}]
            });
            let pkg_name = PackageName::try_new(pkg).expect("valid package name");
            let found = external_test_targets(&metadata, &pkg_name).expect("external targets");
            prop_assert_eq!(found.unit(), has_unit.then_some(ExternalTestTarget::Unit));
            prop_assert_eq!(found.property(), has_property.then_some(ExternalTestTarget::Property));
            prop_assert_eq!(found.has_any(), has_unit || has_property);
        }
    }
}

mod workspace_member_packages {
    use super::super::test_support::cases;
    proptest::proptest! {
        #![proptest_config(cases())]
        #[test]
        fn filters_workspace_members_for_generated_ids(member in "pkg_[a-z]{1,6}") {
            super::super::test_support::member_packages_controls(&member);
        }
    }
}

mod is_non_workspace_manifest {
    #![expect(
        clippy::expect_used,
        reason = "generated directory names form valid relative manifest paths"
    )]
    use super::super::is_non_workspace_manifest;
    use super::super::test_support::cases;
    use crate::workspace::WorkspaceError;
    use proptest::prelude::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    proptest! {
        #![proptest_config(cases())]
        #[test]
        fn marks_nested_directory_manifests_outside_members_as_non_workspace(
            dir in "tool_[a-z]{1,8}",
        ) {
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
            let nested = PathBuf::from(format!("{dir}/Cargo.toml"));
            prop_assert!(
                is_non_workspace_manifest(&link_root, &nested, &real_metadata)
                    .expect("symlinked real root resolves standalone manifest")
            );
            prop_assert!(
                !is_non_workspace_manifest(
                    &link_root,
                    Path::new("crates/member/Cargo.toml"),
                    &real_metadata,
                )
                .expect("symlinked real root recognizes member manifest")
            );

            let root = Path::new("/graph_manifest_prop");
            let metadata = json!({
                "workspace_members": ["root", "member"],
                "packages": [
                    { "id": "root", "name": "root", "manifest_path": root.join("Cargo.toml"), "targets": [] },
                    { "id": "member", "name": "member", "manifest_path": root.join("crates/member/Cargo.toml"), "targets": [] }
                ]
            });
            prop_assert!(is_non_workspace_manifest(root, &nested, &metadata).expect("nested"));
            let not_manifest = PathBuf::from(format!("{dir}/src/main.rs"));
            prop_assert!(
                !is_non_workspace_manifest(root, &not_manifest, &metadata).expect("non-manifest")
            );
            prop_assert!(
                !is_non_workspace_manifest(root, Path::new("Cargo.toml"), &metadata)
                    .expect("root manifest")
            );
            prop_assert!(
                !is_non_workspace_manifest(root, Path::new("crates/member/Cargo.toml"), &metadata)
                    .expect("member manifest")
            );
            let under_src = PathBuf::from(format!("src/{dir}/Cargo.toml"));
            prop_assert!(!is_non_workspace_manifest(root, &under_src, &metadata).expect("under src"));
            let under_member = PathBuf::from(format!("crates/member/{dir}/Cargo.toml"));
            prop_assert!(
                !is_non_workspace_manifest(root, &under_member, &metadata).expect("under member")
            );

            let outside = PathBuf::from(format!("../{dir}/Cargo.toml"));
            let outside_err = is_non_workspace_manifest(root, &outside, &metadata)
                .expect_err("parent escape fails");
            let is_outside = matches!(
                outside_err,
                WorkspaceError::SourceOutsideWorkspace { path } if path == outside
            );
            prop_assert!(is_outside);

            let malformed_err = is_non_workspace_manifest(root, &nested, &json!({}))
                .expect_err("malformed metadata fails");
            let is_malformed = matches!(
                malformed_err,
                WorkspaceError::InvalidMetadataField { field: "packages" }
            );
            prop_assert!(is_malformed);

            let rel_root = PathBuf::from(format!("missing_rel_root_{dir}"));
            let err = is_non_workspace_manifest(&rel_root, &nested, &metadata)
                .expect_err("nonexistent relative root fails");
            let is_io = matches!(err, WorkspaceError::Io(_));
            prop_assert!(is_io);
        }
    }
}

mod non_production_rust_reason {
    #![expect(
        clippy::expect_used,
        reason = "generated identifiers form valid workspace paths"
    )]
    use super::super::test_support::cases;
    use super::super::{NonProductionReason, non_production_rust_reason};
    use crate::workspace::WorkspaceError;
    use proptest::prelude::*;
    use serde_json::json;
    use std::fs;
    use std::io;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    proptest! {
        #![proptest_config(cases())]
        #[test]
        fn classifies_aux_dirs_and_standalone_packages_for_generated_names(
            stem in "[a-z]{1,8}",
            standalone in "tool_[a-z]{1,6}",
        ) {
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
            prop_assert_eq!(
                non_production_rust_reason(
                    &link_root,
                    Path::new("src/lib.rs"),
                    &real_metadata,
                    &empty_read,
                )
                .expect("symlinked real root resolves testable library"),
                None
            );

            let root = Path::new("/graph_non_prod_prop");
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
                            { "name": "gated", "kind": ["bin"], "required-features": ["extra"], "src_path": root.join(format!("src/gated_{stem}.rs")) }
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
            let nested_manifest = PathBuf::from(format!("{standalone}/Cargo.toml"));
            let read = |rel: &Path| {
                Ok((rel == nested_manifest || rel == Path::new("crates/member/Cargo.toml"))
                    .then(|| b"[package]\n".to_vec()))
            };

            prop_assert_eq!(
                non_production_rust_reason(root, Path::new("build.rs"), &metadata, &read)
                    .expect("build.rs"),
                Some(NonProductionReason::NonProductionCargoTarget)
            );
            let gated_path = PathBuf::from(format!("src/gated_{stem}.rs"));
            prop_assert_eq!(
                non_production_rust_reason(root, &gated_path, &metadata, &read).expect("gated"),
                Some(NonProductionReason::IneligibleCargoTarget)
            );
            prop_assert_eq!(
                non_production_rust_reason(root, Path::new("src/lib.rs"), &metadata, &read)
                    .expect("lib.rs"),
                None
            );
            for aux in ["tests", "examples", "benches"] {
                let aux_path = PathBuf::from(format!("{aux}/{stem}.rs"));
                prop_assert_eq!(
                    non_production_rust_reason(root, &aux_path, &metadata, &read).expect("aux"),
                    Some(NonProductionReason::NonProductionCargoTarget)
                );
                let member_aux_path = PathBuf::from(format!("crates/member/{aux}/{stem}.rs"));
                prop_assert_eq!(
                    non_production_rust_reason(root, &member_aux_path, &metadata, &read)
                        .expect("non-root member aux"),
                    Some(NonProductionReason::NonProductionCargoTarget)
                );
            }
            let pkg_path = PathBuf::from(format!("{standalone}/src/{stem}.rs"));
            prop_assert_eq!(
                non_production_rust_reason(root, &pkg_path, &metadata, &read).expect("pkg"),
                Some(NonProductionReason::NonWorkspaceCargoPackage)
            );
            let orphan_path = PathBuf::from(format!("src/{stem}_orphan.rs"));
            prop_assert_eq!(
                non_production_rust_reason(root, &orphan_path, &metadata, &read).expect("orphan"),
                None
            );
            let member_orphan_path = PathBuf::from(format!("crates/member/src/{stem}_orphan.rs"));
            prop_assert_eq!(
                non_production_rust_reason(root, &member_orphan_path, &metadata, &read)
                    .expect("member orphan"),
                None
            );

            let bad_meta = json!({
                "workspace_members": ["demo"],
                "packages": [{
                    "id": "demo",
                    "name": "demo",
                    "manifest_path": root.join("Cargo.toml"),
                }]
            });
            let missing_targets =
                non_production_rust_reason(root, Path::new("src/lib.rs"), &bad_meta, &read)
                    .expect_err("missing targets fails");
            let is_missing_targets = matches!(
                missing_targets,
                WorkspaceError::InvalidMetadataField { field: "targets" }
            );
            prop_assert!(is_missing_targets);

            let failing_read =
                |_rel: &Path| Err(WorkspaceError::Io(io::Error::other("read failed")));
            let read_err = non_production_rust_reason(root, &pkg_path, &metadata, &failing_read)
                .expect_err("read closure error propagates");
            let is_read_io = matches!(read_err, WorkspaceError::Io(_));
            prop_assert!(is_read_io);

            let parent_path = PathBuf::from(format!("../{stem}.rs"));
            let parent_err = non_production_rust_reason(root, &parent_path, &metadata, &read)
                .expect_err("parent component must fail");
            let is_parent = matches!(
                parent_err,
                WorkspaceError::CapturedParentComponent { path } if path == parent_path
            );
            prop_assert!(is_parent);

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
                            "manifest_path": root.join("Cargo.toml"),
                            "targets": [{ "name": "demo", "kind": ["lib"] }]
                        }]
                    }),
                    "src_path",
                ),
            ];
            for (bad, expected_key) in missing_cases {
                let err = non_production_rust_reason(root, Path::new("src/lib.rs"), &bad, &read)
                    .expect_err("missing metadata field fails");
                let is_key = matches!(
                    err,
                    WorkspaceError::MissingMetadataField { key } if key == expected_key
                );
                prop_assert!(is_key);
            }
            let invalid_cases = [
                (
                    json!({
                        "workspace_members": ["demo"],
                        "packages": [{
                            "id": "demo",
                            "name": "demo",
                            "manifest_path": root.join("Cargo.toml"),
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
                            "manifest_path": root.join("Cargo.toml"),
                            "targets": [{ "name": "demo", "src_path": root.join("src/lib.rs") }]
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
                            "manifest_path": root.join("Cargo.toml"),
                            "targets": [{
                                "name": "demo",
                                "kind": ["lib"],
                                "src_path": root.join("src/lib.rs"),
                                "required-features": "not-an-array"
                            }]
                        }]
                    }),
                    "required-features",
                ),
            ];
            for (bad, expected_field) in invalid_cases {
                let err = non_production_rust_reason(root, Path::new("src/lib.rs"), &bad, &read)
                    .expect_err("invalid metadata field fails");
                let is_field = matches!(
                    err,
                    WorkspaceError::InvalidMetadataField { field } if field == expected_field
                );
                prop_assert!(is_field);
            }
            let rel_root = PathBuf::from(format!("missing_rel_root_{stem}"));
            let err = non_production_rust_reason(&rel_root, Path::new("src/lib.rs"), &metadata, &read)
                .expect_err("nonexistent relative root fails");
            let is_io = matches!(err, WorkspaceError::Io(_));
            prop_assert!(is_io);
        }
    }
}

mod non_production_reason {
    mod as_str {
        use super::super::super::NonProductionReason;
        use super::super::super::test_support::cases;
        use proptest::prelude::*;

        const REASONS: [NonProductionReason; 3] = [
            NonProductionReason::IneligibleCargoTarget,
            NonProductionReason::NonProductionCargoTarget,
            NonProductionReason::NonWorkspaceCargoPackage,
        ];

        proptest! {
            #![proptest_config(cases())]
            #[test]
            fn labels_are_non_empty_and_distinct(index in 0..REASONS.len()) {
                #[expect(
                    clippy::indexing_slicing,
                    reason = "proptest index is bounded by 0..REASONS.len()"
                )]
                let reason = REASONS[index];
                prop_assert!(!reason.as_str().is_empty());
                for (other_idx, other) in REASONS.iter().enumerate() {
                    prop_assert_eq!(reason.as_str() == other.as_str(), index == other_idx);
                }
            }
        }
    }
}
