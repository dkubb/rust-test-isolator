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
    fn enforces_expansion_completeness_matrix() {
        use super::super::ExpansionPresence;

        for has_library in [false, true] {
            for has_tests in [false, true] {
                for has_verus in [false, true] {
                    let presence = ExpansionPresence {
                        has_library,
                        has_tests,
                        has_verus,
                    };
                    for verified in [false, true] {
                        assert_eq!(
                            presence.is_complete(verified),
                            has_library && has_tests && (has_verus == verified)
                        );
                    }
                }
            }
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

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "temporary non-git directory setup must succeed"
    )]
    fn reaps_git_child_and_surfaces_stderr_ahead_of_broken_pipe() {
        use super::super::{
            BTreeMap, NominalError, ambient_inputs, ambient_inputs_from_entries,
            ambient_inputs_with_command,
        };
        use core::time::Duration;
        use std::ffi::OsString;
        use std::path::Path;
        use std::process::Command;
        use std::sync::mpsc;
        use std::thread;

        // Exceed OS pipe buffer (>128 KiB) so write_all hits BrokenPipe when git exits early.
        const OVERSIZED_BYTES: usize = 256 * 1024;

        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("nonexistent-git-root");
        let mut entries = BTreeMap::new();
        let _prev = entries.insert(
            OsString::from("OVERSIZED"),
            OsString::from("x".repeat(OVERSIZED_BYTES)),
        );
        let err = ambient_inputs_from_entries(&missing, entries)
            .expect_err("invalid git -C root must fail with git stderr");
        assert!(matches!(
            &err,
            NominalError::CommandFailed {
                phase: "fingerprint active compiler inputs",
                stderr,
            } if !stderr.is_empty()
        ));

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let env_digest = ambient_inputs(repo_root).expect("ambient env digest");
        let empty_digest =
            ambient_inputs_from_entries(repo_root, BTreeMap::new()).expect("empty env digest");
        assert_ne!(
            env_digest, empty_digest,
            "ambient_inputs must hash inherited non-RTI_PARENT_EVIDENCE environment variables",
        );

        // Concurrent >128 KiB stdin write + >128 KiB stderr emission before reading stdin must
        // drain without pipe deadlock and preserve stderr diagnostic precedence.
        let (done_tx, done_rx) = mpsc::channel();
        let chunk = "e".repeat(1024);
        let concurrent_handle = thread::spawn(move || {
            let mut large_entries = BTreeMap::new();
            let _inserted = large_entries.insert(
                OsString::from("LARGE_ENV"),
                OsString::from("v".repeat(OVERSIZED_BYTES)),
            );
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                "i=0; while [ \"$i\" -lt 192 ]; do printf '%s' \"$1\" >&2; i=$((i + 1)); done; cat >/dev/null; exit 1",
                "_",
                &chunk,
            ]);
            let res = ambient_inputs_with_command(&mut cmd, large_entries);
            let _sent = done_tx.send(res);
        });
        let concurrent_err = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("concurrent large stdin and large stderr must not deadlock")
            .expect_err("non-zero digest command must return CommandFailed");
        concurrent_handle.join().expect("concurrent writer thread");
        assert!(matches!(
            &concurrent_err,
            NominalError::CommandFailed {
                phase: "fingerprint active compiler inputs",
                stderr,
            } if stderr.len() >= 192 * 1024
        ));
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
