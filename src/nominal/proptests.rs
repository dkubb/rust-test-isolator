//! Generated names and compiler arguments exercise the same public boundaries.
#![expect(
    clippy::inline_modules,
    reason = "suite namespaces correspond to the public operations under test"
)]
mod capture {
    use super::super::{
        BTreeMap, CompilerConfiguration, ExpansionPhase, ExpansionPresence, Receipt,
        ReceiptFormatVersion, ToolBlobs, VerusConfiguration, VerusLibName,
    };
    use crate::NonBlankText;
    use crate::checkout::{GitBlobId, GitTreeId};
    use proptest::prelude::any;
    use proptest::test_runner::TestCaseError;
    use serde_json::{from_slice, from_value, json, to_value, to_vec};

    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn accepts_only_full_lowercase_tree_ids(
            sha1 in "[0-9a-f]{40}",
            sha256 in "[0-9a-f]{64}",
            has_cargo in any::<bool>(),
            custom_env in any::<bool>(),
            has_verus in any::<bool>(),
        ) {
            let config = |blob: &str| {
                json!({
                    "cargo_configs": {},
                    "custom_env": custom_env,
                    "rustc_version": "rustc 1.100.1",
                    "tool_blobs": {
                        "cargo": blob,
                        "cargo_launcher": blob,
                        "producer": blob,
                        "rustc": blob,
                        "rustc_launcher": blob,
                    },
                    "verus": null,
                })
            };
            let read = |tree: &str, project: &str| {
                from_value::<Receipt>(json!({
                    "format_version": "v2",
                    "tree": tree,
                    "configuration": config(&sha1),
                    "project": project,
                    "expansions": {},
                }))
            };
            for valid in [&sha1, &sha256] {
                let receipt =
                    read(valid, &sha1).map_err(|err| TestCaseError::fail(err.to_string()))?;
                let encoded =
                    to_vec(&receipt).map_err(|err| TestCaseError::fail(err.to_string()))?;
                let decoded: Receipt =
                    from_slice(&encoded).map_err(|err| TestCaseError::fail(err.to_string()))?;
                proptest::prop_assert_eq!(&decoded, &receipt);
                let reencoded =
                    to_vec(&decoded).map_err(|err| TestCaseError::fail(err.to_string()))?;
                proptest::prop_assert_eq!(reencoded, encoded);
                let encoded_val =
                    to_value(&receipt).map_err(|err| TestCaseError::fail(err.to_string()))?;
                proptest::prop_assert_eq!(encoded_val.get("tree").cloned(), Some(json!(valid)));
            }
            // Legacy flat-map receipts without format_version and unknown expansion phases are rejected.
            let legacy = from_value::<Receipt>(json!({
                "tree": &sha1,
                "configuration": {},
                "project": &sha1,
                "expansions": {},
            }));
            proptest::prop_assert!(legacy.is_err());
            let unexpected_phase = from_value::<Receipt>(json!({
                "format_version": "v2",
                "tree": &sha1,
                "configuration": config(&sha1),
                "project": &sha1,
                "expansions": {"library": &sha1, "tests": &sha1, "unexpected_phase": &sha1},
            }));
            proptest::prop_assert!(unexpected_phase.is_err());
            let oversized = format!("{sha1}0");
            let upper = format!("A{}", sha1.get(1..).unwrap_or(""));
            let non_hex = format!("g{}", sha256.get(1..).unwrap_or(""));
            for invalid in [oversized, upper, non_hex, "a".repeat(39)] {
                proptest::prop_assert!(read(&invalid, &sha1).is_err());
                proptest::prop_assert!(read(&sha1, &invalid).is_err());
            }

            let tree = GitTreeId::try_new(sha1.clone())
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let blob = GitBlobId::try_new(sha1)
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let blob_alt = GitBlobId::try_new(sha256)
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let version = NonBlankText::try_new("rustc 1.100.1".to_owned())
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let cfg_path = NonBlankText::try_new(".cargo/config.toml".to_owned())
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let lib_name = VerusLibName::try_new("libverus_builtin.rlib".to_owned())
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let mut cargo_configs = BTreeMap::new();
            if has_cargo {
                cargo_configs.insert(cfg_path, blob_alt.clone());
            }
            let verus = has_verus.then(|| VerusConfiguration {
                cargo_verus: blob.clone(),
                libs: BTreeMap::from([(lib_name, blob_alt.clone())]),
                libvstd: blob_alt.clone(),
                rust_verify: blob.clone(),
                solver: blob_alt.clone(),
                version_json: blob.clone(),
                verus: blob_alt.clone(),
                vstd_vir: blob.clone(),
            });
            let structured = CompilerConfiguration {
                cargo_configs,
                custom_env,
                rustc_version: version,
                tool_blobs: ToolBlobs {
                    cargo: blob.clone(),
                    cargo_launcher: blob_alt.clone(),
                    producer: blob.clone(),
                    rustc: blob_alt.clone(),
                    rustc_launcher: blob.clone(),
                },
                verus,
            };
            proptest::prop_assert_eq!(
                structured.allows_closed_source_qualification(),
                !has_cargo && !custom_env && !has_verus
            );
            proptest::prop_assert_eq!(structured.matches_verification_mode(has_verus), true);
            proptest::prop_assert_eq!(structured.matches_verification_mode(!has_verus), false);
            let mut expansions = BTreeMap::from([
                (ExpansionPhase::Library, blob.clone()),
                (ExpansionPhase::Tests, blob_alt.clone()),
            ]);
            if has_verus {
                expansions.insert(ExpansionPhase::Verus, blob);
            }
            let full_receipt = Receipt {
                configuration: structured,
                expansions,
                format_version: ReceiptFormatVersion::V2,
                project: blob_alt,
                tree,
            };
            let wire =
                to_vec(&full_receipt).map_err(|err| TestCaseError::fail(err.to_string()))?;
            let roundtripped: Receipt =
                from_slice(&wire).map_err(|err| TestCaseError::fail(err.to_string()))?;
            proptest::prop_assert_eq!(&roundtripped, &full_receipt);
            let reencoded =
                to_vec(&roundtripped).map_err(|err| TestCaseError::fail(err.to_string()))?;
            proptest::prop_assert_eq!(reencoded, wire);
            let presence = ExpansionPresence {
                has_library: true,
                has_tests: true,
                has_verus,
            };
            proptest::prop_assert_eq!(presence.is_complete(has_verus), true);
            proptest::prop_assert_eq!(presence.is_complete(!has_verus), false);
        }
    }

    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn checks_expansion_presence_for_generated_flags(
            has_library in any::<bool>(),
            has_tests in any::<bool>(),
            has_verus in any::<bool>(),
            verified in any::<bool>(),
        ) {
            let presence = super::super::ExpansionPresence {
                has_library,
                has_tests,
                has_verus,
            };
            proptest::prop_assert_eq!(
                presence.is_complete(verified),
                has_library && has_tests && (has_verus == verified)
            );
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

    const MIN_OVERSIZED_KB: usize = 192;
    const MAX_OVERSIZED_KB: usize = 288;

    use proptest::sample::select;
    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn binds_each_generated_project(name in "p[a-z]{1,5}", word in select(vec!["u8","u16","u64","i32"])) {
            super::super::test_support::receipt(&name,word);
        }

        #[test]
        #[expect(
            clippy::expect_used,
            reason = "temporary non-git directory setup must succeed"
        )]
        fn surfaces_git_stderr_ahead_of_broken_pipe_for_oversized_entries(
            key in "[A-Z]{2,8}",
            payload_kb in MIN_OVERSIZED_KB..=MAX_OVERSIZED_KB,
        ) {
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

            let dir = tempfile::tempdir().expect("tempdir");
            let missing = dir.path().join("nonexistent-git-root");
            let bytes = payload_kb
                .checked_mul(1024)
                .expect("payload size fits usize");
            let mut entries = BTreeMap::new();
            let _prev = entries.insert(OsString::from(key), OsString::from("v".repeat(bytes)));
            let outcome = ambient_inputs_from_entries(&missing, entries);
            let matched = matches!(
                &outcome,
                Err(NominalError::CommandFailed {
                    phase: "fingerprint active compiler inputs",
                    stderr,
                }) if !stderr.is_empty()
            );
            proptest::prop_assert!(matched);

            let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
            let env_digest = ambient_inputs(repo_root).expect("ambient env digest");
            let empty_digest =
                ambient_inputs_from_entries(repo_root, BTreeMap::new()).expect("empty env digest");
            proptest::prop_assert_ne!(env_digest, empty_digest);

            // Concurrent >128 KiB stdin write + >128 KiB stderr must drain without pipe deadlock.
            let (done_tx, done_rx) = mpsc::channel();
            let chunk = "e".repeat(1024);
            let concurrent_handle = thread::spawn(move || {
                let mut large_entries = BTreeMap::new();
                let _inserted = large_entries.insert(
                    OsString::from("LARGE_ENV"),
                    OsString::from("v".repeat(bytes)),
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
            let concurrent_outcome = done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("concurrent large stdin and large stderr must not deadlock");
            concurrent_handle.join().expect("concurrent writer thread");
            let concurrent_matched = matches!(
                &concurrent_outcome,
                Err(NominalError::CommandFailed {
                    phase: "fingerprint active compiler inputs",
                    stderr,
                }) if stderr.len() >= 192 * 1024
            );
            proptest::prop_assert!(concurrent_matched);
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
        fn enforces_closed_source_inventory(suffix in "[A-Z][a-z]{1,6}") {
            super::super::test_support::qualify_inventory(&format!("Fresh{suffix}"));
        }
    }

    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn qualifies_clean_closed_library_without_receipt(suffix in "[A-Z][a-z]{1,6}") {
            super::super::test_support::qualify_clean_environment(&format!("Fresh{suffix}"));
        }
    }

    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn requires_parent_evidence_with_cargo_config(suffix in "[A-Z][a-z]{1,6}") {
            super::super::test_support::qualify_cargo_config_gate(&format!("Fresh{suffix}"));
        }
    }

    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn requires_parent_evidence_with_custom_env(suffix in "[A-Z][a-z]{1,6}") {
            super::super::test_support::qualify_custom_env_gate(&format!("Fresh{suffix}"));
        }
    }

    proptest::proptest! {
        #![proptest_config(super::super::test_support::cases())]
        #[test]
        fn accepts_valid_parent_evidence_env_and_rejects_invalid_encoding(
            suffix in "[A-Z][a-z]{1,6}",
        ) {
            let name = format!("Fresh{suffix}");
            super::super::test_support::qualify_with_parent_evidence_receipt(&name);
            super::super::test_support::qualify_with_invalid_evidence_encoding(&name);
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

mod valid_verus_lib_name {
    mod predicate {
        mod check {
            mod str {
                use crate::nominal::{BadVerusLibName, ValidVerusLibName, test_support::cases};
                use proptest::prelude::*;
                use verin::Predicate as _;

                proptest! {
                    #![proptest_config(cases())]
                    #[test]
                    fn classifies_generated_flat_and_rejected_verus_lib_names(
                        suffix in "[a-z0-9._-]{1,16}",
                    ) {
                        let valid = format!("libverus_{suffix}");
                        prop_assert_eq!(ValidVerusLibName::check(&valid), Ok(()));
                        for invalid in [
                            String::new(),
                            "libverus_".to_owned(),
                            format!("other_{suffix}"),
                            format!("libverus_{suffix}/sub"),
                            format!("libverus_{suffix}\\sub"),
                            format!("libverus_{suffix}\0sub"),
                        ] {
                            prop_assert_eq!(ValidVerusLibName::check(&invalid), Err(BadVerusLibName));
                        }
                    }
                }
            }
        }
    }
}
