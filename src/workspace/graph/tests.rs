//! Boundary unit tests for Cargo module graph discovery.

#![expect(
    clippy::inline_modules,
    reason = "each nested module supplies an owning function name to the test harness"
)]

mod configured_for_tests {
    #[test]
    fn requires_a_cfg_attribute_that_implies_test() {
        super::super::test_support::check_test_attribute("unix");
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
