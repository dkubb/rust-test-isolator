#![expect(
    clippy::inline_modules,
    reason = "each nested module supplies an owning function name to the test harness"
)]

mod call_sites {
    mod visit {
        mod visit_expr {
            #[test]
            fn selects_a_relocated_call_but_ignores_whitespace_after_its_name() {
                super::super::super::super::test_support::call_locations("caller_line", "\n ");
            }
        }
    }
}

mod index {
    mod from_source {
        #[test]
        fn checks_the_boundary() {
            super::super::super::test_support::source_graph("item_fixture");
        }
    }

    mod parse {
        #[test]
        fn preserves_declarations_and_indexes_executable_syntax() {
            super::super::super::test_support::index_contract(
                "process",
                "HTTP2Reply",
                "http2_reply",
                17,
            );
        }
        #[test]
        fn preserves_contextual_identifiers_and_module_roles() {
            super::super::super::test_support::keyword_source("item_fixture");
            super::super::super::test_support::module_roles("item_fixture");
        }
    }
}

mod definition {
    mod prefix {
        #[test]
        fn roots_the_contract_at_the_selected_class() {
            super::super::super::test_support::prefixes("network");
        }
    }
}

mod suite_key {
    mod label {
        #[test]
        fn labels_empty_and_nested_test_modules() {
            super::super::super::test_support::labels("network");
        }
    }
}
