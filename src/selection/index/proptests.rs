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
}
