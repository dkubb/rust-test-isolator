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
