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

mod workspace_member_packages {
    #[test]
    fn returns_only_validated_workspace_member_packages() {
        super::super::test_support::member_packages_controls("app");
    }
}
