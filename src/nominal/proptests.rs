//! Generated names and compiler arguments exercise the same public boundaries.
#![expect(
    clippy::inline_modules,
    reason = "suite namespaces correspond to the public operations under test"
)]
mod capture {
    use super::super::Receipt;
    use serde_json::{from_value, json, to_value};

    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn accepts_only_full_lowercase_tree_ids(sha1 in "[0-9a-f]{40}", sha256 in "[0-9a-f]{64}") {
            let read = |tree: &str, project: &str| {
                from_value::<Receipt>(json!({
                    "tree": tree,
                    "configuration": {},
                    "project": project,
                    "expansions": {},
                }))
            };
            for valid in [&sha1, &sha256] {
                let parsed = read(valid, &sha1);
                proptest::prop_assert!(
                    parsed
                        .and_then(to_value)
                        .is_ok_and(|encoded| encoded.get("tree") == Some(&json!(valid)))
                );
            }
            let oversized = format!("{sha1}0");
            let upper = format!("A{}", sha1.get(1..).unwrap_or(""));
            let non_hex = format!("g{}", sha256.get(1..).unwrap_or(""));
            for invalid in [oversized, upper, non_hex, "a".repeat(39)] {
                proptest::prop_assert!(read(&invalid, &sha1).is_err());
                proptest::prop_assert!(read(&sha1, &invalid).is_err());
            }
        }
    }

    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn hashes_each_generated_verifier_input(word in "[a-z]{1,6}") {
            super::super::test_support::verifier_identity(&word);
        }
    }

    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn refuses_unbound_sources_in_generated_packages(name in "probe[a-z]{1,5}") {
            super::super::test_support::outside_input(&name);
            super::super::test_support::unsupported_identifier(&name);
        }
    }

    use proptest::sample::select;
    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn binds_each_generated_project(name in "p[a-z]{1,5}", word in select(vec!["u8","u16","u64","i32"])) {
            super::super::test_support::receipt(&name,word);
        }
    }
}

mod expand_verus {
    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn preserves_generated_compiler_arguments(word in "[a-z]{1,9}") {
            super::super::test_support::proxy(&word);
        }
    }
}

mod qualify {
    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn enforces_closed_inventory_and_environment_gates(suffix in "[A-Z][a-z]{1,6}") {
            super::super::test_support::qualify_contract(&format!("Fresh{suffix}"));
        }
    }
}

mod cargo_field {
    mod fmt {
        mod display {
            mod fmt {
                use crate::nominal::{CargoField, test_support::cases};
                use proptest::prelude::*;

                proptest! {
                    #![proptest_config(cases())]
                    #[test]
                    fn matches_every_expected_field_label_with_generated_context(
                        prefix in "[a-z ]{0,8}",
                    ) {
                        for (field, expected) in [
                            (CargoField::Packages, "Cargo packages"),
                            (CargoField::LocalDependencyPath, "local dependency path"),
                            (CargoField::ParentTargets, "parent targets"),
                            (CargoField::TargetDirectory, "Cargo target directory"),
                            (CargoField::PackageName, "package name"),
                            (CargoField::WorkspaceRoot, "Cargo workspace root"),
                        ] {
                            prop_assert_eq!(field.to_string(), expected);
                            prop_assert_eq!(
                                format!("{prefix}{field}"),
                                format!("{prefix}{expected}")
                            );
                        }
                    }
                }
            }
        }
    }
}
