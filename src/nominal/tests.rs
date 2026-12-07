//! Fixed parent-capture and compiler proxy examples.
#![expect(
    clippy::inline_modules,
    reason = "suite namespaces correspond to the public operations under test"
)]
mod capture {
    #[test]
    fn accepts_only_full_lowercase_tree_ids() {
        use super::super::Receipt;
        use serde_json::{from_value, json, to_value};

        let valid_blob = "b".repeat(40);
        let read = |tree, project: &str| {
            from_value::<Receipt>(json!({
                "tree": tree,
                "configuration": {},
                "project": project,
                "expansions": {},
            }))
        };
        for width in [40, 64] {
            let tree = "a".repeat(width);
            assert!(
                read(tree.clone(), &valid_blob)
                    .and_then(to_value)
                    .is_ok_and(|encoded| encoded.get("tree") == Some(&json!(tree)))
            );
        }
        for invalid in [
            "wrong-tree".to_owned(),
            "A".repeat(40),
            "g".repeat(64),
            "a".repeat(39),
        ] {
            assert!(read(invalid.clone(), &valid_blob).is_err());
            assert!(read("a".repeat(40), &invalid).is_err());
        }
    }

    #[test]
    fn identifies_the_selected_verifier() {
        super::super::test_support::verifier_identity("stable");
    }

    #[test]
    fn checks_actual_library_inputs_and_identifier_spellings() {
        super::super::test_support::outside_input("expansion");
        super::super::test_support::unsupported_identifier("identifiers");
    }

    #[test]
    fn binds_the_source_and_both_compiler_targets() {
        super::super::test_support::receipt("parent_gate", "u16");
    }
}
mod expand_verus {
    #[test]
    fn forwards_the_compiler() {
        super::super::test_support::proxy("plain");
    }
}
mod qualify {
    #[test]
    fn enforces_closed_inventory_and_environment_gates() {
        super::super::test_support::qualify_contract("FreshType");
    }
}
