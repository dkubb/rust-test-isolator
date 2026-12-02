//! Property tests for Cargo module graph discovery.

#![expect(
    clippy::inline_modules,
    reason = "each nested module supplies an owning function name to the test harness"
)]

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
        }
    }
}

mod target {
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
