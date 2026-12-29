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

mod nominal_error {
    #[test]
    #[expect(
        clippy::expect_used,
        reason = "fixture setup and controlled error extraction must succeed"
    )]
    fn displays_context_and_source_chain_without_duplication() {
        use super::super::{BTreeSet, NominalError};
        use core::error::Error as _;
        use std::io;
        use std::path::Path;

        let nested = NominalError::ExpansionCheckFailed {
            names: BTreeSet::from([String::from("Token")]),
            phase: super::super::ExpansionPhase::Library,
            source: Box::new(NominalError::IntroducedNameAlreadyExists {
                name: String::from("Token"),
            }),
        };
        assert_eq!(
            nested.to_string(),
            "checking {\"Token\"} against the parent library expansion"
        );
        assert!(nested.source().is_some());
        let nested_chain = crate::format_error_chain(&nested);
        assert_eq!(
            nested_chain,
            "checking {\"Token\"} against the parent library expansion: existing source or macro expansion contains introduced name Token"
        );

        let outside = NominalError::CargoInputOutsideCheckout {
            source: Path::new("/other/file.rs")
                .strip_prefix(Path::new("/root"))
                .expect_err("disjoint prefix must fail"),
        };
        assert_eq!(
            outside.to_string(),
            "parent expansion depends on mutable paths outside the captured checkout"
        );
        assert!(outside.source().is_some());
        assert_eq!(
            crate::format_error_chain(&outside)
                .matches("prefix")
                .count(),
            1
        );

        let missing_binding = NominalError::MissingLocalEnvironmentBinding {
            source: io::Error::new(io::ErrorKind::NotFound, "missing binding file"),
        };
        assert_eq!(
            missing_binding.to_string(),
            "missing local environment binding for this parent capture"
        );
        assert_eq!(
            crate::format_error_chain(&missing_binding),
            "missing local environment binding for this parent capture: missing binding file"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let temp = tempfile::NamedTempFile::new_in(dir.path()).expect("temp file");
        let persist_err = temp
            .persist(dir.path())
            .expect_err("persisting over existing directory must fail");
        let os_text = persist_err.error.to_string();
        let persisted = NominalError::PersistTemporaryFile {
            source: persist_err.error,
        };
        let persisted_chain = crate::format_error_chain(&persisted);
        assert_eq!(
            persisted_chain,
            format!("failed to persist temporary file: {os_text}")
        );
        assert_eq!(persisted_chain.matches(&os_text).count(), 1);
    }
}

mod cargo_field {
    mod fmt {
        mod display {
            mod fmt {
                use crate::nominal::CargoField;

                #[test]
                fn renders_exact_human_labels_for_every_variant() {
                    let cases = [
                        (CargoField::Packages, "Cargo packages"),
                        (CargoField::LocalDependencyPath, "local dependency path"),
                        (CargoField::ParentTargets, "parent targets"),
                        (CargoField::TargetDirectory, "Cargo target directory"),
                        (CargoField::PackageName, "package name"),
                        (CargoField::WorkspaceRoot, "Cargo workspace root"),
                    ];
                    for (field, expected) in cases {
                        assert_eq!(field.to_string(), expected);
                    }
                }
            }
        }
    }
}
