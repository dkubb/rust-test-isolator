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

        #[test]
        #[expect(
            clippy::expect_used,
            reason = "valid Rust const-generic raw control and raw-escaped strings must index distinctly"
        )]
        fn keeps_const_generic_control_and_raw_escaped_identities_distinct() {
            use serde_json::to_string;

            let nl_source = "impl Tag<{ r\"a\nb\".len() }> { pub fn read() {} }\n\
                             impl Tag<{ r\"a\\nb\".len() }> { pub fn read() {} }\n";
            let nl_index = super::super::super::Index::parse(&[], nl_source)
                .expect("raw newline and raw backslash-n must not collide");
            let nl_keys: Vec<&str> = nl_index
                .functions
                .keys()
                .map(|key| key.as_inner().as_str())
                .collect();
            assert_eq!(
                nl_keys,
                vec![
                    "Tag < { r\"a\nb\" . len () } >::read",
                    "Tag < { r\"a\\nb\" . len () } >::read",
                ]
            );
            let nl_json: Vec<String> = nl_index
                .functions
                .keys()
                .map(|key| to_string(key).expect("serialize JSON"))
                .collect();
            assert_eq!(
                nl_json,
                vec![
                    "\"Tag < { r\\\"a\\nb\\\" . len () } >::read\"",
                    "\"Tag < { r\\\"a\\\\nb\\\" . len () } >::read\"",
                ]
            );

            let tab_source = "impl Tag<{ r\"a\tb\".len() }> { pub fn read() {} }\n\
                              impl Tag<{ r\"a\\tb\".len() }> { pub fn read() {} }\n";
            let tab_index = super::super::super::Index::parse(&[], tab_source)
                .expect("raw tab and raw backslash-t must not collide");
            let tab_keys: Vec<&str> = tab_index
                .functions
                .keys()
                .map(|key| key.as_inner().as_str())
                .collect();
            assert_eq!(
                tab_keys,
                vec![
                    "Tag < { r\"a\tb\" . len () } >::read",
                    "Tag < { r\"a\\tb\" . len () } >::read",
                ]
            );
            let tab_json: Vec<String> = tab_index
                .functions
                .keys()
                .map(|key| to_string(key).expect("serialize JSON"))
                .collect();
            assert_eq!(
                tab_json,
                vec![
                    "\"Tag < { r\\\"a\\tb\\\" . len () } >::read\"",
                    "\"Tag < { r\\\"a\\\\tb\\\" . len () } >::read\"",
                ]
            );
        }

        #[test]
        #[expect(
            clippy::expect_used,
            reason = "valid Unicode Rust source must parse and index cleanly"
        )]
        fn indexes_unicode_functions_types_and_modules() {
            let source = "\
pub fn caf\u{e9}() -> u8 { 1 }
pub struct Gr\u{f6}\u{df}e;
impl Gr\u{f6}\u{df}e {
    pub fn gr\u{f6}\u{df}e(&self) -> u8 { 2 }
}
pub mod na\u{ef}ve {
    pub fn \u{03b1}\u{03b2}() -> u8 { 3 }
}
";
            let index = super::super::super::Index::parse(&[], source)
                .expect("Unicode identifiers must index cleanly");
            assert!(index.functions.contains_key("caf\u{e9}"));
            assert!(
                index
                    .functions
                    .contains_key("Gr\u{f6}\u{df}e::gr\u{f6}\u{df}e")
            );
            assert!(index.functions.contains_key("na\u{ef}ve::\u{03b1}\u{03b2}"));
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
    mod class {
        use super::super::super::{Index, SuiteKey};

        #[test]
        fn exposes_the_test_suite_class_identifier() {
            let indexed = Index::parse(
                &[],
                "#[cfg(test)] mod tests { mod alpha {} }\n#[cfg(test)] mod proptests { mod beta {} }\n",
            )
            .ok();
            let classes: Vec<&str> = indexed
                .as_ref()
                .map_or_default(|index| index.suites.keys().map(SuiteKey::class).collect());
            assert_eq!(classes, vec!["proptests", "tests"]);
        }
    }

    mod label {
        #[test]
        fn labels_empty_and_nested_test_modules() {
            super::super::super::test_support::labels("network");
        }
    }

    mod module {
        use super::super::super::SuiteKey;

        #[test]
        fn exposes_the_production_module_path_segments() {
            let key = SuiteKey::new(
                vec!["net".to_owned(), "http".to_owned()],
                "tests".to_owned(),
                vec!["alpha".to_owned()],
            );

            assert_eq!(key.module(), ["net", "http"]);
        }
    }

    mod new {
        use super::super::super::SuiteKey;

        #[test]
        fn stores_module_class_and_owner_segments() {
            let key = SuiteKey::new(
                vec!["inner".to_owned()],
                "proptests".to_owned(),
                vec!["beta".to_owned()],
            );

            assert_eq!(key.module(), ["inner"]);
            assert_eq!(key.class(), "proptests");
            assert_eq!(key.owner(), ["beta"]);
        }
    }

    mod owner {
        use super::super::super::SuiteKey;

        #[test]
        fn exposes_the_nested_owner_path_segments() {
            let key = SuiteKey::new(
                vec!["net".to_owned()],
                "tests".to_owned(),
                vec!["client".to_owned(), "send".to_owned()],
            );

            assert_eq!(key.owner(), ["client", "send"]);
        }
    }
}

mod excluded {
    use super::super::excluded;
    use crate::parser::parse_file;
    use verus_syn::Item;

    fn attrs_of(source: &str) -> Vec<verus_syn::Attribute> {
        let Ok(file) = parse_file(source) else {
            return Vec::new();
        };
        match file.items.into_iter().next() {
            Some(Item::Mod(item)) => item.attrs,
            Some(Item::Fn(item)) => item.attrs,
            _ => Vec::new(),
        }
    }

    #[test]
    fn classifies_test_feature_host_inactive_and_active_items() {
        assert!(!excluded(&attrs_of("mod active {}")));
        assert!(excluded(&attrs_of("#[cfg(test)] mod plat {}")));
        assert!(excluded(&attrs_of("#[test] fn smoke() {}")));
        assert!(excluded(&attrs_of(
            "#[cfg(not(feature = \"extra\"))] mod off {}"
        )));
        assert!(excluded(&attrs_of(
            "#[cfg(target_os = \"none\")] mod bare {}"
        )));
    }
}
