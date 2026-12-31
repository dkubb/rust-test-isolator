//! Boundary checks against the public journal API.

#![expect(
    clippy::inline_modules,
    reason = "test discovery uses these exact method namespaces"
)]
#![expect(
    clippy::panic_in_result_fn,
    reason = "assertions distinguish invalid evidence from fixture I/O errors"
)]
#![expect(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::panic,
    clippy::pattern_type_mismatch,
    reason = "each case creates the exact stream shape it exercises"
)]
#![expect(
    clippy::default_numeric_fallback,
    reason = "the JSON fixture encodes signed integers"
)]

mod io {
    mod error {
        mod from {
            mod events_error {
                use super::super::super::super::super::EventsError;
                use std::io;

                #[test]
                fn wraps_events_error_variants_as_invalid_data_io_errors() {
                    for variant in [
                        EventsError::SkippedNotArray,
                        EventsError::TestsPassedDisagrees,
                        EventsError::MutationClosureDisagrees,
                        EventsError::MutantRowFileInvalid,
                        EventsError::TruncatedEntry,
                    ] {
                        let expected = variant.to_string();
                        let converted = io::Error::from(variant);
                        assert_eq!(converted.kind(), io::ErrorKind::InvalidData);
                        assert_eq!(converted.to_string(), expected);
                    }
                }
            }
        }
    }
}

mod observation {
    mod try_from {
        mod raw_observation {
            use super::super::super::super::test_support::mutant_id;
            use super::super::super::super::{EventsError, Observation, RawObservation};
            use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};

            #[test]
            fn derives_observation_when_closure_matches_and_rejects_mismatch() {
                let cases = [
                    CheckEvidence::Proof,
                    CheckEvidence::Structure,
                    CheckEvidence::EquivalentByLint,
                    CheckEvidence::Open,
                    CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed),
                    CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived),
                    CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Killed),
                    CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Survived),
                ];
                for evidence in cases {
                    let id = mutant_id("m-obs");
                    let ok = Observation::try_from(RawObservation {
                        id: id.clone(),
                        evidence,
                        closed: evidence.closed(),
                    });
                    let obs = ok.unwrap();
                    assert_eq!(obs.id, id);
                    assert_eq!(obs.evidence, evidence);
                    assert_eq!(obs.closed(), evidence.closed());

                    let err = Observation::try_from(RawObservation {
                        id,
                        evidence,
                        closed: !evidence.closed(),
                    });
                    assert!(matches!(err, Err(EventsError::MutationClosureDisagrees)));
                }
            }
        }
    }
}

mod is_valid_mutant_witness {
    use super::super::is_valid_mutant_witness;
    use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};
    use serde_json::json;

    #[test]
    fn accepts_nonblank_strings_nonempty_objects_and_structure_diagnostic_arrays() {
        let non_structure = [
            CheckEvidence::Proof,
            CheckEvidence::EquivalentByLint,
            CheckEvidence::Open,
            CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed),
        ];
        for evidence in non_structure {
            assert!(is_valid_mutant_witness(evidence, &json!("witness")));
            assert!(is_valid_mutant_witness(evidence, &json!({"unit": "ok"})));
            assert!(!is_valid_mutant_witness(evidence, &json!("")));
            assert!(!is_valid_mutant_witness(evidence, &json!(" \t\n")));
            assert!(!is_valid_mutant_witness(evidence, &json!({})));
            assert!(!is_valid_mutant_witness(evidence, &json!(42)));
            assert!(!is_valid_mutant_witness(evidence, &json!(true)));
            assert!(!is_valid_mutant_witness(evidence, &json!(null)));
            assert!(!is_valid_mutant_witness(
                evidence,
                &json!([{"message": "compiler error"}])
            ));
        }
        assert!(is_valid_mutant_witness(
            CheckEvidence::Structure,
            &json!("rustc failed")
        ));
        assert!(is_valid_mutant_witness(
            CheckEvidence::Structure,
            &json!({"code": "E0308"})
        ));
        assert!(is_valid_mutant_witness(
            CheckEvidence::Structure,
            &json!([{"code": "E0308"}, {"message": "mismatched types"}])
        ));
        assert!(!is_valid_mutant_witness(
            CheckEvidence::Structure,
            &json!([])
        ));
        assert!(!is_valid_mutant_witness(
            CheckEvidence::Structure,
            &json!([{"code": "E0308"}, {}])
        ));
        assert!(!is_valid_mutant_witness(
            CheckEvidence::Structure,
            &json!([{"code": "E0308"}, "plain"])
        ));
    }
}

mod journal_event {
    mod activity {
        use super::super::super::test_support::mutant_id;
        use crate::{ActivityKind, JournalEvent};
        use serde_json::json;
        use std::io;

        #[test]
        fn constructs_valid_telemetry_and_rejects_blank_or_reserved_kinds() {
            let mid = mutant_id("m-1");
            let event =
                JournalEvent::activity("scope_selected", Some(&mid), json!({"k": 1})).unwrap();
            assert_eq!(
                event,
                JournalEvent::Activity {
                    details: json!({"k": 1}),
                    kind: ActivityKind::try_new("scope_selected".to_owned()).unwrap(),
                    mutant: Some(mid),
                }
            );
            let unscoped =
                JournalEvent::activity("run_joined", None, serde_json::Value::Null).unwrap();
            assert_eq!(
                unscoped,
                JournalEvent::Activity {
                    details: serde_json::Value::Null,
                    kind: ActivityKind::try_new("run_joined".to_owned()).unwrap(),
                    mutant: None,
                }
            );
            for invalid in [
                "",
                "   ",
                "\t\n",
                "run_started",
                "restored",
                "mutant_verdict",
                "foundation_passed",
                "source_superseded",
                "tests_executed",
                "mutant_result",
                "run_finished",
            ] {
                let err =
                    JournalEvent::activity(invalid, None, serde_json::Value::Null).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            }
        }
    }
}

mod valid_activity_kind {
    mod predicate {
        mod check {
            mod str {
                use crate::{ActivityKind, ActivityKindError, BadActivityKind, ValidActivityKind};
                use verin::Predicate as _;

                #[test]
                fn distinguishes_valid_blank_and_reserved_event_kinds() {
                    for valid in [
                        "scope_selected",
                        "coverage_measured",
                        "applied",
                        "worker",
                        "run_finishes",
                        "activity.custom",
                    ] {
                        assert_eq!(ValidActivityKind::check(valid), Ok(()));
                        assert_eq!(
                            ActivityKind::try_new(valid.to_owned()).unwrap().as_inner(),
                            valid
                        );
                    }
                    for blank in ["", " ", "\t", "\u{00a0}\u{2003}"] {
                        assert_eq!(ValidActivityKind::check(blank), Err(BadActivityKind::Blank));
                        assert_eq!(
                            ActivityKind::try_new(blank.to_owned()),
                            Err(ActivityKindError::ValidActivityKind(BadActivityKind::Blank))
                        );
                    }
                    for reserved in [
                        "run_started",
                        "restored",
                        "mutant_verdict",
                        "foundation_passed",
                        "source_superseded",
                        "tests_executed",
                        "mutant_result",
                        "run_finished",
                    ] {
                        assert_eq!(
                            ValidActivityKind::check(reserved),
                            Err(BadActivityKind::ReservedOrTyped)
                        );
                        assert_eq!(
                            ActivityKind::try_new(reserved.to_owned()),
                            Err(ActivityKindError::ValidActivityKind(
                                BadActivityKind::ReservedOrTyped
                            ))
                        );
                    }
                }
            }
        }
    }
}

mod journal {

    mod debug {
        mod fmt {
            use super::super::super::super::test_support::{PRIMARY_TREE, tree_id};
            use crate::Journal;
            use std::fs;
            use std::io;
            use tempfile::tempdir;

            #[test]
            fn preserves_compact_and_pretty_fields() -> io::Result<()> {
                let directory = tempdir()?;
                let run = directory.path().join("run");
                fs::create_dir_all(&run)?;
                let tree = tree_id(PRIMARY_TREE);
                let handle = Journal::create(&run, &tree)?;
                let path = run.join("events.jsonl");
                assert_eq!(
                    format!("{handle:?}"),
                    format!("Journal {{ path: {path:?}, run: \"run\", working_tree: {tree:?} }}")
                );
                assert_eq!(
                    format!("{handle:#?}"),
                    format!(
                        "Journal {{\n    path: {path:?},\n    run: \"run\",\n    working_tree: GitTreeId(\n        {:?},\n    ),\n}}",
                        tree.as_inner()
                    )
                );
                Ok(())
            }
        }
    }

    use super::super::test_support::{
        OTHER_TREE, PRIMARY_TREE, Run, activity_event, foundation_event, mutant, mutant_id, report,
        superseded_event, tree_id,
    };
    use crate::{Journal, JournalEvent};
    use serde_json::{Value, json};
    use std::io;

    mod create {
        use super::*;
        #[cfg(unix)]
        #[test]
        fn preserves_an_existing_journal_even_in_a_read_only_directory() -> io::Result<()> {
            use std::{fs, os::unix::fs::PermissionsExt as _};

            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let path = run.dir.path().join("events.jsonl");
            let original = fs::read(&path)?;
            let permissions = fs::metadata(run.dir.path())?.permissions();
            fs::set_permissions(run.dir.path(), fs::Permissions::from_mode(0o555))?;
            let result = Journal::create(run.dir.path(), &tree_id(OTHER_TREE));
            fs::set_permissions(run.dir.path(), permissions)?;
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&path)?, original);
            assert_eq!(fs::read_dir(run.dir.path())?.count(), 1);
            Ok(())
        }

        #[cfg(unix)]
        #[test]
        fn a_failed_header_write_leaves_an_empty_run_directory() -> io::Result<()> {
            use std::{env, fs, path::Path, process::Command, thread};

            const CHILD_RUN: &str = "RTI_HEADER_LIMIT_TEST_DIR";
            if let Some(directory) = env::var_os(CHILD_RUN) {
                let result = Journal::create(Path::new(&directory), &tree_id(PRIMARY_TREE));
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::FileTooLarge);
                return Ok(());
            }
            let dir = tempfile::tempdir()?;
            let current = thread::current();
            let name = current
                .name()
                .ok_or_else(|| io::Error::other("unnamed test"))?;
            let output = Command::new("sh")
                .args(["-c", r#"ulimit -f 0 && trap '' XFSZ && exec "$@""#, "sh"])
                .arg(env::current_exe()?)
                .args(["--exact", name])
                .env(CHILD_RUN, dir.path())
                .output()?;
            assert!(output.status.success(), "{output:?}");
            assert_eq!(fs::read_dir(dir.path())?.count(), 0);
            Ok(())
        }

        #[test]
        fn writes_a_bound_header_once() -> io::Result<()> {
            use std::fs;
            let dir = tempfile::tempdir()?;
            let blank_dir = dir.path().join("   ");
            fs::create_dir_all(&blank_dir)?;
            let tree = tree_id(PRIMARY_TREE);
            assert_eq!(
                Journal::create(&blank_dir, &tree).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read_dir(&blank_dir)?.count(), 0);
            fs::remove_dir(&blank_dir)?;
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let rows = run.rows()?;
            let [header] = rows.as_slice() else {
                panic!("one header expected")
            };
            assert_eq!(
                header["run"],
                run.dir
                    .path()
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap()
            );
            assert_eq!(header["working_tree"], tree.as_inner().as_str());
            assert_eq!(header["kind"], "run_started");
            assert_eq!(header["sequence"], 0);
            assert_eq!(header.get("mutant"), Some(&serde_json::Value::Null));
            assert_eq!(header.get("details"), Some(&serde_json::Value::Null));
            assert!(header["unix_millis"].is_u64());
            assert_eq!(
                Journal::create(run.dir.path(), &tree_id(OTHER_TREE))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(run.rows()?, rows);
            Ok(())
        }
    }

    mod open {
        use super::*;

        #[test]
        fn rejects_unframed_input_before_attachment() -> io::Result<()> {
            use std::{fs, path::Path};
            let dir = tempfile::tempdir()?;
            let journal = dir.path().join("events.jsonl");
            let tree = tree_id(PRIMARY_TREE);
            for bytes in ["", "\n", "{", "{\n", "{}{}\n"] {
                fs::write(&journal, bytes)?;
                assert_eq!(
                    Journal::open(dir.path(), &tree).unwrap_err().kind(),
                    io::ErrorKind::InvalidData,
                    "accepted damaged header {bytes:?}",
                );
            }
            assert_eq!(
                Journal::open(Path::new("."), &tree).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
            );
            Ok(())
        }
        #[test]
        fn rejects_every_invalid_header_field() -> io::Result<()> {
            let tree = tree_id(PRIMARY_TREE);
            let other = tree_id(OTHER_TREE);
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let rows = run.rows()?;
            for (field, bad) in [
                ("extra_field", json!(true)),
                ("kind", json!("other")),
                ("sequence", json!(1)),
                ("run", json!("other")),
                ("working_tree", json!("")),
                ("working_tree", json!(" \t")),
                ("working_tree", json!("not-a-git-tree")),
                ("working_tree", json!(other)),
                ("mutant", json!("stray")),
                ("details", json!({})),
            ] {
                let mut broken = rows.clone();
                broken[0][field] = bad;
                run.overwrite(&broken, "\n")?;
                assert_eq!(
                    Journal::open(run.dir.path(), &tree).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
            run.overwrite(&rows, "")?;
            assert_eq!(
                Journal::open(run.dir.path(), &tree).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            run.overwrite(&rows, "\n")?;
            Journal::open(run.dir.path(), &tree)?.record(&activity_event(
                "run_joined",
                None,
                Value::Null,
            ))?;
            let appended = run.rows()?;
            assert_eq!(appended.len(), 2);
            assert_eq!(appended[1]["sequence"], 1);
            assert_eq!(appended[1]["kind"], "run_joined");
            assert_eq!(appended[1]["details"], Value::Null);
            assert_eq!(appended[1]["working_tree"], rows[0]["working_tree"]);
            assert_eq!(appended[1]["run"], rows[0]["run"]);
            Ok(())
        }
    }

    mod record {
        use super::*;
        use std::thread::scope;

        #[test]
        fn corroborates_optional_labels_before_recording_a_verdict() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            for (evidence, key, value, valid) in [
                (json!("proof"), "outcome", json!("proof"), true),
                (json!("structure"), "outcome", json!("proof"), false),
                (json!("equivalent_by_lint"), "unit", json!("killed"), false),
                (json!("open"), "property", json!("survived"), false),
                (
                    json!({"suites":["killed","survived"]}),
                    "outcome",
                    json!("proof"),
                    false,
                ),
                (
                    json!({"suites":["killed","survived"]}),
                    "unit",
                    json!("survived"),
                    false,
                ),
                (
                    json!({"suites":["killed","survived"]}),
                    "property",
                    json!("killed"),
                    false,
                ),
                (
                    json!({"suites":["killed","survived"]}),
                    "unit",
                    json!(null),
                    false,
                ),
            ] {
                let mut row = json!({"id":"M","evidence":evidence,"detail":"observed"});
                row[key] = value;
                let mid = mutant_id("M");
                let received = run.log.record(&JournalEvent::MutantVerdict {
                    details: row,
                    mutant: mid,
                });
                assert_eq!(received.is_ok(), valid);
            }
            Ok(())
        }

        #[test]
        fn evidence_roundtrips_with_the_canonical_suite_names() -> io::Result<()> {
            use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};

            for (value, wire) in [
                (CheckEvidence::EquivalentByLint, json!("equivalent_by_lint")),
                (CheckEvidence::Open, json!("open")),
                (CheckEvidence::Proof, json!("proof")),
                (CheckEvidence::Structure, json!("structure")),
                (
                    CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived),
                    json!({"suites":["killed","survived"]}),
                ),
                (
                    CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Killed),
                    json!({"suites":["survived","killed"]}),
                ),
            ] {
                assert_eq!(serde_json::to_value(value)?, wire);
                assert_eq!(
                    serde_json::from_value::<CheckEvidence>(wire.clone())?,
                    value
                );
                let closed = value.closed();
                let proposed = mutant("M", wire.clone(), closed);
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let mid = mutant_id("M");
                run.log.record(&JournalEvent::MutantVerdict {
                    details: proposed,
                    mutant: mid,
                })?;
                let rows = run.rows()?;
                let receipt = rows.last().unwrap();
                assert_eq!(receipt["kind"], "mutant_verdict");
                assert_eq!(&receipt["details"]["evidence"], &wire);
            }
            for malformed in [
                json!("Proof"),
                json!("unknown"),
                json!({"suites":["Killed","survived"]}),
                json!({"suites":["killed","Survived"]}),
            ] {
                assert!(
                    serde_json::from_value::<CheckEvidence>(malformed)
                        .unwrap_err()
                        .is_data()
                );
            }
            Ok(())
        }

        #[test]
        fn scopes_run_receipts_and_preserves_textual_proof_witnesses() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let checks = json!(["cargo fmt", "cargo clippy"]);
            let diagnostic = json!("saved src/lib.rs");
            let mid = mutant_id("M");
            for (kind, event, expected_details) in [
                (
                    "foundation_passed",
                    foundation_event(&["cargo fmt", "cargo clippy"]),
                    &checks,
                ),
                (
                    "source_superseded",
                    superseded_event("saved src/lib.rs"),
                    &diagnostic,
                ),
            ] {
                run.log.record(&event)?;
                let rows = run.rows()?;
                let last = rows.last().unwrap();
                assert_eq!(&last["details"], expected_details);
                assert_eq!(last["kind"], kind);
                assert_eq!(last["mutant"], Value::Null);
            }
            let mut proof = mutant("M", json!("proof"), true);
            proof["detail"] = json!("Verus rejected the postcondition");
            run.log.record(&JournalEvent::MutantVerdict {
                details: proof.clone(),
                mutant: mid,
            })?;
            assert_eq!(run.rows()?.last().unwrap()["details"], proof);
            Ok(())
        }

        #[test]
        fn refuses_damaged_headers_and_discontinuous_tail_pairs_without_appending() -> io::Result<()>
        {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let mid = mutant_id("M");
            run.log
                .record(&activity_event("first", Some(&mid), json!("a")))?;
            run.log
                .record(&activity_event("last", None, json!(["b"])))?;
            let rows = run.rows()?;
            let mut cases = vec![
                vec![rows[1].clone()],
                vec![rows[0].clone(), rows[0].clone()],
            ];
            for (index, key, value) in [
                (0, "kind", json!("no-header")),
                (0, "sequence", json!(1)),
                (1, "run", json!("foreign")),
                (1, "kind", json!("run_finished")),
                (1, "kind", json!("mutant_result")),
                (1, "sequence", json!(0)),
                (2, "sequence", json!(u64::MAX)),
                (2, "sequence", json!(1)),
            ] {
                let mut damaged = rows.clone();
                damaged[index][key] = value;
                cases.push(damaged);
            }
            let mut missing = rows.clone();
            missing
                .last_mut()
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("mutant");
            cases.push(missing);
            let mut rolled = rows;
            rolled[1]["sequence"] = json!(u64::MAX);
            cases.push(rolled);
            for damaged in cases {
                run.overwrite(&damaged, "\n")?;
                assert_eq!(
                    run.log
                        .record(&activity_event("next", None, Value::Null))
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(run.rows()?, damaged);
            }
            Ok(())
        }

        #[test]
        fn appends_across_each_backwards_read_boundary() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let mid = mutant_id("M");
            run.log
                .record(&activity_event("chunk", Some(&mid), json!("")))?;
            let rows = run.rows()?;
            for bytes in [511, 512, 513, 1024, 1025] {
                let mut prefix = rows.clone();
                let empty_width = serde_json::to_vec(&prefix[1])?
                    .len()
                    .checked_add(1)
                    .unwrap();
                let padding = usize::checked_sub(bytes, empty_width).unwrap();
                prefix[1]["details"] = json!("x".repeat(padding));
                assert_eq!(
                    serde_json::to_vec(&prefix[1])?.len().checked_add(1),
                    Some(bytes)
                );
                run.overwrite(&prefix, "\n")?;
                run.log.record(&activity_event("next", None, Value::Null))?;
                let records = run.rows()?;
                assert_eq!(&records[..2], prefix.as_slice());
                assert_eq!(records[2]["sequence"], 2);
            }
            Ok(())
        }

        #[test]
        fn accepts_the_compiler_diagnostic_array_for_a_structural_kill() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let mid = mutant_id("M");
            let diagnostics = json!([{"code":"E0277", "message":"the trait bound is not satisfied", "spans":[{"is_primary":true}]}]);
            let mut row = mutant("M", json!("structure"), true);
            for malformed in [
                json!([]),
                json!([null]),
                json!([{}]),
                json!([diagnostics[0], false]),
            ] {
                row["detail"] = malformed;
                assert_eq!(
                    run.log
                        .record(&JournalEvent::MutantVerdict {
                            details: row.clone(),
                            mutant: mid.clone(),
                        })
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            }
            row["evidence"] = json!("proof");
            row["detail"] = json!({});
            assert_eq!(
                run.log
                    .record(&JournalEvent::MutantVerdict {
                        details: row.clone(),
                        mutant: mid.clone(),
                    })
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            let original = Run::new(&tree_id(PRIMARY_TREE))?;
            row["detail"] = json!({"verus":"invariant not satisfied"});
            original.attest(&row)?;
            for malformed in [json!(null), json!(false), json!("true")] {
                let mut bad = row.clone();
                bad["closed"] = malformed;
                assert_eq!(
                    original
                        .log
                        .record(&JournalEvent::MutantVerdict {
                            details: bad,
                            mutant: mid.clone(),
                        })
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            }
            let verified = report(&tree_id(PRIMARY_TREE), "passed", json!([row]));
            original.log.finish(&verified)?;
            assert_eq!(Journal::replay(original.dir.path())?, Some(verified));
            row["detail"] = diagnostics;
            row["evidence"] = json!("proof");
            assert_eq!(
                run.log
                    .record(&JournalEvent::MutantVerdict {
                        details: row.clone(),
                        mutant: mid,
                    })
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            row["evidence"] = json!("structure");
            run.attest(&row)?;
            let terminal = report(&tree_id(PRIMARY_TREE), "passed", json!([row]));
            run.log.finish(&terminal)?;
            assert_eq!(Journal::replay(run.dir.path())?, Some(terminal));
            Ok(())
        }

        #[test]
        fn preserves_the_stream_when_a_header_or_activity_is_invalid() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let header = run.rows()?;
            let mid = mutant_id("M");
            for details in [
                json!({"id":"M","detail":null,"evidence":"proof"}),
                json!({"id":"M","detail":"   ","evidence":"proof"}),
                json!({"id":"M","detail":"x","evidence":"inven ted"}),
                json!({"id":"other","detail":"x","evidence":"proof"}),
            ] {
                assert_eq!(
                    run.log
                        .record(&JournalEvent::MutantVerdict {
                            details,
                            mutant: mid.clone(),
                        })
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            }
            assert_eq!(run.rows()?, header);
            run.log
                .record(&activity_event("operation", None, Value::Null))?;
            let activities = run.rows()?;
            for (source, key, value) in [
                (&header, "kind", json!("")),
                (&header, "kind", json!("operation")),
                (&header, "mutant", json!("stray")),
                (&header, "details", json!("unexpected")),
                (&activities, "kind", json!("run_started")),
                (&activities, "kind", json!("")),
                (&activities, "mutant", json!("")),
                (&activities, "mutant", json!("  ")),
            ] {
                let mut damaged = source.clone();
                damaged.last_mut().unwrap()[key] = value;
                run.overwrite(&damaged, "\n")?;
                assert!(
                    run.log
                        .record(&activity_event("operation", None, Value::Null))
                        .is_err()
                );
                assert_eq!(run.rows()?, damaged);
            }
            Ok(())
        }

        #[test]
        fn appends_without_interleaving_and_rejects_closed_writers() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let mid = mutant_id("m");
            scope(|scope| {
                let workers = (0..4)
                    .map(|index| {
                        let log = run.log.clone();
                        let mutant_ref = mid.clone();
                        scope.spawn(move || {
                            log.record(&activity_event("worker", Some(&mutant_ref), json!(index)))
                        })
                    })
                    .collect::<Vec<_>>();
                for worker in workers {
                    worker.join().unwrap()?;
                }
                Ok::<(), io::Error>(())
            })?;
            let rows = run.rows()?;
            assert_eq!(rows.len(), 5);
            for (seq, row) in rows.iter().enumerate() {
                assert_eq!(row["sequence"], seq);
            }
            let mut payloads = rows
                .iter()
                .skip(1)
                .map(|row| row["details"].as_u64().unwrap())
                .collect::<Vec<_>>();
            payloads.sort_unstable();
            assert_eq!(payloads, [0, 1, 2, 3]);
            let original = rows;
            for (key, value) in [
                ("run", json!("other")),
                ("working_tree", json!("other")),
                ("working_tree", json!(tree_id(OTHER_TREE))),
                ("kind", json!("mutant_result")),
                ("kind", json!("run_finished")),
            ] {
                let mut broken = original.clone();
                broken.last_mut().unwrap()[key] = value;
                run.overwrite(&broken, "\n")?;
                assert!(
                    run.log
                        .record(&activity_event("worker", None, Value::Null))
                        .is_err()
                );
            }
            run.overwrite(&original, "")?;
            assert!(
                run.log
                    .record(&activity_event("worker", None, Value::Null))
                    .is_err()
            );
            Ok(())
        }
    }

    mod finish {
        use super::*;

        #[test]
        fn rejects_malformed_report_diagnostics() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let oracle = mutant("M", json!("proof"), true);
            run.attest(&oracle)?;
            let mut result = report(&tree_id(PRIMARY_TREE), "passed", json!([oracle]));
            for malformed in [Value::Null, json!(42), json!(""), json!("  ")] {
                result["error"] = malformed;
                let error = run.log.finish(&result).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(
                    error.to_string(),
                    "report diagnostic must be a nonblank string"
                );
            }
            assert_eq!(run.rows()?.len(), 3);
            Ok(())
        }

        #[test]
        fn rejects_diagnostics_on_completed_statuses_and_missing_diagnostic_on_superseded()
        -> io::Result<()> {
            let passed_run = Run::new(&tree_id(PRIMARY_TREE))?;
            let proof = mutant("M", json!("proof"), true);
            passed_run.attest(&proof)?;
            let mut passed = report(&tree_id(PRIMARY_TREE), "passed", json!([proof]));
            passed["error"] = json!("unexpected warning");
            let passed_err = passed_run.log.finish(&passed).unwrap_err();
            assert_eq!(passed_err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                passed_err.to_string(),
                "reported status disagrees with the presence of a diagnostic"
            );
            assert_eq!(passed_run.rows()?.len(), 3);

            let survived_run = Run::new(&tree_id(PRIMARY_TREE))?;
            let open = mutant("M", json!("open"), false);
            survived_run.attest(&open)?;
            let mut survived = report(&tree_id(PRIMARY_TREE), "survived", json!([open]));
            survived["error"] = json!("unexpected warning");
            let survived_err = survived_run.log.finish(&survived).unwrap_err();
            assert_eq!(survived_err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                survived_err.to_string(),
                "reported status disagrees with the presence of a diagnostic"
            );
            assert_eq!(survived_run.rows()?.len(), 3);

            let failed_run = Run::new(&tree_id(PRIMARY_TREE))?;
            let failed_tests = json!({
                "passed": false,
                "unit_tests": 1,
                "property_tests": 1,
                "missing": [],
                "failures": [{"package": "demo", "target": "demo", "tests": 1, "output": "boom"}],
            });
            failed_run.log.record(&JournalEvent::TestsExecuted {
                details: failed_tests.clone(),
            })?;
            let mut failed = report(&tree_id(PRIMARY_TREE), "failed", json!([]));
            failed["tests"] = failed_tests;
            failed["error"] = json!("unexpected warning");
            let failed_err = failed_run.log.finish(&failed).unwrap_err();
            assert_eq!(failed_err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                failed_err.to_string(),
                "reported status disagrees with the presence of a diagnostic"
            );
            assert_eq!(failed_run.rows()?.len(), 2);

            let superseded_run = Run::new(&tree_id(PRIMARY_TREE))?;
            superseded_run
                .log
                .record(&superseded_event("edited src/lib.rs"))?;
            let missing_diag = report(&tree_id(PRIMARY_TREE), "superseded", json!([]));
            let superseded_err = superseded_run.log.finish(&missing_diag).unwrap_err();
            assert_eq!(superseded_err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                superseded_err.to_string(),
                "reported status disagrees with the presence of a diagnostic"
            );
            assert_eq!(superseded_run.rows()?.len(), 2);
            Ok(())
        }

        #[test]
        fn rejects_overlapping_mutant_and_zero_mutant_function_ownership() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let mut row = mutant("M", json!("proof"), true);
            row["file"] = json!("src/lib.rs");
            row["function"] = json!("pkg::f");
            run.attest(&row)?;

            let mut overlapping = report(&tree_id(PRIMARY_TREE), "passed", json!([row]));
            overlapping["zero_mutant_functions"] = json!([{
                "file": "src/lib.rs",
                "function": "pkg::f",
                "reason": "no viable mutation sites",
            }]);
            let err = run.log.finish(&overlapping).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                err.to_string(),
                "function cannot appear in both mutants and zero_mutant_functions"
            );
            assert_eq!(run.rows()?.len(), 3);

            let tree = tree_id(PRIMARY_TREE);
            let mut aliased_zero = report(&tree, "passed", json!([row]));
            aliased_zero["zero_mutant_functions"] = json!([{
                "file": "src/./lib.rs",
                "function": "pkg::f",
                "reason": "no viable mutation sites",
            }]);
            assert_eq!(
                run.log.finish(&aliased_zero).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );

            let aliased_run = Run::new(&tree)?;
            let mut aliased_row = mutant("M", json!("proof"), true);
            aliased_row["file"] = json!("src/./lib.rs");
            aliased_row["function"] = json!("pkg::f");
            aliased_run.attest(&aliased_row)?;
            let mut aliased_mutant = report(&tree, "passed", json!([aliased_row]));
            aliased_mutant["zero_mutant_functions"] = json!([{
                "file": "src/lib.rs",
                "function": "pkg::f",
                "reason": "no viable mutation sites",
            }]);
            assert_eq!(
                aliased_run.log.finish(&aliased_mutant).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );

            // Legacy mutant rows omitting `file` remain compatible alongside canonical zero-mutant entries.
            let legacy_run = Run::new(&tree)?;
            let legacy_row = mutant("M", json!("proof"), true);
            legacy_run.attest(&legacy_row)?;
            let mut legacy_with_zero = report(&tree, "passed", json!([legacy_row]));
            legacy_with_zero["zero_mutant_functions"] = json!([{
                "file": "src/lib.rs",
                "function": "pkg::noop",
                "reason": "no viable mutation sites",
            }]);
            legacy_run.log.finish(&legacy_with_zero)?;

            let mut disjoint = report(&tree, "passed", json!([row]));
            disjoint["zero_mutant_functions"] = json!([
                {
                    "file": "src/lib.rs",
                    "function": "pkg::other",
                    "reason": "no viable mutation sites",
                },
                {
                    "file": "src/other.rs",
                    "function": "pkg::f",
                    "reason": "no viable mutation sites",
                },
            ]);
            run.log.finish(&disjoint)?;
            assert_eq!(Journal::replay(run.dir.path())?, Some(disjoint));
            Ok(())
        }

        #[test]
        fn rejects_empty_and_whitespace_zero_mutant_files() -> io::Result<()> {
            let tree = tree_id(PRIMARY_TREE);
            // Empty zero_mutant_functions provides no evidence for a pass; a non-empty entry does.
            let empty_zero_run = Run::new(&tree)?;
            let mut empty_zero = report(&tree, "passed", json!([]));
            empty_zero["zero_mutant_functions"] = json!([]);
            assert_eq!(
                empty_zero_run.log.finish(&empty_zero).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            // Reject whitespace-only filenames in zero_mutant_functions and mutant rows on finish and replay.
            let mut blank_zero = report(&tree, "passed", json!([]));
            blank_zero["zero_mutant_functions"] = json!([{
                "file": " ",
                "function": "pkg::noop",
                "reason": "no viable mutation sites",
            }]);
            assert_eq!(
                empty_zero_run.log.finish(&blank_zero).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            let blank_mutant_run = Run::new(&tree)?;
            let mut blank_mutant_row = mutant("M", json!("proof"), true);
            blank_mutant_row["file"] = json!(" ");
            blank_mutant_row["function"] = json!("pkg::f");
            blank_mutant_run.attest(&blank_mutant_row)?;
            let mut blank_mutant = report(&tree, "passed", json!([blank_mutant_row]));
            blank_mutant["zero_mutant_functions"] = json!([{
                "file": "src/lib.rs",
                "function": "pkg::other",
                "reason": "no viable mutation sites",
            }]);
            assert_eq!(
                blank_mutant_run
                    .log
                    .finish(&blank_mutant)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );

            let mut only_zero = report(&tree, "passed", json!([]));
            only_zero["zero_mutant_functions"] = json!([{
                "file": "src/lib.rs",
                "function": "pkg::noop",
                "reason": "no viable mutation sites",
            }]);
            empty_zero_run.log.finish(&only_zero)?;
            assert_eq!(Journal::replay(empty_zero_run.dir.path())?, Some(only_zero));
            let mut tampered = empty_zero_run.rows()?;
            tampered.last_mut().unwrap()["details"]["zero_mutant_functions"][0]["file"] =
                json!(" ");
            empty_zero_run.overwrite(&tampered, "\n")?;
            assert_eq!(
                Journal::replay(empty_zero_run.dir.path())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            Ok(())
        }

        #[test]
        fn preserves_duplicate_id_precedence_and_rejects_inconsistent_closure() -> io::Result<()> {
            let tree = tree_id(PRIMARY_TREE);
            let run = Run::new(&tree)?;
            let valid = mutant("M", json!("proof"), true);
            run.attest(&valid)?;

            let mut inconsistent_dup = valid.clone();
            inconsistent_dup["closed"] = json!(false);
            let dup_report = report(&tree, "passed", json!([valid, inconsistent_dup]));
            let dup_err = run.log.finish(&dup_report).unwrap_err();
            assert_eq!(dup_err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                dup_err.to_string(),
                "missing or duplicated mutation identity"
            );

            let mut false_for_proof = valid;
            false_for_proof["closed"] = json!(false);
            let bad_proof = report(&tree, "passed", json!([false_for_proof]));
            let proof_err = run.log.finish(&bad_proof).unwrap_err();
            assert_eq!(proof_err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                proof_err.to_string(),
                "mutation closure disagrees with its evidence"
            );

            let open_run = Run::new(&tree)?;
            let open_row = mutant("M-open", json!("open"), false);
            open_run.attest(&open_row)?;
            let mut true_for_open = open_row;
            true_for_open["closed"] = json!(true);
            let bad_open = report(&tree, "survived", json!([true_for_open]));
            let open_err = open_run.log.finish(&bad_open).unwrap_err();
            assert_eq!(open_err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                open_err.to_string(),
                "mutation closure disagrees with its evidence"
            );
            Ok(())
        }

        #[test]
        fn requires_a_diagnostic_to_withdraw_a_verdict_without_foundation() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let oracle = mutant("M", json!("open"), false);
            run.attest(&oracle)?;
            let mut result = report(&tree_id(PRIMARY_TREE), "incomplete", json!([]));
            assert!(run.log.finish(&result).is_err());
            result["error"] = json!("restoration audit failed");
            run.log.finish(&result)?;
            Ok(())
        }

        #[test]
        fn preserves_prior_receipts_when_an_incomplete_run_withdraws_all_claims() -> io::Result<()>
        {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let oracle = mutant("M", json!("proof"), true);
            run.attest(&oracle)?;
            run.log.record(&foundation_event(&["verify", "build"]))?;
            let mut result = report(&tree_id(PRIMARY_TREE), "incomplete", json!([]));
            result["error"] = json!("final source attestation failed");
            for checks in [
                json!(["invented"]),
                json!(["verify"]),
                json!(["build", "verify"]),
            ] {
                result["foundation_checks"] = checks;
                assert!(run.log.finish(&result).is_err());
            }
            result["foundation_checks"] = json!([]);
            result["mutants"] = json!([oracle]);
            assert!(run.log.finish(&result).is_err());
            result["mutants"] = json!([]);
            result["error"] = json!("  ");
            assert!(run.log.finish(&result).is_err());
            result["error"] = json!("final source attestation failed");
            run.log.finish(&result)?;
            assert_eq!(Journal::replay(run.dir.path())?, Some(result));
            assert!(
                run.rows()?
                    .iter()
                    .any(|row| row["kind"] == "foundation_passed"
                        && row["details"] == json!(["verify", "build"]))
            );
            assert!(
                run.rows()?
                    .iter()
                    .any(|row| row["kind"] == "mutant_verdict" && row["mutant"] == "M")
            );
            Ok(())
        }

        #[test]
        fn completed_selections_can_name_unicode_git_refs_but_require_a_reference() -> io::Result<()>
        {
            for (status, selection, valid) in [
                ("passed", "", false),
                ("survived", " \t", false),
                ("passed", "\u{2003}", true),
                ("passed", "changed in src/with space.rs", true),
                ("incomplete", "", true),
            ] {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let evidence = if status == "survived" {
                    json!("open")
                } else {
                    json!("proof")
                };
                let row = mutant("M", evidence, status != "survived");
                run.attest(&row)?;
                let mut value = report(&tree_id(PRIMARY_TREE), status, json!([row]));
                value["selection"] = json!(selection);
                assert_eq!(run.log.finish(&value).is_ok(), valid);
                assert_eq!(Journal::replay(run.dir.path())?, valid.then_some(value));
            }
            Ok(())
        }

        #[test]
        fn corroborates_public_labels_before_publishing_or_replaying_a_pass() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let base = mutant("M", json!({"suites":["killed","killed"]}), true);
            run.attest(&base)?;
            for (key, value) in [
                ("unit", json!("survived")),
                ("property", json!("survived")),
                ("outcome", json!("proof")),
                ("outcome", Value::Null),
            ] {
                let mut contradictory = base.clone();
                contradictory[key] = value;
                assert!(
                    run.log
                        .finish(&report(
                            &tree_id(PRIMARY_TREE),
                            "passed",
                            json!([contradictory])
                        ))
                        .is_err()
                );
            }
            let mut row = base;
            row["outcome"] = json!("suites");
            row["unit"] = json!("killed");
            row["property"] = json!("killed");
            let expected = report(&tree_id(PRIMARY_TREE), "passed", json!([row]));
            run.log.finish(&expected)?;
            assert_eq!(Journal::replay(run.dir.path())?, Some(expected));
            Ok(())
        }

        #[test]
        fn publishes_the_attested_suite_roles_in_order() -> io::Result<()> {
            for (unit, property) in [("killed", "survived"), ("survived", "killed")] {
                let wire = json!({"suites":[unit, property]});
                let proposed = mutant("M", wire, false);
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let other = mutant("another", json!("proof"), true);
                run.attest(&other)?;
                run.attest(&proposed)?;
                run.log.finish(&report(
                    &tree_id(PRIMARY_TREE),
                    "survived",
                    json!([proposed, other]),
                ))?;
                let rows = run.rows()?;
                let projected: Vec<_> = rows
                    .iter()
                    .filter(|row| row["kind"] == "mutant_result")
                    .map(|row| &row["details"])
                    .collect();
                assert_eq!(projected, [&proposed, &other]);
                let summary = rows.last().unwrap();
                assert_eq!(summary["kind"], "run_finished");
                assert_eq!(summary.get("mutant"), Some(&Value::Null));
                assert_eq!(summary["details"].get("mutants"), None);
            }
            Ok(())
        }

        #[test]
        fn superseded_run_preserves_historical_foundation_evidence_without_publishing_it()
        -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let checks = json!(["cargo check", "cargo verus build"]);
            let error = json!("superseded: source changed");
            run.log
                .record(&foundation_event(&["cargo check", "cargo verus build"]))?;
            run.log
                .record(&superseded_event("superseded: source changed"))?;
            let mut report = report(&tree_id(PRIMARY_TREE), "superseded", json!([]));
            report["error"] = error;
            let mut stale = report.clone();
            stale["foundation_checks"] = checks.clone();
            assert!(run.log.finish(&stale).is_err());
            run.log.finish(&report)?;
            assert_eq!(Journal::replay(run.dir.path())?, Some(report));
            assert_eq!(run.rows()?[1]["details"], checks);
            Ok(())
        }

        #[test]
        fn a_public_row_cannot_supply_missing_oracle_evidence() -> io::Result<()> {
            let result = mutant("M", json!("proof"), true);
            let mid = mutant_id("M");
            for field in ["evidence", "detail"] {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let mut raw = result.clone();
                raw.as_object_mut().unwrap().remove(field);
                run.log.record(&JournalEvent::Restored {
                    details: Value::Null,
                    mutant: mid.clone(),
                })?;
                run.inject_raw("mutant_verdict", Some(&mid), &raw)?;
                let before = run.rows()?;
                assert!(
                    run.log
                        .finish(&report(&tree_id(PRIMARY_TREE), "passed", json!([result])))
                        .is_err()
                );
                assert_eq!(run.rows()?, before);
            }
            Ok(())
        }
        #[test]
        fn requires_positive_run_scoped_foundation_evidence() -> io::Result<()> {
            for checks in [
                json!([null]),
                json!([false]),
                json!([""]),
                json!(["  "]),
                json!([]),
            ] {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let mut proposed = report(&tree_id(PRIMARY_TREE), "passed", json!([]));
                proposed["foundation_checks"] = checks.clone();
                run.inject_raw("foundation_passed", None, &checks)?;
                let before = run.rows()?;
                assert!(run.log.finish(&proposed).is_err(), "accepted {checks}");
                assert_eq!(run.rows()?, before);
                let diagnostic = json!("superseded: updated source");
                run.log
                    .record(&superseded_event("superseded: updated source"))?;
                let mut aborted = report(&tree_id(PRIMARY_TREE), "superseded", json!([]));
                aborted["error"] = diagnostic;
                assert!(
                    run.log.finish(&aborted).is_err(),
                    "invalid historical checks {checks}"
                );
            }
            for duplicate in [false, true] {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let checks = json!(["cargo check"]);
                let mut proposed = report(&tree_id(PRIMARY_TREE), "passed", json!([]));
                proposed["foundation_checks"] = checks.clone();
                let mid = mutant_id("m");
                let scope = (!duplicate).then_some(&mid);
                if duplicate {
                    run.log.record(&foundation_event(&["cargo check"]))?;
                    run.log.record(&foundation_event(&["cargo check"]))?;
                } else {
                    run.inject_raw("foundation_passed", scope, &checks)?;
                }
                assert!(run.log.finish(&proposed).is_err());
            }
            Ok(())
        }

        #[test]
        fn confirms_the_source_change_before_supersession() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let mut proposed = report(&tree_id(PRIMARY_TREE), "superseded", json!([]));
            proposed["error"] = json!("source changed");
            assert!(run.log.finish(&proposed).is_err());
            run.log.record(&superseded_event("source changed"))?;
            let mut wrong = proposed.clone();
            wrong["error"] = json!("other diagnostic");
            assert!(run.log.finish(&wrong).is_err());
            assert!(
                run.log
                    .finish(&report(&tree_id(PRIMARY_TREE), "incomplete", json!([])))
                    .is_err()
            );
            run.log.finish(&proposed)?;
            assert_eq!(Journal::replay(run.dir.path())?, Some(proposed));
            Ok(())
        }

        #[test]
        fn requires_each_oracle_field_to_match_the_public_result() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let result = mutant("m", json!("proof"), true);
            let mut observed = result.clone();
            observed["oracle"] = json!("original witness");
            run.attest(&observed)?;
            let mut altered = observed.clone();
            altered["oracle"] = json!("different witness");
            for proposed in [&result, &altered] {
                let terminal = report(&tree_id(PRIMARY_TREE), "passed", json!([proposed]));
                let error = run.log.finish(&terminal).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "oracle and final mutation evidence disagree"
                );
            }
            run.log
                .finish(&report(&tree_id(PRIMARY_TREE), "passed", json!([observed])))?;
            Ok(())
        }

        #[test]
        fn rejects_a_second_restoration_even_for_an_incomplete_report() -> io::Result<()> {
            let result = mutant("m", json!("proof"), true);
            let duplicate = Run::new(&tree_id(PRIMARY_TREE))?;
            duplicate.attest(&result)?;
            duplicate.log.record(&JournalEvent::Restored {
                details: Value::Null,
                mutant: mutant_id("m"),
            })?;
            assert!(
                duplicate
                    .log
                    .finish(&report(
                        &tree_id(PRIMARY_TREE),
                        "incomplete",
                        json!([result])
                    ))
                    .is_err()
            );
            Ok(())
        }

        #[test]
        fn refuses_to_publish_over_earlier_results_or_damaged_framing() -> io::Result<()> {
            use std::fs;
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let proof = mutant("m", json!("proof"), true);
            run.attest(&proof)?;
            run.log.record(&activity_event(
                "activity",
                Some(&mutant_id("m")),
                proof.clone(),
            ))?;
            run.log
                .record(&activity_event("other", None, Value::Null))?;
            let report = report(&tree_id(PRIMARY_TREE), "passed", json!([proof]));
            let rows = run.rows()?;
            for (kind, scope, message) in [
                (
                    "mutant_result",
                    json!("m"),
                    "unexpected or mismatched projected mutant",
                ),
                ("mutant_result", Value::Null, "result missing mutant ID"),
                ("run_finished", Value::Null, "unexpected terminal event"),
            ] {
                let mut damaged = rows.clone();
                damaged[1]["kind"] = json!(kind);
                damaged[1]["mutant"] = scope;
                run.overwrite(&damaged, "\n")?;
                let error = run.log.finish(&report).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(error.to_string(), message);
                assert_eq!(run.rows()?, damaged);
            }

            let file = run.dir.path().join("events.jsonl");
            let concatenated = format!(
                "{}{}\n{}\n{}\n{}\n",
                rows[0], rows[1], rows[2], rows[3], rows[4]
            );
            fs::write(&file, &concatenated)?;
            assert!(run.log.finish(&report).is_err());
            assert_eq!(fs::read_to_string(&file)?, concatenated);
            Ok(())
        }
        #[test]
        fn confirms_prior_oracle_and_restoration_receipts() -> io::Result<()> {
            let mid = mutant_id("m");
            let other = mutant_id("other");
            let proof = mutant("m", json!("proof"), true);
            let valid = report(&tree_id(PRIMARY_TREE), "passed", json!([proof]));
            for stage in [
                "no-restore",
                "wrong-id",
                "changed-detail",
                "extra-restore",
                "extra-verdict",
                "wrong-foundation",
            ] {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                match stage {
                    "no-restore" => run.log.record(&JournalEvent::MutantVerdict {
                        details: proof.clone(),
                        mutant: mid.clone(),
                    })?,
                    "wrong-id" => {
                        run.log.record(&JournalEvent::Restored {
                            details: Value::Null,
                            mutant: mid.clone(),
                        })?;
                        run.inject_raw(
                            "mutant_verdict",
                            Some(&mid),
                            &mutant("other", json!("proof"), true),
                        )?;
                    }
                    "changed-detail" => {
                        let mut observation = proof.clone();
                        observation["detail"] = json!("other");
                        run.attest(&observation)?;
                    }
                    "extra-restore" => {
                        run.attest(&proof)?;
                        run.log.record(&JournalEvent::Restored {
                            details: Value::Null,
                            mutant: other.clone(),
                        })?;
                    }
                    "extra-verdict" => {
                        run.attest(&proof)?;
                        run.attest(&mutant("other", json!("proof"), true))?;
                    }
                    _ => {
                        run.attest(&proof)?;
                        run.log.record(&foundation_event(&["cargo check"]))?;
                    }
                }
                assert!(run.log.finish(&valid).is_err());
            }
            let foreign = Run::new(&tree_id(PRIMARY_TREE))?;
            foreign
                .log
                .record(&activity_event("activity", None, Value::Null))?;
            foreign.attest(&proof)?;
            let mut mixed = foreign.rows()?;
            for bad_tree in [json!("wrong tree"), json!(tree_id(OTHER_TREE))] {
                mixed[1]["working_tree"] = bad_tree;
                foreign.overwrite(&mixed, "\n")?;
                assert!(foreign.log.finish(&valid).is_err());
            }

            let sealed = Run::new(&tree_id(PRIMARY_TREE))?;
            sealed
                .log
                .finish(&report(&tree_id(PRIMARY_TREE), "incomplete", json!([])))?;
            let mut damaged = sealed.rows()?;
            let mut extra = damaged[0].clone();
            extra["kind"] = json!("unexpected");
            extra["sequence"] = json!(damaged.len());
            damaged.push(extra);
            sealed.overwrite(&damaged, "\n")?;
            assert!(
                sealed
                    .log
                    .finish(&report(&tree_id(PRIMARY_TREE), "incomplete", json!([])))
                    .is_err()
            );

            let source_only = Run::new(&tree_id(PRIMARY_TREE))?;
            let mut foundation = report(&tree_id(PRIMARY_TREE), "passed", json!([]));
            foundation["foundation_checks"] = json!(["cargo check"]);
            source_only
                .log
                .record(&foundation_event(&["cargo check"]))?;
            source_only.log.finish(&foundation)?;
            assert_eq!(
                source_only.rows()?.last().unwrap()["details"]["status"],
                "passed"
            );
            Ok(())
        }

        #[test]
        fn rejects_invalid_foundation_names_and_mutant_ids_before_io() -> io::Result<()> {
            use std::fs;
            let missing = Run::new(&tree_id(PRIMARY_TREE))?;
            fs::remove_file(missing.dir.path().join("events.jsonl"))?;
            let mut terminal = report(&tree_id(PRIMARY_TREE), "incomplete", json!([]));
            let row = mutant("M", json!("proof"), true);
            terminal["mutants"] = json!([mutant(" ", json!("proof"), true)]);
            assert_eq!(
                missing.log.finish(&terminal).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            terminal["mutants"] = json!([row, row]);
            let error = missing.log.finish(&terminal).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "missing or duplicated mutation identity");
            terminal["mutants"] = json!([]);
            for name in [Value::Null, json!(1), json!(" ")] {
                terminal["foundation_checks"] = json!([name]);
                assert_eq!(
                    missing.log.finish(&terminal).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
            terminal["foundation_checks"] = json!(["cargo check"]);
            assert_eq!(
                missing.log.finish(&terminal).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            Ok(())
        }

        #[test]
        fn validates_report_evidence_before_publication() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let empty = report(&tree_id(PRIMARY_TREE), "incomplete", json!([]));
            for key in [
                "selection",
                "mutants",
                "foundation_checks",
                "status",
                "working_tree",
            ] {
                let mut missing = empty.clone();
                missing.as_object_mut().unwrap().remove(key);
                assert_eq!(
                    run.log.finish(&missing).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
                let mut wrong = empty.clone();
                wrong[key] = json!(123);
                assert_eq!(
                    run.log.finish(&wrong).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
            let proof = mutant("m", json!("proof"), true);
            let open = mutant("m", json!("open"), false);
            let wrong = mutant("m", json!("proof"), false);
            for invalid in [
                report(&tree_id(PRIMARY_TREE), "passed", json!([])),
                report(&tree_id(OTHER_TREE), "passed", json!([proof])),
                report(&tree_id(PRIMARY_TREE), "survived", json!([proof])),
                report(&tree_id(PRIMARY_TREE), "passed", json!([open])),
                report(&tree_id(PRIMARY_TREE), "passed", json!([wrong])),
                report(&tree_id(PRIMARY_TREE), "passed", json!([proof, proof])),
                report(
                    &tree_id(PRIMARY_TREE),
                    "passed",
                    json!([mutant("", json!("proof"), true)]),
                ),
            ] {
                assert_eq!(
                    run.log.finish(&invalid).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(run.rows()?.len(), 1);
            }
            let closed_run = Run::new(&tree_id(PRIMARY_TREE))?;
            closed_run.attest(&proof)?;
            closed_run
                .log
                .finish(&report(&tree_id(PRIMARY_TREE), "passed", json!([proof])))?;
            assert_eq!(
                Journal::replay(closed_run.dir.path())?,
                Some(report(&tree_id(PRIMARY_TREE), "passed", json!([proof])))
            );

            let valid = report(&tree_id(PRIMARY_TREE), "survived", json!([open]));
            assert!(run.log.finish(&valid).is_err());
            run.attest(&open)?;
            run.log.finish(&valid)?;
            assert!(run.log.finish(&valid).is_err());
            assert_eq!(run.rows()?.last().unwrap()["details"]["status"], "survived");
            Ok(())
        }

        #[test]
        fn reconciles_tests_executed_receipts_and_failed_status() -> io::Result<()> {
            let passed_tests = json!({
                "passed": true,
                "unit_tests": 2,
                "property_tests": 1,
                "missing": [],
                "failures": [],
            });
            let failed_tests = json!({
                "passed": false,
                "unit_tests": 1,
                "property_tests": 1,
                "missing": [],
                "failures": [{"package": "demo", "target": "demo", "tests": 1, "output": "boom"}],
            });

            let ok_run = Run::new(&tree_id(PRIMARY_TREE))?;
            let mut ok_report = report(&tree_id(PRIMARY_TREE), "passed", json!([]));
            ok_report["tests"] = passed_tests.clone();
            assert_eq!(
                ok_run.log.finish(&ok_report).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            ok_run.log.record(&JournalEvent::TestsExecuted {
                details: passed_tests.clone(),
            })?;
            ok_run.log.finish(&ok_report)?;
            assert_eq!(Journal::replay(ok_run.dir.path())?, Some(ok_report.clone()));

            let dup_run = Run::new(&tree_id(PRIMARY_TREE))?;
            dup_run.log.record(&JournalEvent::TestsExecuted {
                details: passed_tests.clone(),
            })?;
            dup_run.log.record(&JournalEvent::TestsExecuted {
                details: passed_tests,
            })?;
            assert_eq!(
                dup_run.log.finish(&ok_report).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );

            let fail_run = Run::new(&tree_id(PRIMARY_TREE))?;
            let mut fail_report = report(&tree_id(PRIMARY_TREE), "failed", json!([]));
            fail_report["tests"] = failed_tests.clone();
            fail_run.log.record(&JournalEvent::TestsExecuted {
                details: failed_tests.clone(),
            })?;
            for wrong in ["passed", "survived"] {
                let mut wrong_status = fail_report.clone();
                wrong_status["status"] = json!(wrong);
                assert_eq!(
                    fail_run.log.finish(&wrong_status).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
            fail_run.log.finish(&fail_report)?;
            assert_eq!(Journal::replay(fail_run.dir.path())?, Some(fail_report));

            let mutant_run = Run::new(&tree_id(PRIMARY_TREE))?;
            let open = mutant("m", json!("open"), false);
            mutant_run.attest(&open)?;
            assert_eq!(
                mutant_run
                    .log
                    .finish(&report(&tree_id(PRIMARY_TREE), "failed", json!([open])))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );

            let mixed_run = Run::new(&tree_id(PRIMARY_TREE))?;
            mixed_run.log.record(&JournalEvent::TestsExecuted {
                details: failed_tests.clone(),
            })?;
            let mut mixed_report = report(&tree_id(PRIMARY_TREE), "survived", json!([]));
            mixed_report["tests"] = failed_tests;
            mixed_report["coverage"] = json!([{"passed": false}]);
            assert_eq!(
                mixed_run.log.finish(&mixed_report).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            Ok(())
        }

        #[test]
        fn rejects_contradictory_and_zero_count_tests_receipts() -> io::Result<()> {
            let bad_run = Run::new(&tree_id(PRIMARY_TREE))?;
            for contradictory in [
                json!({
                    "passed": true,
                    "unit_tests": 0,
                    "property_tests": 0,
                    "missing": [],
                    "failures": [],
                }),
                json!({
                    "passed": true,
                    "unit_tests": 1,
                    "property_tests": 0,
                    "missing": [],
                    "failures": [],
                }),
                json!({
                    "passed": true,
                    "unit_tests": 0,
                    "property_tests": 1,
                    "missing": [],
                    "failures": [],
                }),
                json!({
                    "passed": true,
                    "unit_tests": 1,
                    "property_tests": 0,
                    "missing": ["missing property tests"],
                    "failures": [],
                }),
                json!({
                    "passed": false,
                    "unit_tests": 1,
                    "property_tests": 1,
                    "missing": [],
                    "failures": [],
                }),
            ] {
                assert_eq!(
                    bad_run
                        .log
                        .record(&JournalEvent::TestsExecuted {
                            details: contradictory.clone(),
                        })
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
                let mut forged = report(&tree_id(PRIMARY_TREE), "passed", json!([]));
                forged["tests"] = contradictory;
                assert_eq!(
                    bad_run.log.finish(&forged).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
            Ok(())
        }

        #[test]
        fn withdraws_tests_receipt_when_run_is_superseded() -> io::Result<()> {
            let passed_tests = json!({
                "passed": true,
                "unit_tests": 2,
                "property_tests": 1,
                "missing": [],
                "failures": [],
            });
            let superseded = Run::new(&tree_id(PRIMARY_TREE))?;
            superseded.log.record(&JournalEvent::TestsExecuted {
                details: passed_tests.clone(),
            })?;
            superseded
                .log
                .record(&superseded_event("changed src/lib.rs"))?;
            let mut superseded_with_tests = report(&tree_id(PRIMARY_TREE), "superseded", json!([]));
            superseded_with_tests["error"] = json!("changed src/lib.rs");
            superseded_with_tests["tests"] = passed_tests;
            assert_eq!(
                superseded
                    .log
                    .finish(&superseded_with_tests)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            let mut superseded_clean = report(&tree_id(PRIMARY_TREE), "superseded", json!([]));
            superseded_clean["error"] = json!("changed src/lib.rs");
            superseded.log.finish(&superseded_clean)?;
            assert_eq!(
                Journal::replay(superseded.dir.path())?,
                Some(superseded_clean)
            );
            Ok(())
        }
    }

    mod replay {
        use super::*;
        use std::path::{Path, PathBuf};

        #[test]
        fn replays_mutants_in_the_published_order() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            let proof = mutant("a", json!("proof"), true);
            let open = mutant("b", json!("open"), false);
            run.attest(&proof)?;
            run.attest(&open)?;
            let result = report(&tree_id(PRIMARY_TREE), "survived", json!([open, proof]));
            run.log.finish(&result)?;
            assert_eq!(Journal::replay(run.dir.path())?, Some(result));
            Ok(())
        }

        #[test]
        fn replays_legacy_wire_journal_deterministically() -> io::Result<()> {
            use std::fs;
            let dir = tempfile::tempdir()?;
            let run_dir = dir.path().join("run-legacy");
            fs::create_dir_all(&run_dir)?;
            let tree = PRIMARY_TREE;
            let base: u64 = 1_700_000_000_000;
            let lines = [
                json!({"sequence":0,"unix_millis":base,"run":"run-legacy","working_tree":tree,"kind":"run_started","mutant":null,"details":null}),
                json!({"sequence":1,"unix_millis":base.checked_add(1).unwrap(),"run":"run-legacy","working_tree":tree,"kind":"scope_selected","mutant":null,"details":{"functions":[]}}),
                json!({"sequence":2,"unix_millis":base.checked_add(2).unwrap(),"run":"run-legacy","working_tree":tree,"kind":"restored","mutant":"m-1","details":{"path":"src/lib.rs"}}),
                json!({"sequence":3,"unix_millis":base.checked_add(3).unwrap(),"run":"run-legacy","working_tree":tree,"kind":"mutant_verdict","mutant":"m-1","details":{"id":"m-1","evidence":"proof","closed":true,"detail":"verus rejected"}}),
                json!({"sequence":4,"unix_millis":base.checked_add(4).unwrap(),"run":"run-legacy","working_tree":tree,"kind":"mutant_result","mutant":"m-1","details":{"id":"m-1","evidence":"proof","closed":true,"detail":"verus rejected"}}),
                json!({"sequence":5,"unix_millis":base.checked_add(5).unwrap(),"run":"run-legacy","working_tree":tree,"kind":"run_finished","mutant":null,"details":{"working_tree":tree,"selection":"HEAD","status":"passed","foundation_checks":[]}}),
            ];
            let mut body = lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            body.push('\n');
            fs::write(run_dir.join("events.jsonl"), body)?;
            let expected = json!({
                "working_tree": tree,
                "selection": "HEAD",
                "status": "passed",
                "foundation_checks": [],
                "mutants": [{"id":"m-1","evidence":"proof","closed":true,"detail":"verus rejected"}],
            });
            assert_eq!(Journal::replay(&run_dir)?, Some(expected));
            assert_eq!(
                Journal::replay(&dir.path().join("missing-run"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::NotFound
            );
            Ok(())
        }

        fn write_legacy_stream(dir: &Path, name: &str, lines: &[Value]) -> io::Result<PathBuf> {
            use std::fs;

            let run_dir = dir.join(name);
            fs::create_dir_all(&run_dir)?;
            let mut body = lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            body.push('\n');
            fs::write(run_dir.join("events.jsonl"), body)?;
            Ok(run_dir)
        }

        #[test]
        fn replays_legacy_tests_superseded_and_foundation_journals() -> io::Result<()> {
            let dir = tempfile::tempdir()?;
            let tree = PRIMARY_TREE;
            let base: u64 = 1_700_000_000_000;
            let t1 = base.checked_add(1).unwrap();
            let t2 = base.checked_add(2).unwrap();

            let tests_payload = json!({
                "passed": true,
                "unit_tests": 2,
                "property_tests": 1,
                "missing": [],
                "failures": [],
            });
            let tests_dir = write_legacy_stream(
                dir.path(),
                "run-legacy-tests",
                &[
                    json!({"sequence":0,"unix_millis":base,"run":"run-legacy-tests","working_tree":tree,"kind":"run_started","mutant":null,"details":null}),
                    json!({"sequence":1,"unix_millis":t1,"run":"run-legacy-tests","working_tree":tree,"kind":"tests_executed","mutant":null,"details":&tests_payload}),
                    json!({"sequence":2,"unix_millis":t2,"run":"run-legacy-tests","working_tree":tree,"kind":"run_finished","mutant":null,"details":{"working_tree":tree,"selection":"HEAD","status":"passed","foundation_checks":[],"tests":&tests_payload}}),
                ],
            )?;
            assert_eq!(
                Journal::replay(&tests_dir)?,
                Some(json!({
                    "working_tree": tree,
                    "selection": "HEAD",
                    "status": "passed",
                    "foundation_checks": [],
                    "tests": tests_payload,
                    "mutants": [],
                }))
            );

            let sup_dir = write_legacy_stream(
                dir.path(),
                "run-legacy-superseded",
                &[
                    json!({"sequence":0,"unix_millis":base,"run":"run-legacy-superseded","working_tree":tree,"kind":"run_started","mutant":null,"details":null}),
                    json!({"sequence":1,"unix_millis":t1,"run":"run-legacy-superseded","working_tree":tree,"kind":"source_superseded","mutant":null,"details":"edited src/lib.rs"}),
                    json!({"sequence":2,"unix_millis":t2,"run":"run-legacy-superseded","working_tree":tree,"kind":"run_finished","mutant":null,"details":{"working_tree":tree,"selection":"HEAD","status":"superseded","error":"edited src/lib.rs","foundation_checks":[]}}),
                ],
            )?;
            assert_eq!(
                Journal::replay(&sup_dir)?,
                Some(json!({
                    "working_tree": tree,
                    "selection": "HEAD",
                    "status": "superseded",
                    "error": "edited src/lib.rs",
                    "foundation_checks": [],
                    "mutants": [],
                }))
            );

            let fnd_dir = write_legacy_stream(
                dir.path(),
                "run-legacy-foundation",
                &[
                    json!({"sequence":0,"unix_millis":base,"run":"run-legacy-foundation","working_tree":tree,"kind":"run_started","mutant":null,"details":null}),
                    json!({"sequence":1,"unix_millis":t1,"run":"run-legacy-foundation","working_tree":tree,"kind":"foundation_passed","mutant":null,"details":["cargo check"]}),
                    json!({"sequence":2,"unix_millis":t2,"run":"run-legacy-foundation","working_tree":tree,"kind":"run_finished","mutant":null,"details":{"working_tree":tree,"selection":"HEAD","status":"passed","foundation_checks":["cargo check"]}}),
                ],
            )?;
            assert_eq!(
                Journal::replay(&fnd_dir)?,
                Some(json!({
                    "working_tree": tree,
                    "selection": "HEAD",
                    "status": "passed",
                    "foundation_checks": ["cargo check"],
                    "mutants": [],
                }))
            );
            Ok(())
        }

        #[test]
        fn replays_legacy_incomplete_and_rejects_contradictory_passed_journal() -> io::Result<()> {
            let dir = tempfile::tempdir()?;
            let tree = PRIMARY_TREE;
            let base: u64 = 1_700_000_000_000;
            let t1 = base.checked_add(1).unwrap();
            let t2 = base.checked_add(2).unwrap();
            let t3 = base.checked_add(3).unwrap();
            let t4 = base.checked_add(4).unwrap();

            let inc_verdict =
                json!({"id":"m-1","evidence":"proof","closed":true,"detail":"verus rejected"});
            let inc_dir = write_legacy_stream(
                dir.path(),
                "run-legacy-incomplete",
                &[
                    json!({"sequence":0,"unix_millis":base,"run":"run-legacy-incomplete","working_tree":tree,"kind":"run_started","mutant":null,"details":null}),
                    json!({"sequence":1,"unix_millis":t1,"run":"run-legacy-incomplete","working_tree":tree,"kind":"restored","mutant":"m-1","details":null}),
                    json!({"sequence":2,"unix_millis":t2,"run":"run-legacy-incomplete","working_tree":tree,"kind":"mutant_verdict","mutant":"m-1","details":&inc_verdict}),
                    json!({"sequence":3,"unix_millis":t3,"run":"run-legacy-incomplete","working_tree":tree,"kind":"mutant_result","mutant":"m-1","details":&inc_verdict}),
                    json!({"sequence":4,"unix_millis":t4,"run":"run-legacy-incomplete","working_tree":tree,"kind":"run_finished","mutant":null,"details":{"working_tree":tree,"selection":"HEAD","status":"incomplete","error":"interrupted","foundation_checks":[]}}),
                ],
            )?;
            assert_eq!(
                Journal::replay(&inc_dir)?,
                Some(json!({
                    "working_tree": tree,
                    "selection": "HEAD",
                    "status": "incomplete",
                    "error": "interrupted",
                    "foundation_checks": [],
                    "mutants": [inc_verdict],
                }))
            );

            let bad_dir = write_legacy_stream(
                dir.path(),
                "run-legacy-bad-passed",
                &[
                    json!({"sequence":0,"unix_millis":base,"run":"run-legacy-bad-passed","working_tree":tree,"kind":"run_started","mutant":null,"details":null}),
                    json!({"sequence":1,"unix_millis":t1,"run":"run-legacy-bad-passed","working_tree":tree,"kind":"foundation_passed","mutant":null,"details":["cargo check"]}),
                    json!({"sequence":2,"unix_millis":t2,"run":"run-legacy-bad-passed","working_tree":tree,"kind":"run_finished","mutant":null,"details":{"working_tree":tree,"selection":"HEAD","status":"passed","error":"contradictory error","foundation_checks":["cargo check"]}}),
                ],
            )?;
            let err = Journal::replay(&bad_dir).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                err.to_string(),
                "reported status disagrees with the presence of a diagnostic"
            );
            Ok(())
        }

        #[test]
        fn rejects_unidentified_projected_results() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            run.log
                .record(&activity_event("worker", None, Value::Null))?;
            let mut rows = run.rows()?;
            let projected = rows.last_mut().unwrap();
            projected["kind"] = json!("mutant_result");
            projected["details"] = json!({});
            run.overwrite(&rows, "\n")?;
            assert_eq!(
                Journal::replay(run.dir.path()).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            Ok(())
        }

        #[test]
        fn rejects_malformed_wire_receipts_on_replay() -> io::Result<()> {
            let mid = mutant_id("M");
            for (kind, mutant_opt, details) in [
                ("restored", None, json!({"path": "src/lib.rs"})),
                (
                    "mutant_verdict",
                    None,
                    json!({"id": "M", "evidence": "proof", "detail": "x"}),
                ),
                ("source_superseded", Some(&mid), json!("edited")),
                ("source_superseded", None, json!("   ")),
                ("tests_executed", Some(&mid), json!({})),
                ("foundation_passed", Some(&mid), json!(["cargo check"])),
                ("foundation_passed", None, json!([])),
                ("  ", None, Value::Null),
            ] {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                run.inject_raw(kind, mutant_opt, &details)?;
                assert_eq!(
                    Journal::replay(run.dir.path()).unwrap_err().kind(),
                    io::ErrorKind::InvalidData,
                    "expected replay rejection for ({kind:?}, {mutant_opt:?}, {details})"
                );
            }
            Ok(())
        }

        #[test]
        fn reconstructs_terminal_evidence_and_rejects_damaged_streams() -> io::Result<()> {
            let run = Run::new(&tree_id(PRIMARY_TREE))?;
            run.log.record(&activity_event(
                "checked",
                Some(&mutant_id("m")),
                json!("x".repeat(1025)),
            ))?;
            assert_eq!(Journal::replay(run.dir.path())?, None);
            let result = report(
                &tree_id(PRIMARY_TREE),
                "passed",
                json!([mutant("m", json!("proof"), true)]),
            );
            run.attest(&mutant("m", json!("proof"), true))?;
            run.log.finish(&result)?;
            assert_eq!(Journal::replay(run.dir.path())?, Some(result));
            let rows = run.rows()?;
            run.overwrite(&rows[..4], "\n")?;
            assert_eq!(Journal::replay(run.dir.path())?, None);
            run.overwrite(&rows[..5], "\n")?;
            let error = Journal::replay(run.dir.path()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "interrupted terminal projection");
            for (i, key, bad) in [
                (1, "sequence", json!(0)),
                (1, "run", json!("other")),
                (1, "working_tree", json!("other")),
                (1, "working_tree", json!(tree_id(OTHER_TREE))),
                (1, "kind", json!("run_started")),
                (4, "mutant", json!("other")),
                (5, "mutant", json!("other")),
            ] {
                let mut broken = rows.clone();
                broken[i][key] = bad;
                run.overwrite(&broken, "\n")?;
                assert_eq!(
                    Journal::replay(run.dir.path()).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
            let mut appended = rows.clone();
            let mut row = rows[1].clone();
            row["sequence"] = json!(rows.len());
            appended.push(row);
            run.overwrite(&appended, "\n")?;
            assert_eq!(
                Journal::replay(run.dir.path()).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            let mut interleaved = rows.clone();
            interleaved[5]["kind"] = json!("activity");
            interleaved[5]["details"] = Value::Null;
            let mut summary = rows[5].clone();
            summary["sequence"] = json!(interleaved.len());
            interleaved.push(summary);
            run.overwrite(&interleaved, "\n")?;
            let interleaved_error = Journal::replay(run.dir.path()).unwrap_err();
            assert_eq!(
                interleaved_error.to_string(),
                "activity followed projected results"
            );

            let mut malformed = rows.clone();
            malformed[5]["details"] = Value::Null;
            run.overwrite(&malformed, "\n")?;
            let malformed_error = Journal::replay(run.dir.path()).unwrap_err();
            assert_eq!(malformed_error.to_string(), "malformed run summary");

            let mut forged = rows.clone();
            forged[5]["details"]["mutants"] = json!([]);
            run.overwrite(&forged, "\n")?;
            assert_eq!(
                Journal::replay(run.dir.path()).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            run.overwrite(&rows, "")?;
            assert_eq!(
                Journal::replay(run.dir.path()).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            Ok(())
        }
    }
}
