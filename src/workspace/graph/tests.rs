//! Boundary unit tests for Cargo module graph discovery.

#![expect(
    clippy::inline_modules,
    reason = "each nested module supplies an owning function name to the test harness"
)]

mod normalize_relative {
    #[test]
    fn normalizes_current_and_parent_components() {
        super::super::test_support::path_controls::path_normalization("leaf");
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
}

mod target {
    mod module_dir {
        #[test]
        fn roots_children_at_the_declared_source() {
            super::super::super::test_support::directory("reader");
        }
    }
}

mod workspace_relative {
    #[test]
    fn strips_alias_or_canonical_root() {
        super::super::test_support::path_controls::alias_stripping("leaf");
    }
}
