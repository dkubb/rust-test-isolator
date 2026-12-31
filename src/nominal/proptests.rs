//! Generated names and compiler arguments exercise the same public boundaries.
#![expect(
    clippy::inline_modules,
    reason = "suite namespaces correspond to the public operations under test"
)]
mod capture {
    use super::super::Receipt;
    use proptest::prelude::any;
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
