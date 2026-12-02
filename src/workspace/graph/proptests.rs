//! Property tests for Cargo module graph discovery.

#![expect(
    clippy::inline_modules,
    reason = "each nested module supplies an owning function name to the test harness"
)]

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
