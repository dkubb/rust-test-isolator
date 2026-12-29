#![expect(
    clippy::inline_modules,
    reason = "each nested module supplies an owning function name to the test harness"
)]

mod call_sites {
    mod visit {
        mod visit_expr {
            use crate::selection::test_support::cases;
            proptest::proptest! {
                #![proptest_config(cases())]
                #[test]
                fn observes_only_the_generated_call_site(name in "call_[a-z]{1,6}", padding in "[ \n]{1,4}") {
                    super::super::super::super::test_support::call_locations(&name, &padding);
                }
            }
        }
    }
}

mod index {
    mod from_source {
        use crate::selection::test_support::cases;
        proptest::proptest! {
        #![proptest_config(cases())] #[test] fn checks_generated_names(name in "item_[a-z]{1,8}") { super::super::super::test_support::source_graph(&name); } }
    }

    mod parse {
        use crate::selection::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn preserves_generated_source_owners(scope in "zone_[a-z]{1,8}", suffix in "[A-Z][a-z]{1,5}", value in 0..u16::MAX) {
                let owner = format!("HTTP2{suffix}");
                let snake = format!("http2_{}", suffix.to_lowercase());
                super::super::super::test_support::index_contract(&scope,&owner,&snake,value);
            }
        }
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn preserves_generated_contextual_owners(name in "item_[a-z]{1,8}") {
                super::super::super::test_support::keyword_source(&name);
                super::super::super::test_support::module_roles(&name);
            }
        }
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            #[expect(
                clippy::expect_used,
                reason = "generated const-generic raw control and raw-escaped impls must index distinctly"
            )]
            fn keeps_const_generic_control_and_raw_escaped_owners_distinct(
                owner in "Tag[A-Z][a-z]{1,4}",
                method in "fn_[a-z]{1,5}",
            ) {
                let nl_source = format!(
                    "impl {owner}<{{ r\"a\nb\".len() }}> {{ pub fn {method}() {{}} }}\n\
                     impl {owner}<{{ r\"a\\nb\".len() }}> {{ pub fn {method}() {{}} }}\n"
                );
                let nl_index = super::super::super::Index::parse(&[], &nl_source)
                    .expect("distinct const-generic raw newline and raw escape literals");
                let nl_keys: Vec<&str> = nl_index
                    .functions
                    .keys()
                    .map(|key| key.as_inner().as_str())
                    .collect();
                proptest::prop_assert_eq!(
                    nl_keys,
                    vec![
                        format!("{owner} < {{ r\"a\nb\" . len () }} >::{method}"),
                        format!("{owner} < {{ r\"a\\nb\" . len () }} >::{method}"),
                    ]
                );

                let tab_source = format!(
                    "impl {owner}<{{ r\"a\tb\".len() }}> {{ pub fn {method}() {{}} }}\n\
                     impl {owner}<{{ r\"a\\tb\".len() }}> {{ pub fn {method}() {{}} }}\n"
                );
                let tab_index = super::super::super::Index::parse(&[], &tab_source)
                    .expect("distinct const-generic raw tab and raw escape literals");
                let tab_keys: Vec<&str> = tab_index
                    .functions
                    .keys()
                    .map(|key| key.as_inner().as_str())
                    .collect();
                proptest::prop_assert_eq!(
                    tab_keys,
                    vec![
                        format!("{owner} < {{ r\"a\tb\" . len () }} >::{method}"),
                        format!("{owner} < {{ r\"a\\tb\" . len () }} >::{method}"),
                    ]
                );
            }
        }
    }
}

mod definition {
    mod prefix {
        use crate::selection::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn preserves_lexical_contract_components(scope in "zone_[a-z]{1,8}") {
                super::super::super::test_support::prefixes(&scope);
            }
        }
    }
}

mod suite_key {
    mod class {
        use super::super::super::{Index, SuiteKey};
        use crate::selection::test_support::cases;
        use proptest::{prop_assert_eq, prop_oneof, strategy::Just};

        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn exposes_generated_suite_class(
                owner in "owner_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
            ) {
                let source = format!("#[cfg(test)] mod {suite} {{ mod {owner} {{}} }}\n");
                let indexed = Index::parse(&[], &source).ok();
                let classes: Vec<&str> = indexed
                    .as_ref()
                    .map_or_default(|index| index.suites.keys().map(SuiteKey::class).collect());
                prop_assert_eq!(classes, vec![suite]);
            }
        }
    }

    mod label {
        use crate::selection::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn labels_generated_module_paths(scope in "zone_[a-z]{1,8}") {
                super::super::super::test_support::labels(&scope);
            }
        }
    }

    mod module {
        use super::super::super::SuiteKey;
        use crate::selection::test_support::cases;
        use proptest::{prop_assert_eq, prop_oneof, strategy::Just};

        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn returns_generated_module_segments(
                module_seg in "mod_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
                owner in "owner_[a-z]{1,6}",
            ) {
                let key = SuiteKey::new(vec![module_seg.clone()], suite.to_owned(), vec![owner]);

                prop_assert_eq!(key.module(), &[module_seg][..]);
            }
        }
    }

    mod new {
        use super::super::super::SuiteKey;
        use crate::selection::test_support::cases;
        use proptest::{prop_assert_eq, prop_oneof, strategy::Just};

        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn round_trips_generated_suite_key_components(
                module_seg in "mod_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
                owner in "owner_[a-z]{1,6}",
            ) {
                let key = SuiteKey::new(
                    vec![module_seg.clone()],
                    suite.to_owned(),
                    vec![owner.clone()],
                );

                prop_assert_eq!(key.module(), &[module_seg][..]);
                prop_assert_eq!(key.class(), suite);
                prop_assert_eq!(key.owner(), &[owner][..]);
            }
        }
    }

    mod owner {
        use super::super::super::SuiteKey;
        use crate::selection::test_support::cases;
        use proptest::{prop_assert_eq, prop_oneof, strategy::Just};

        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn returns_generated_owner_segments(
                module_seg in "mod_[a-z]{1,6}",
                suite in prop_oneof![Just("tests"), Just("proptests")],
                owner in "owner_[a-z]{1,6}",
            ) {
                let key = SuiteKey::new(vec![module_seg], suite.to_owned(), vec![owner.clone()]);

                prop_assert_eq!(key.owner(), &[owner][..]);
            }
        }
    }
}

mod excluded {
    use super::super::excluded;
    use crate::{parser::parse_file, selection::test_support::cases};
    use proptest::prop_assert;
    use verus_syn::Item;

    proptest::proptest! {
        #![proptest_config(cases())]

        #[test]
        fn keeps_active_generated_modules(name in "active_[a-z]{1,6}") {
            let source = format!("mod {name} {{}}");
            let is_excluded = parse_file(&source)
                .ok()
                .and_then(|parsed| parsed.items.into_iter().next())
                .is_some_and(|item| matches!(item, Item::Mod(module) if excluded(&module.attrs)));
            prop_assert!(!is_excluded);
        }

        #[test]
        fn excludes_generated_test_feature_and_host_gated_modules(
            name in "gated_[a-z]{1,6}",
            feature in "feat_[a-z]{1,6}",
        ) {
            let sources = [
                format!("#[cfg(test)] mod {name} {{}}"),
                format!("#[cfg(not(feature = \"{feature}\"))] mod {name} {{}}"),
                format!("#[cfg(target_os = \"none\")] mod {name} {{}}"),
            ];
            for source in sources {
                let is_excluded = parse_file(&source)
                    .ok()
                    .and_then(|parsed| parsed.items.into_iter().next())
                    .is_some_and(|item| matches!(item, Item::Mod(module) if excluded(&module.attrs)));
                prop_assert!(is_excluded, "expected {source} to be excluded");
            }
        }
    }
}
