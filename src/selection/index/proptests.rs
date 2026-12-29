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
