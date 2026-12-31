//! Generated journal inputs and independent replay properties.

#![expect(
    clippy::inline_modules,
    reason = "test discovery uses these exact method namespaces"
)]
#![expect(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    reason = "the generator constructs each accessed record"
)]
#![expect(
    clippy::arithmetic_side_effects,
    clippy::default_numeric_fallback,
    reason = "fixture lengths are bounded and JSON indices are small positive integers"
)]

mod io {
    mod error {
        mod from {
            mod events_error {
                use super::super::super::super::super::EventsError;
                use proptest::prelude::*;
                use proptest::test_runner::FileFailurePersistence;
                use std::io;

                proptest! {
                    #![proptest_config(ProptestConfig {
                        cases: 24,
                        failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                        ..ProptestConfig::default()
                    })]
                    #[test]
                    fn preserves_invalid_data_kind_and_message_across_variants(index in 0..5) {
                        let variant = match index {
                            0 => EventsError::SkippedNotArray,
                            1 => EventsError::TestsPassedDisagrees,
                            2 => EventsError::MutationClosureDisagrees,
                            3 => EventsError::MutantRowFileInvalid,
                            _ => EventsError::TruncatedEntry,
                        };
                        let expected = variant.to_string();
                        let converted = io::Error::from(variant);
                        prop_assert_eq!(converted.kind(), io::ErrorKind::InvalidData);
                        prop_assert_eq!(converted.to_string(), expected);
                    }
                }
            }
        }
    }
}

mod observation {
    mod try_from {
        mod raw_observation {
            use super::super::super::super::{EventsError, Observation, RawObservation};
            use crate::mutation::MutantId;
            use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;

            proptest! {
                #![proptest_config(ProptestConfig {
                    cases: 24,
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                    ..ProptestConfig::default()
                })]
                #[test]
                fn accepts_only_matching_closure_for_generated_observations(
                    id in any::<MutantId>(),
                    variant in 0..8,
                    closed in any::<bool>(),
                ) {
                    let evidence = match variant {
                        0 => CheckEvidence::Proof,
                        1 => CheckEvidence::Structure,
                        2 => CheckEvidence::EquivalentByLint,
                        3 => CheckEvidence::Open,
                        4 => CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed),
                        5 => CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived),
                        6 => CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Killed),
                        _ => CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Survived),
                    };
                    let decoded = Observation::try_from(RawObservation {
                        id: id.clone(),
                        evidence,
                        closed,
                    });
                    if closed == evidence.closed() {
                        let obs = decoded.unwrap();
                        prop_assert_eq!(obs.closed(), evidence.closed());
                        prop_assert_eq!(obs.evidence, evidence);
                        prop_assert_eq!(obs.id, id);
                    } else {
                        prop_assert!(matches!(decoded, Err(EventsError::MutationClosureDisagrees)));
                    }
                }
            }
        }
    }
}

mod is_valid_mutant_witness {
    use super::super::is_valid_mutant_witness;
    use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};
    use proptest::prelude::*;
    use proptest::test_runner::FileFailurePersistence;
    use serde_json::{Value, json};

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 24,
            failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
            ..ProptestConfig::default()
        })]
        #[test]
        fn matches_witness_shape_rules_across_evidence_variants(
            text in "[A-Za-z0-9]{1,12}",
            spaces in "[ \t\r\n]{0,6}",
            number in any::<i64>(),
            flag in any::<bool>(),
            structure in any::<bool>(),
        ) {
            let evidence = if structure {
                CheckEvidence::Structure
            } else if flag {
                CheckEvidence::Proof
            } else {
                CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed)
            };
            let text_val = json!(text);
            let obj_val = json!({"msg": text});
            let blank_val = json!(spaces);
            let empty_obj = json!({});
            let num_val = json!(number);
            let bool_val = json!(flag);
            let empty_arr = json!([]);
            let diag_arr = json!([{"msg": text}]);
            let arr_with_empty_obj = json!([{"msg": text}, {}]);
            let arr_with_num = json!([{"msg": text}, number]);
            prop_assert!(is_valid_mutant_witness(evidence, &text_val));
            prop_assert!(is_valid_mutant_witness(evidence, &obj_val));
            prop_assert!(!is_valid_mutant_witness(evidence, &blank_val));
            prop_assert!(!is_valid_mutant_witness(evidence, &empty_obj));
            prop_assert!(!is_valid_mutant_witness(evidence, &num_val));
            prop_assert!(!is_valid_mutant_witness(evidence, &bool_val));
            prop_assert!(!is_valid_mutant_witness(evidence, &Value::Null));
            prop_assert!(!is_valid_mutant_witness(evidence, &empty_arr));
            prop_assert_eq!(is_valid_mutant_witness(evidence, &diag_arr), structure);
            prop_assert!(!is_valid_mutant_witness(evidence, &arr_with_empty_obj));
            prop_assert!(!is_valid_mutant_witness(evidence, &arr_with_num));
        }
    }
}

mod journal_event {
    mod activity {
        use crate::mutation::MutantId;
        use crate::{ActivityKind, JournalEvent};
        use proptest::prelude::*;
        use proptest::test_runner::FileFailurePersistence;
        use serde_json::{Value, json};
        use std::io;

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 24,
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                ..ProptestConfig::default()
            })]
            #[test]
            fn builds_valid_activity_and_rejects_blank_or_reserved(
                suffix in "[a-z0-9._-]{1,16}",
                mutant in prop::option::of(any::<MutantId>()),
                payload in any::<i64>(),
                spaces in "[ \t\r\n]{0,6}",
            ) {
                let kind = format!("telemetry_{suffix}");
                let event = JournalEvent::activity(&kind, mutant.as_ref(), json!(payload))?;
                prop_assert_eq!(
                    event,
                    JournalEvent::Activity {
                        details: json!(payload),
                        kind: ActivityKind::try_new(kind).unwrap(),
                        mutant,
                    }
                );
                let blank_err = JournalEvent::activity(&spaces, None, Value::Null).unwrap_err();
                prop_assert_eq!(blank_err.kind(), io::ErrorKind::InvalidData);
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
                    let err = JournalEvent::activity(reserved, None, Value::Null).unwrap_err();
                    prop_assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                }
            }
        }
    }
}

mod valid_activity_kind {
    mod predicate {
        mod check {
            mod str {
                use crate::{ActivityKind, ActivityKindError, BadActivityKind, ValidActivityKind};
                use proptest::prelude::*;
                use proptest::test_runner::FileFailurePersistence;
                use verin::Predicate as _;

                proptest! {
                    #![proptest_config(ProptestConfig {
                        cases: 24,
                        failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                        ..ProptestConfig::default()
                    })]
                    #[test]
                    fn classifies_generated_valid_blank_and_reserved_names(
                        suffix in "[a-z0-9._-]{1,16}",
                        spaces in "[ \t\r\n]{0,6}",
                    ) {
                        let valid = format!("evt_{suffix}");
                        prop_assert_eq!(ValidActivityKind::check(&valid), Ok(()));
                        let parsed = ActivityKind::try_new(valid.clone()).unwrap();
                        prop_assert_eq!(parsed.as_inner(), &valid);
                        prop_assert_eq!(ValidActivityKind::check(&spaces), Err(BadActivityKind::Blank));
                        prop_assert_eq!(
                            ActivityKind::try_new(spaces),
                            Err(ActivityKindError::ValidActivityKind(BadActivityKind::Blank))
                        );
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
                            prop_assert_eq!(
                                ValidActivityKind::check(reserved),
                                Err(BadActivityKind::ReservedOrTyped)
                            );
                        }
                    }
                }
            }
        }
    }
}

mod journal {

    mod debug {
        mod fmt {
            use crate::Journal;
            use crate::checkout::GitTreeId;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;
            use std::fs;
            use tempfile::tempdir;

            proptest! {
                #![proptest_config(ProptestConfig {
                    cases: 16,
                    failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))),
                    ..ProptestConfig::default()
                })]
                #[test]
                fn quotes_arbitrary_sources(source in any::<GitTreeId>()) {
                    let directory = tempdir()?;
                    let run = directory.path().join("run");
                    fs::create_dir_all(&run)?;
                    let handle = Journal::create(&run, &source)?;
                    let path = run.join("events.jsonl");
                    let expected = format!("Journal {{ path: {path:?}, run: \"run\", working_tree: {source:?} }}");
                    prop_assert_eq!(format!("{handle:?}"), expected);
                }
            }
        }
    }

    use super::super::test_support::{
        OTHER_TREE, PRIMARY_TREE, Run, activity_event, distinct_tree, foundation_event, mutant,
        mutant_id, nonblank, report, superseded_event, tree_id,
    };
    use crate::checkout::GitTreeId;
    use crate::mutation::MutantId;
    use crate::{Journal, JournalEvent};
    use proptest::prelude::*;
    use proptest::test_runner::FileFailurePersistence;
    use serde_json::{Value, json};

    /// All mutant counterexamples go to the source watcher's permitted regression file.
    fn config() -> ProptestConfig {
        ProptestConfig {
            cases: 16,
            failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                "proptest-regressions/lib.txt",
            ))),
            ..ProptestConfig::default()
        }
    }

    mod create {
        use super::*;
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn binds_any_canonical_tree_id(tree in any::<GitTreeId>(), blank_name in " {1,16}") {
                use std::{fs, io::ErrorKind};
                let empty=tempfile::tempdir()?;
                let blank_directory=empty.path().join(blank_name);
                fs::create_dir_all(&blank_directory)?;
                prop_assert_eq!(Journal::create(&blank_directory, &tree).unwrap_err().kind(),ErrorKind::InvalidData);
                prop_assert_eq!(fs::read_dir(&blank_directory)?.count(),0);
                fs::remove_dir(&blank_directory)?;
                let run = Run::new(&tree)?;
                let rows = run.rows()?;
                prop_assert_eq!(rows.len(), 1);
                let header = &rows[0];
                prop_assert_eq!(header["working_tree"].as_str(),Some(tree.as_inner().as_str()));
                prop_assert_eq!(header["run"].as_str(),run.dir.path().file_name().and_then(|n| n.to_str()));
                prop_assert_eq!(header["kind"].as_str(),Some("run_started"));
                prop_assert_eq!(header["sequence"].as_u64(),Some(0));
                prop_assert_eq!(header.get("mutant"), Some(&serde_json::Value::Null));
                prop_assert_eq!(header.get("details"), Some(&serde_json::Value::Null));
                prop_assert!(header["unix_millis"].is_u64());
                let original=fs::read(run.dir.path().join("events.jsonl"))?;
                let error=Journal::create(run.dir.path(),&tree).unwrap_err();
                prop_assert_eq!(error.kind(),ErrorKind::AlreadyExists);
                prop_assert_eq!(fs::read(run.dir.path().join("events.jsonl"))?, original);
                prop_assert_eq!(fs::read_dir(run.dir.path())?.count(),1);
                prop_assert_eq!(fs::read_dir(empty.path())?.count(),0);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let permissions=fs::metadata(run.dir.path())?.permissions();
                    fs::set_permissions(run.dir.path(),fs::Permissions::from_mode(0o555))?;
                    let duplicate=Journal::create(run.dir.path(),&tree);
                    fs::set_permissions(run.dir.path(),permissions)?;
                    prop_assert_eq!(duplicate.unwrap_err().kind(),ErrorKind::AlreadyExists);
                }
            }
        }
    }

    mod open {
        use super::*;

        proptest! {
            #![proptest_config(config())]
            #[test]
            fn detects_truncated_and_replaced_headers(prefix in "[a-z]{0,40}") {
                use std::{fs, io::ErrorKind};
                let source = tree_id(PRIMARY_TREE);
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                for bytes in [format!("{prefix}{{"), format!("{prefix}{{\n"), String::new()] {
                    fs::write(run.dir.path().join("events.jsonl"), bytes)?;
                    let err = Journal::open(run.dir.path(), &source).unwrap_err();
                    prop_assert_eq!(err.kind(), ErrorKind::InvalidData);
                }
            }
        }
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn only_admits_an_intact_header(
                tree in any::<GitTreeId>(), detail in any::<i32>(), blank in "[ \t]{1,16}",
            ) {
                use std::io::ErrorKind;
                let other_tree = distinct_tree(&tree);
                let run = Run::new(&tree)?;
                let rows = run.rows()?;
                let reopened = Journal::open(run.dir.path(), &tree)?;
                reopened.record(&activity_event("joined", None, json!(detail)))?;
                let appended = run.rows()?;
                prop_assert_eq!(appended.len(), 2);
                prop_assert_eq!(&appended[1]["sequence"], &json!(1));
                prop_assert_eq!(&appended[1]["mutant"], &Value::Null);
                prop_assert_eq!(&appended[1]["details"],&json!(detail));
                prop_assert_eq!(&appended[1]["kind"],"joined");
                prop_assert_eq!(&appended[1]["working_tree"], &rows[0]["working_tree"]);
                prop_assert_eq!(&appended[1]["run"], &rows[0]["run"]);
                for (field, value) in [
                    ("extra_field",json!(detail)),
                    ("working_tree", json!("")), ("kind", json!("joined")), ("details", json!(detail)),
                    ("working_tree", json!(blank)),
                    ("working_tree", json!("not-a-tree-id")),
                    ("working_tree", json!(other_tree)),
                    ("mutant", json!(tree.as_inner())), ("run", json!(format!("{}_other", rows[0]["run"]))), ("sequence", json!(1)),
                ] {
                    let mut headers = rows.clone();
                    headers[0][field] = value;
                    run.overwrite(&headers,"\n")?;
                    prop_assert_eq!(
                        Journal::open(run.dir.path(), &tree).unwrap_err().kind(),
                        ErrorKind::InvalidData
                    );
                }
                run.overwrite(&rows,"")?;
                prop_assert_eq!(
                        Journal::open(run.dir.path(), &tree).unwrap_err().kind(),
                        ErrorKind::InvalidData
                    );
            }
        }
    }

    mod record {
        use super::*;

        proptest! {
            #![proptest_config(config())]
            #[test]
            fn only_accepts_matching_published_suite_labels(
                unit in any::<bool>(), property in any::<bool>(), corrupt in any::<bool>(), publish_unit in any::<bool>()
            ) {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let name = |kill| if kill { "killed" } else { "survived" };
                let mut row = json!({"id":"M","detail":"observed","evidence":{"suites":[name(unit),name(property)]}});
                row["outcome"] = json!("suites");
                let (key, kill) = if publish_unit { ("unit", unit) } else { ("property", property) };
                row[key] = json!(name(kill ^ corrupt));
                let mid = mutant_id("M");
                prop_assert_eq!(
                    run.log
                        .record(&JournalEvent::MutantVerdict {
                            details: row,
                            mutant: mid,
                        })
                        .is_ok(),
                    !corrupt
                );
            }

            #[test]
            fn preserves_each_suite_role_on_the_wire(unit_killed in any::<bool>(), property_killed in any::<bool>()) {
                use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};

                let (unit, unit_wire) = if unit_killed {
                    (UnitOutcome::Killed, "killed")
                } else {
                    (UnitOutcome::Survived, "survived")
                };
                let (property, property_wire) = if property_killed {
                    (PropertyOutcome::Killed, "killed")
                } else {
                    (PropertyOutcome::Survived, "survived")
                };
                let expected = json!({"suites": [unit_wire, property_wire]});
                let evidence = CheckEvidence::Suites(unit, property);
                prop_assert_eq!(&serde_json::to_value(evidence)?, &expected);
                prop_assert_eq!(serde_json::from_value::<CheckEvidence>(expected.clone())?, evidence);
                let closed = unit_killed && property_killed;
                let proposed = mutant("M", expected.clone(), closed);
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let mid = mutant_id("M");
                run.log.record(&JournalEvent::MutantVerdict {
                    details: proposed,
                    mutant: mid,
                })?;
                let rows = run.rows()?;
                let receipt = rows.last().unwrap();
                prop_assert_eq!(&receipt["kind"], "mutant_verdict");
                prop_assert_eq!(&receipt["details"]["evidence"], &expected);
            }
        }

        proptest! {
            #![proptest_config(config())]
            #[test]
            fn records_run_scoped_evidence_and_text_witnesses(
                names in prop::collection::vec("[A-Za-z][A-Za-z0-9 ]{0,12}", 1..5),
                reason in "[A-Za-z].{0,32}",
            ) {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let checks = json!(names);
                let diagnostic = json!(reason);
                let mid = mutant_id("M");
                let mut check_iter = names.iter().map(|name| nonblank(name));
                let foundation = JournalEvent::FoundationPassed {
                    first: check_iter.next().unwrap(),
                    rest: check_iter.collect(),
                };
                for (kind, event, expected_details) in [
                    ("foundation_passed", foundation, &checks),
                    ("source_superseded", superseded_event(&reason), &diagnostic),
                ] {
                    run.log.record(&event)?;
                    let before = run.rows()?;
                    prop_assert_eq!(&before.last().unwrap()["details"], expected_details);
                    prop_assert_eq!(&before.last().unwrap()["kind"], kind);
                    prop_assert_eq!(&before.last().unwrap()["mutant"], &Value::Null);
                }
                let mut proof = mutant("M", json!("proof"), true);
                proof["detail"] = diagnostic;
                run.log.record(&JournalEvent::MutantVerdict {
                    details: proof.clone(),
                    mutant: mid,
                })?;
                let recorded = run.rows()?;
                prop_assert_eq!(&recorded.last().unwrap()["details"], &proof);
            }
        }

        proptest! {
            #![proptest_config(config())]
            #[test]
            fn preserves_each_compiler_diagnostic_in_a_structural_verdict(
                id in any::<MutantId>(), codes in prop::collection::vec(any::<u16>(), 1..5),
            ) {
                use std::io::ErrorKind;
                let id_str = id.as_inner().as_str();
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let diagnostics = codes
                    .iter()
                    .map(|code| json!({"code": format!("E{code:04}"), "spans": []}))
                    .collect::<Vec<_>>();
                let mut row = mutant(id_str, json!("structure"), true);
                let positive = Run::new(&tree_id(PRIMARY_TREE))?;
                let mut proof = mutant(id_str, json!("proof"), true);
                proof["detail"] = json!({"verus": &codes});
                for claim in [json!(false), json!(null), json!(codes)] {
                    proof["closed"] = claim;
                    prop_assert_eq!(
                        positive
                            .log
                            .record(&JournalEvent::MutantVerdict {
                                details: proof.clone(),
                                mutant: id.clone(),
                            })
                            .unwrap_err()
                            .kind(),
                        ErrorKind::InvalidData
                    );
                }
                proof["closed"] = json!(true);
                positive.attest(&proof)?;
                let verified = report(&tree_id(PRIMARY_TREE), "passed", json!([proof]));
                positive.log.finish(&verified)?;
                prop_assert_eq!(Journal::replay(positive.dir.path())?, Some(verified));
                for invalid in [json!([]), json!([{}]), json!([id_str])] {
                    row["detail"] = invalid;
                    prop_assert_eq!(
                        run.log
                            .record(&JournalEvent::MutantVerdict {
                                details: row.clone(),
                                mutant: id.clone(),
                            })
                            .unwrap_err()
                            .kind(),
                        ErrorKind::InvalidData
                    );
                }
                let mut malformed = diagnostics.clone();
                malformed.push(Value::Null);
                row["detail"] = json!(malformed);
                prop_assert_eq!(
                    run.log
                        .record(&JournalEvent::MutantVerdict {
                            details: row.clone(),
                            mutant: id.clone(),
                        })
                        .unwrap_err()
                        .kind(),
                    ErrorKind::InvalidData
                );
                row["detail"] = json!(diagnostics);
                row["evidence"] = json!("open");
                prop_assert_eq!(
                    run.log
                        .record(&JournalEvent::MutantVerdict {
                            details: row.clone(),
                            mutant: id,
                        })
                        .unwrap_err()
                        .kind(),
                    ErrorKind::InvalidData
                );
                row["evidence"] = json!("structure");
                run.attest(&row)?;
                let terminal = report(&tree_id(PRIMARY_TREE), "passed", json!([row]));
                run.log.finish(&terminal)?;
                prop_assert_eq!(Journal::replay(run.dir.path())?, Some(terminal));
            }
        }
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn detects_corruption_at_each_run_boundary(bytes in usize::MIN..1026, ordinal in any::<u64>(), id in any::<MutantId>(), text in ".{1,32}", flag in any::<bool>()) {
                use std::io::ErrorKind;
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let payload = if flag {
                    json!({"detail": text})
                } else {
                    json!([null, flag, bytes])
                };
                run.log
                    .record(&activity_event("run_finishes", Some(&id), payload.clone()))?;
                run.log
                    .record(&activity_event("unchanged", None, json!("x".repeat(bytes))))?;
                let records = run.rows()?;
                prop_assert_eq!(&records[1]["details"], &payload);
                prop_assert_eq!(&records[1]["mutant"], &json!(&id));
                let mut cases = vec![
                    vec![records[1].clone()],
                    vec![records[0].clone(), records[0].clone()],
                ];
                for (index, key, value) in [
                    (0, "kind", json!("")),
                    (0, "sequence", json!(1)),
                    (1, "run", json!("alien")),
                    (1, "kind", json!("run_finished")),
                    (1, "kind", json!("mutant_result")),
                    (2, "sequence", json!(u64::MAX)),
                    (1, "sequence", json!(u64::MAX)),
                    (2, "sequence", json!(0)),
                ] {
                    let mut wrong = records.clone();
                    wrong[index][key] = value;
                    cases.push(wrong);
                }
                let mut missing = records.clone();
                missing
                    .last_mut()
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .remove("mutant");
                cases.push(missing);
                if ordinal != 2 {
                    let mut wrong = records;
                    wrong[2]["sequence"] = json!(ordinal);
                    cases.push(wrong);
                }
                for damaged in cases {
                    run.overwrite(&damaged, "\n")?;
                    let error = run
                        .log
                        .record(&activity_event("next", None, Value::Null))
                        .unwrap_err();
                    prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                    prop_assert_eq!(run.rows()?, damaged);
                }
            }
        }
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn refuses_invalid_activity_without_appending(
                name in "[a-z]{1,40}", payload in any::<u64>(),
            ) {
                use std::io::ErrorKind;
                let activity = format!("activity.{name}");
                let mid = mutant_id(&name);
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let header = run.rows()?;
                for blank in ["", " ", "\t"] {
                    let raw = json!({"id": &name, "detail": blank, "evidence": "proof"});
                    prop_assert_eq!(
                        run.log
                            .record(&JournalEvent::MutantVerdict {
                                details: raw,
                                mutant: mid.clone(),
                            })
                            .unwrap_err()
                            .kind(),
                        ErrorKind::InvalidData
                    );
                }
                for malformed in [json!(null), json!(payload), json!({}), json!([])] {
                    let raw = json!({"id": &name, "detail": malformed, "evidence": "proof"});
                    prop_assert_eq!(
                        run.log
                            .record(&JournalEvent::MutantVerdict {
                                details: raw,
                                mutant: mid.clone(),
                            })
                            .unwrap_err()
                            .kind(),
                        ErrorKind::InvalidData
                    );
                }
                prop_assert_eq!(&run.rows()?, &header);
                run.log
                    .record(&activity_event(&activity, None, json!(payload)))?;
                let activities = run.rows()?;
                for (source, key, invalid) in [
                    (&header, "kind", json!(&name)),
                    (&header, "mutant", json!(&name)),
                    (&header, "details", json!(payload)),
                    (&activities, "kind", json!("run_started")),
                    (&activities, "kind", json!("")),
                    (&activities, "mutant", json!("")),
                    (&activities, "mutant", json!(" ")),
                ] {
                    let mut altered = source.clone();
                    altered.last_mut().unwrap()[key] = invalid;
                    run.overwrite(&altered, "\n")?;
                    prop_assert!(
                        run.log
                            .record(&activity_event(&activity, None, json!(payload)))
                            .is_err()
                    );
                    prop_assert_eq!(run.rows()?, altered);
                }
            }
        }
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn arbitrary_payloads_preserve_order_and_run_identity(payloads in prop::collection::vec(".{0,32}", 1..8)) {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let id = mutant_id("id");
                for text in &payloads {
                    run.log.record(&activity_event(
                        "check",
                        Some(&id),
                        json!(text.repeat(32)),
                    ))?;
                }
                let rows = run.rows()?;
                prop_assert_eq!(rows.len(), payloads.len() + 1);
                for (index, (row, text)) in rows.iter().skip(1).zip(&payloads).enumerate() {
                    prop_assert_eq!(row["sequence"].as_u64(), u64::try_from(index + 1).ok());
                    prop_assert_eq!(&row["details"], &json!(text.repeat(32)));
                    prop_assert_eq!(&row["mutant"], "id");
                }
                let other_tree = tree_id(OTHER_TREE);
                for (key, new) in [
                    ("working_tree", "other"),
                    ("working_tree", other_tree.as_inner().as_str()),
                    ("run", "other"),
                    ("kind", "mutant_result"),
                    ("kind", "run_finished"),
                ] {
                    let mut changed = rows.clone();
                    changed.last_mut().unwrap()[key] = json!(new);
                    run.overwrite(&changed, "\n")?;
                    prop_assert!(
                        run.log
                            .record(&activity_event("extra", None, Value::Null))
                            .is_err()
                    );
                }
                run.overwrite(&rows, "")?;
                prop_assert!(
                    run.log
                        .record(&activity_event("extra", None, Value::Null))
                        .is_err()
                );
            }
        }
    }

    mod finish {
        use super::*;

        proptest! {
            #![proptest_config(config())]
            #[test]
            fn partial_reports_publish_exact_foundation_evidence_or_withdraw_every_claim(name in "[a-z]{1,12}", diagnostic in "[A-Z]{1,12}", publish in any::<bool>()) {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let oracle = mutant("M", json!("proof"), true);
                run.attest(&oracle)?;
                let checks=json!([name]);
                run.log.record(&foundation_event(&[&name]))?;
                let mut result = report(&tree_id(PRIMARY_TREE),"incomplete",json!([]));
                result["error"] = json!(diagnostic);
                result["foundation_checks"] = json!([format!("{name}! ")]);
                prop_assert!(run.log.finish(&result).is_err());
                result["foundation_checks"] = json!([]);
                result["mutants"] = json!([oracle]);
                prop_assert!(run.log.finish(&result).is_err());
                if publish {
                    result["foundation_checks"] = checks;
                } else {
                    result["mutants"] = json!([]);
                }
                run.log.finish(&result)?;
                prop_assert_eq!(Journal::replay(run.dir.path())?,Some(result));
            }

            #[test]
            fn rejects_diagnostics_on_completed_statuses(
                diagnostic in "[A-Za-z][A-Za-z0-9 ]{0,24}",
                killed in any::<bool>(),
            ) {
                use std::io::ErrorKind;
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let row = mutant("M", if killed { json!("proof") } else { json!("open") }, killed);
                run.attest(&row)?;
                let mut completed = report(&tree_id(PRIMARY_TREE), if killed { "passed" } else { "survived" }, json!([row]));
                completed["error"] = json!(&diagnostic);
                let err = run.log.finish(&completed).unwrap_err();
                prop_assert_eq!(err.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(
                    err.to_string(),
                    "reported status disagrees with the presence of a diagnostic"
                );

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
                failed["error"] = json!(&diagnostic);
                let failed_err = failed_run.log.finish(&failed).unwrap_err();
                prop_assert_eq!(failed_err.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(
                    failed_err.to_string(),
                    "reported status disagrees with the presence of a diagnostic"
                );

                let superseded_run = Run::new(&tree_id(PRIMARY_TREE))?;
                superseded_run.log.record(&superseded_event(&diagnostic))?;
                let superseded_err = superseded_run
                    .log
                    .finish(&report(&tree_id(PRIMARY_TREE), "superseded", json!([])))
                    .unwrap_err();
                prop_assert_eq!(superseded_err.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(
                    superseded_err.to_string(),
                    "reported status disagrees with the presence of a diagnostic"
                );
            }

            #[test]
            fn rejects_overlapping_mutant_and_zero_mutant_function_ownership(
                tree in any::<GitTreeId>(),
                file in "src/[a-z]{1,6}\\.rs",
                func in "pkg::[a-z]{1,6}",
            ) {
                use std::io::ErrorKind;
                let run = Run::new(&tree)?;
                let mut row = mutant("M", json!("proof"), true);
                row["file"] = json!(&file);
                row["function"] = json!(&func);
                run.attest(&row)?;
                let mut overlapping = report(&tree, "passed", json!([row]));
                overlapping["zero_mutant_functions"] = json!([{
                    "file": &file,
                    "function": &func,
                    "reason": "no viable mutation sites",
                }]);
                let err = run.log.finish(&overlapping).unwrap_err();
                prop_assert_eq!(err.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(
                    err.to_string(),
                    "function cannot appear in both mutants and zero_mutant_functions"
                );

                let aliased_path = file.replacen("src/", "src/./", 1);
                let mut aliased_zero = report(&tree, "passed", json!([row]));
                aliased_zero["zero_mutant_functions"] = json!([{
                    "file": &aliased_path,
                    "function": &func,
                    "reason": "no viable mutation sites",
                }]);
                prop_assert_eq!(
                    run.log.finish(&aliased_zero).unwrap_err().kind(),
                    ErrorKind::InvalidData
                );

                let aliased_run = Run::new(&tree)?;
                let mut aliased_row = mutant("M", json!("proof"), true);
                aliased_row["file"] = json!(&aliased_path);
                aliased_row["function"] = json!(&func);
                aliased_run.attest(&aliased_row)?;
                let mut aliased_mutant = report(&tree, "passed", json!([aliased_row]));
                aliased_mutant["zero_mutant_functions"] = json!([{
                    "file": &file,
                    "function": &func,
                    "reason": "no viable mutation sites",
                }]);
                prop_assert_eq!(
                    aliased_run.log.finish(&aliased_mutant).unwrap_err().kind(),
                    ErrorKind::InvalidData
                );

                let empty_zero_run = Run::new(&tree)?;
                let mut empty_zero = report(&tree, "passed", json!([]));
                empty_zero["zero_mutant_functions"] = json!([]);
                prop_assert_eq!(
                    empty_zero_run.log.finish(&empty_zero).unwrap_err().kind(),
                    ErrorKind::InvalidData
                );
                let mut blank_zero = report(&tree, "passed", json!([]));
                blank_zero["zero_mutant_functions"] = json!([{
                    "file": " ",
                    "function": &func,
                    "reason": "no viable mutation sites",
                }]);
                prop_assert_eq!(
                    empty_zero_run.log.finish(&blank_zero).unwrap_err().kind(),
                    ErrorKind::InvalidData
                );
                let blank_mutant_run = Run::new(&tree)?;
                let mut blank_mutant_row = mutant("M", json!("proof"), true);
                blank_mutant_row["file"] = json!(" ");
                blank_mutant_row["function"] = json!(&func);
                blank_mutant_run.attest(&blank_mutant_row)?;
                let mut blank_mutant = report(&tree, "passed", json!([blank_mutant_row]));
                blank_mutant["zero_mutant_functions"] = json!([{
                    "file": &file,
                    "function": format!("{func}_other"),
                    "reason": "no viable mutation sites",
                }]);
                prop_assert_eq!(
                    blank_mutant_run
                        .log
                        .finish(&blank_mutant)
                        .unwrap_err()
                        .kind(),
                    ErrorKind::InvalidData
                );
                let mut only_zero = report(&tree, "passed", json!([]));
                only_zero["zero_mutant_functions"] = json!([{
                    "file": &file,
                    "function": &func,
                    "reason": "no viable mutation sites",
                }]);
                empty_zero_run.log.finish(&only_zero)?;
                prop_assert_eq!(Journal::replay(empty_zero_run.dir.path())?, Some(only_zero));
                let mut tampered = empty_zero_run.rows()?;
                tampered
                    .last_mut()
                    .unwrap()["details"]["zero_mutant_functions"][0]["file"] = json!(" ");
                empty_zero_run.overwrite(&tampered, "\n")?;
                prop_assert_eq!(
                    Journal::replay(empty_zero_run.dir.path())
                        .unwrap_err()
                        .kind(),
                    ErrorKind::InvalidData
                );

                let other = format!("{func}_other");
                let other_file = file.replacen(".rs", "_other.rs", 1);
                let mut disjoint = report(&tree, "passed", json!([row]));
                disjoint["zero_mutant_functions"] = json!([
                    {
                        "file": &file,
                        "function": &other,
                        "reason": "no viable mutation sites",
                    },
                    {
                        "file": &other_file,
                        "function": &func,
                        "reason": "no viable mutation sites",
                    },
                ]);
                run.log.finish(&disjoint)?;
                prop_assert_eq!(Journal::replay(run.dir.path())?, Some(disjoint));
            }

            #[test]
            fn preserves_duplicate_id_precedence_and_rejects_inconsistent_closure_for_generated_ids(
                id in "[a-z][a-z0-9-]{0,8}",
                closed in any::<bool>(),
            ) {
                use std::io::ErrorKind;

                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let valid = mutant(&id, json!("proof"), true);
                run.attest(&valid)?;

                let mut inconsistent_dup = valid.clone();
                inconsistent_dup["closed"] = json!(false);
                let dup_report = report(&tree_id(PRIMARY_TREE), "passed", json!([valid, inconsistent_dup]));
                let dup_err = run.log.finish(&dup_report).unwrap_err();
                prop_assert_eq!(dup_err.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(
                    dup_err.to_string(),
                    "missing or duplicated mutation identity"
                );

                let single_run = Run::new(&tree_id(PRIMARY_TREE))?;
                let attested = mutant(&id, json!(if closed { "proof" } else { "open" }), closed);
                single_run.attest(&attested)?;
                let mut flipped = attested;
                flipped["closed"] = json!(!closed);
                let status = if closed { "passed" } else { "survived" };
                let bad_report = report(&tree_id(PRIMARY_TREE), status, json!([flipped]));
                let closure_err = single_run.log.finish(&bad_report).unwrap_err();
                prop_assert_eq!(closure_err.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(
                    closure_err.to_string(),
                    "mutation closure disagrees with its evidence"
                );
            }

            #[test]
            fn completed_selections_preserve_git_reference_bytes(padding in "[ \t]{0,4}", legal in prop_oneof![Just(""),Just("\u{a0}"),Just("\u{2003}"),Just("ref")], killed in any::<bool>()) {
                use std::io::ErrorKind;
                let run=Run::new(&tree_id(PRIMARY_TREE))?;
                let row=mutant("M",if killed {json!("proof")} else {json!("open")},killed);
                run.attest(&row)?;
                let mut value=report(&tree_id(PRIMARY_TREE),if killed {"passed"} else {"survived"},json!([row]));
                let mut malformed=value.clone();
                malformed["error"]=json!(&padding);
                prop_assert_eq!(run.log.finish(&malformed).unwrap_err().kind(),ErrorKind::InvalidData);
                value["selection"]=json!(format!("{padding}{legal}"));
                let valid=!legal.is_empty();
                prop_assert_eq!(run.log.finish(&value).is_ok(),valid);
                prop_assert_eq!(Journal::replay(run.dir.path())?,valid.then_some(value));
            }

            #[test]
            fn checks_each_optional_label_against_the_attested_evidence(unit in any::<bool>(), property in any::<bool>()) {
                let name = |kill| if kill { "killed" } else { "survived" };
                let status = if unit && property { "passed" } else { "survived" };
                let base = mutant("M",json!({"suites":[name(unit),name(property)]}),unit && property);
                for (key, actual, other) in [("unit",name(unit),name(!unit)),("property",name(property),name(!property)),("outcome","suites","structure")] {
                    let run = Run::new(&tree_id(PRIMARY_TREE))?;
                    run.attest(&base)?;
                    let mut row=base.clone();
                    row[key]=json!(other);
                    prop_assert!(run.log.finish(&report(&tree_id(PRIMARY_TREE),status,json!([row]))).is_err());
                    row[key]=json!(actual);
                    let valid=report(&tree_id(PRIMARY_TREE),status,json!([row]));
                    run.log.finish(&valid)?;
                    prop_assert_eq!(Journal::replay(run.dir.path())?,Some(valid));
                }
            }

            #[test]
            fn publishes_the_observed_suite_results(unit_killed in any::<bool>(), property_killed in any::<bool>()) {
                let unit = if unit_killed { "killed" } else { "survived" };
                let property = if property_killed { "killed" } else { "survived" };
                let expected = json!({"suites": [unit, property]});
                let closed = unit_killed && property_killed;
                let proposed = mutant("M", expected, closed);
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let other = mutant("another", json!("proof"), true);
                run.attest(&other)?;
                run.attest(&proposed)?;
                let terminal = report(&tree_id(PRIMARY_TREE), if closed { "passed" } else { "survived" }, json!([proposed, other]));
                run.log.finish(&terminal)?;
                let rows = run.rows()?;
                let projected: Vec<_> = rows.iter()
                    .filter(|row| row["kind"] == "mutant_result")
                    .map(|row| &row["details"])
                    .collect();
                prop_assert_eq!(projected, [&proposed, &other]);
                let summary = rows.last().unwrap();
                prop_assert_eq!(&summary["kind"], "run_finished");
                prop_assert_eq!(summary.get("mutant"), Some(&Value::Null));
                prop_assert_eq!(summary["details"].get("mutants"), None);
            }
        }

        proptest! {
            #![proptest_config(config())]
            #[test]
            fn validates_foundation_names_and_mutant_ids_before_io(name in "[a-z]{1,32}", n in any::<i32>()) {
                use std::{fs,io::ErrorKind};
                let run=Run::new(&tree_id(PRIMARY_TREE))?;
                fs::remove_file(run.dir.path().join("events.jsonl"))?;
                let mut terminal=report(&tree_id(PRIMARY_TREE),"incomplete",json!([]));
                let row=mutant(&name,json!("proof"),true);
                terminal["mutants"]=json!([mutant(&" ".repeat(name.len()),json!("proof"),true)]);
                prop_assert_eq!(run.log.finish(&terminal).unwrap_err().kind(),ErrorKind::InvalidData);
                terminal["mutants"]=json!([row,row]);
                let error=run.log.finish(&terminal).unwrap_err();
                prop_assert_eq!(error.kind(),ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(),"missing or duplicated mutation identity");
                terminal["mutants"]=json!([]);
                for invalid in [json!([&name,n]),json!([" ",&name]),json!([null])] {
                    terminal["foundation_checks"]=invalid;
                    prop_assert_eq!(run.log.finish(&terminal).unwrap_err().kind(),ErrorKind::InvalidData);
                }
                terminal["foundation_checks"]=json!([&name]);
                prop_assert_eq!(run.log.finish(&terminal).unwrap_err().kind(),ErrorKind::NotFound);
            }
        }
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn binds_run_and_oracle_receipts_to_their_precise_scope(
                id in "[a-z]{1,32}", number in any::<i64>(), flag in any::<bool>(),
            ) {
                let mid = mutant_id(&id);
                let checks = json!([&id]);
                for invalid in [json!([null]),json!([number]),json!([flag]),json!([" "]),json!([])] {
                    let run = Run::new(&tree_id(PRIMARY_TREE))?;
                    let mut proposed = report(&tree_id(PRIMARY_TREE),"passed",json!([]));
                    proposed["foundation_checks"]=invalid.clone();
                    run.inject_raw("foundation_passed", None, &invalid)?;
                    let previous = run.rows()?;
                    prop_assert!(run.log.finish(&proposed).is_err());
                    prop_assert_eq!(run.rows()?, previous);
                    run.log.record(&superseded_event(&id))?;
                    let mut aborted = report(&tree_id(PRIMARY_TREE), "superseded", json!([]));
                    aborted["error"] = json!(&id);
                    prop_assert!(run.log.finish(&aborted).is_err());
                }
                for duplicate in [true, false] {
                    let run = Run::new(&tree_id(PRIMARY_TREE))?;
                    let scope = (!duplicate).then_some(&mid);
                    if duplicate {
                        run.log.record(&foundation_event(&[&id]))?;
                        run.log.record(&foundation_event(&[&id]))?;
                    } else {
                        run.inject_raw("foundation_passed", scope, &checks)?;
                    }
                    let mut proposed = report(&tree_id(PRIMARY_TREE), "passed", json!([]));
                    proposed["foundation_checks"] = checks.clone();
                    prop_assert!(run.log.finish(&proposed).is_err());
                }
                let revised = Run::new(&tree_id(PRIMARY_TREE))?;
                let mut superseded = report(&tree_id(PRIMARY_TREE), "superseded", json!([]));
                superseded["error"] = json!(&id);
                prop_assert!(revised.log.finish(&superseded).is_err());
                revised.log.record(&foundation_event(&[&id]))?;
                revised.log.record(&superseded_event(&id))?;
                let mut stale = superseded.clone();
                stale["foundation_checks"] = checks;
                prop_assert!(revised.log.finish(&stale).is_err());
                for conflicting in [json!(number), json!(format!("{id}: {number}"))] {
                    let mut changed = superseded.clone();
                    changed["error"] = conflicting;
                    prop_assert!(revised.log.finish(&changed).is_err());
                }
                prop_assert!(
                    revised
                        .log
                        .finish(&report(&tree_id(PRIMARY_TREE), "incomplete", json!([])))
                        .is_err()
                );
                revised.log.finish(&superseded)?;
                prop_assert_eq!(Journal::replay(revised.dir.path())?, Some(superseded));
                let observed = Run::new(&tree_id(PRIMARY_TREE))?;
                let result = mutant(&id, json!("proof"), true);
                for key in ["evidence", "detail"] {
                    let missing = Run::new(&tree_id(PRIMARY_TREE))?;
                    let mut raw = result.clone();
                    raw.as_object_mut().unwrap().remove(key);
                    missing.log.record(&JournalEvent::Restored {
                        details: Value::Null,
                        mutant: mid.clone(),
                    })?;
                    missing.inject_raw("mutant_verdict", Some(&mid), &raw)?;
                    prop_assert!(
                        missing
                            .log
                            .finish(&report(&tree_id(PRIMARY_TREE), "passed", json!([result])))
                            .is_err()
                    );
                }
                let mut raw = result.clone();
                raw["extra"] = json!(number);
                observed.attest(&raw)?;
                prop_assert!(
                    observed
                        .log
                        .finish(&report(&tree_id(PRIMARY_TREE), "passed", json!([result])))
                        .is_err()
                );
                let twice = Run::new(&tree_id(PRIMARY_TREE))?;
                twice.attest(&result)?;
                twice.log.record(&JournalEvent::Restored {
                    details: Value::Null,
                    mutant: mid,
                })?;
                prop_assert!(twice.log.finish(&report(&tree_id(PRIMARY_TREE),"incomplete",json!([result]))).is_err());
            }
        }

        proptest! {
            #![proptest_config(config())]
            #[test]
            fn refuses_interior_projection_and_concatenated_records(id in "[a-z]{1,32}", detail in any::<i64>()) {
                use std::{fs,io::ErrorKind};
                let mid = mutant_id(&id);
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                let proof = mutant(&id, json!("proof"), true);
                run.attest(&proof)?;
                run.log
                    .record(&activity_event("operation", Some(&mid), proof.clone()))?;
                run.log
                    .record(&activity_event("last", None, json!(detail)))?;
                let proposal = report(&tree_id(PRIMARY_TREE), "passed", json!([proof]));
                let rows = run.rows()?;
                for (kind, scope, message) in [
                    ("mutant_result",json!(&id),"unexpected or mismatched projected mutant"),
                    ("mutant_result",Value::Null,"result missing mutant ID"),
                    ("run_finished",Value::Null,"unexpected terminal event"),
                ] {
                    let mut projected = rows.clone();
                    projected[1]["kind"] = json!(kind);
                    projected[1]["mutant"] = scope;
                    run.overwrite(&projected, "\n")?;
                    let error = run.log.finish(&proposal).unwrap_err();
                    prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                    prop_assert_eq!(error.to_string(), message);
                    prop_assert_eq!(run.rows()?, projected);
                }
                let combined = format!("{}{}\n{}\n{}\n{}\n",rows[0],rows[1],rows[2],rows[3],rows[4]);
                let path = run.dir.path().join("events.jsonl");
                fs::write(&path,&combined)?;
                prop_assert!(run.log.finish(&proposal).is_err());
                prop_assert_eq!(fs::read_to_string(path)?, combined);
            }
        }
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn checked_status_agrees_with_every_mutant(id in "[a-z]{1,12}", prefix in any::<bool>()) {
                use std::io::ErrorKind;
                let shape=Run::new(&tree_id(PRIMARY_TREE))?;
                let mut proposal=report(&tree_id(PRIMARY_TREE),"incomplete",json!([]));
                for key in ["selection","mutants","foundation_checks","status","working_tree"] {
                    let mut damaged=proposal.clone();
                    damaged[key]=json!(prefix);
                    prop_assert_eq!(shape.log.finish(&damaged).unwrap_err().kind(),ErrorKind::InvalidData);
                }
                proposal["tool_metadata"]=json!({"context":&id,"sample":prefix});
                shape.log.finish(&proposal)?;
                prop_assert_eq!(Journal::replay(shape.dir.path())?,Some(proposal));
                let proof = mutant(&id,json!("proof"),true);
                let reported = report(&tree_id(PRIMARY_TREE),"passed",json!([proof]));
                let foreign = Run::new(&tree_id(PRIMARY_TREE))?;
                foreign
                    .log
                    .record(&activity_event("activity", None, Value::Null))?;
                foreign.attest(&proof)?;
                let mut altered = foreign.rows()?;
                altered[1]["run"] = json!(id);
                foreign.overwrite(&altered, "\n")?;
                prop_assert!(foreign.log.finish(&reported).is_err());

                let sealed = Run::new(&tree_id(PRIMARY_TREE))?;
                let mut superseded = report(&tree_id(PRIMARY_TREE), "superseded", json!([]));
                superseded["error"] = json!("superseded: changed source");
                sealed
                    .log
                    .record(&superseded_event("superseded: changed source"))?;
                sealed.log.finish(&superseded)?;
                let mut rows = sealed.rows()?;
                let mut appended = rows[0].clone();
                appended["kind"] = json!("other");
                appended["sequence"] = json!(rows.len());
                rows.push(appended);
                sealed.overwrite(&rows, "\n")?;
                prop_assert!(sealed.log.finish(&superseded).is_err());

                let foundation = Run::new(&tree_id(PRIMARY_TREE))?;
                let mut foundation_report = report(&tree_id(PRIMARY_TREE), "passed", json!([]));
                foundation_report["foundation_checks"] = json!([id]);
                prop_assert!(foundation.log.finish(&foundation_report).is_err());
                foundation.log.record(&foundation_event(&[&id]))?;
                foundation.log.finish(&foundation_report)?;
                let mid = mutant_id(&id);
                let other_id = mutant_id("other-id");
                for (restore, label, right_detail) in
                    [(false, true, true), (true, false, true), (true, true, false)]
                {
                    let trial = Run::new(&tree_id(PRIMARY_TREE))?;
                    let mut observed = proof.clone();
                    if restore {
                        trial.log.record(&JournalEvent::Restored {
                            details: Value::Null,
                            mutant: mid.clone(),
                        })?;
                    }
                    if !label {
                        observed["id"] = json!("other-id");
                    }
                    if !right_detail {
                        observed["detail"] = json!("other-detail");
                    }
                    if label {
                        trial.log.record(&JournalEvent::MutantVerdict {
                            details: observed,
                            mutant: mid.clone(),
                        })?;
                    } else {
                        trial.inject_raw("mutant_verdict", Some(&mid), &observed)?;
                    }
                    prop_assert!(trial.log.finish(&reported).is_err());
                }
                for completed_verdict in [false, true] {
                    let trial = Run::new(&tree_id(PRIMARY_TREE))?;
                    trial.attest(&proof)?;
                    if completed_verdict {
                        trial.attest(&mutant("other-id", json!("proof"), true))?;
                    } else {
                        trial.log.record(&JournalEvent::Restored {
                            details: Value::Null,
                            mutant: other_id.clone(),
                        })?;
                    }
                    prop_assert!(trial.log.finish(&reported).is_err());
                    let mut partial = report(&tree_id(PRIMARY_TREE),"incomplete",json!([proof]));
                    if completed_verdict {
                        prop_assert!(trial.log.finish(&partial).is_err());
                        partial["error"] = json!("restoration audit failed");
                    }
                    trial.log.finish(&partial)?;
                    let partial_records = trial.rows()?; prop_assert_eq!(&partial_records.last().unwrap()["details"]["status"], "incomplete");
                }
                for (unit,property) in [(false,false),(false,true),(true,false),(true,true)] {
                    let killed = unit && property;
                    let label = |caught| if caught { "killed" } else { "survived" };
                    let evidence = json!({"suites":[label(unit),label(property)]});
                    let result = mutant(&id,evidence.clone(),killed);
                    let run = Run::new(&tree_id(PRIMARY_TREE))?;
                    for invalid in [
                        report(&tree_id(PRIMARY_TREE),if killed {"survived"} else {"passed"},json!([result])),
                        report(&tree_id(OTHER_TREE),"incomplete",json!([])),
                        report(&tree_id(PRIMARY_TREE),"incomplete",json!([mutant(&id,evidence.clone(),!killed)])),
                        report(&tree_id(PRIMARY_TREE),"incomplete",json!([result,result])),
                        report(&tree_id(PRIMARY_TREE),"incomplete",json!([mutant("",evidence,killed)])),
                        report(&tree_id(PRIMARY_TREE),"passed",json!([])),
                    ] { prop_assert!(run.log.finish(&invalid).is_err()); }
                    let mut entries = vec![result];
                    if prefix { entries.insert(0,mutant("other-id",json!("structure"),true)); }
                    for observation in &entries { run.attest(observation)?; }
                    let accepted = report(&tree_id(PRIMARY_TREE),if killed {"passed"} else {"survived"},json!(entries));
                    run.log.finish(&accepted)?;
                    let finished_records = run.rows()?; prop_assert_eq!(&finished_records.last().unwrap()["details"]["status"], &accepted["status"]);
                }
            }
        }
    }

    mod replay {
        use super::*;

        proptest! {
            #![proptest_config(config())]
            #[test]
            fn replays_legacy_wire_journals_for_any_tree_and_mutant(
                tree in any::<GitTreeId>(),
                id in any::<MutantId>(),
                witness in "[A-Za-z][A-Za-z0-9 ]{0,16}",
            ) {
                use std::fs;
                use std::io::ErrorKind;
                let dir = tempfile::tempdir()?;
                let run_dir = dir.path().join("run-legacy");
                fs::create_dir_all(&run_dir)?;
                let verdict = json!({
                    "id": id.as_inner(),
                    "evidence": "proof",
                    "closed": true,
                    "detail": witness,
                });
                let base: u64 = 1_700_000_000_000;
                let lines = [
                    json!({"sequence":0,"unix_millis":base,"run":"run-legacy","working_tree":&tree,"kind":"run_started","mutant":null,"details":null}),
                    json!({"sequence":1,"unix_millis":base + 1,"run":"run-legacy","working_tree":&tree,"kind":"restored","mutant":&id,"details":{"path":"src/lib.rs"}}),
                    json!({"sequence":2,"unix_millis":base + 2,"run":"run-legacy","working_tree":&tree,"kind":"mutant_verdict","mutant":&id,"details":&verdict}),
                    json!({"sequence":3,"unix_millis":base + 3,"run":"run-legacy","working_tree":&tree,"kind":"mutant_result","mutant":&id,"details":&verdict}),
                    json!({"sequence":4,"unix_millis":base + 4,"run":"run-legacy","working_tree":&tree,"kind":"run_finished","mutant":null,"details":{"working_tree":&tree,"selection":"HEAD","status":"passed","foundation_checks":[]}}),
                ];
                let mut body = lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
                body.push('\n');
                fs::write(run_dir.join("events.jsonl"), body)?;
                let expected = json!({
                    "working_tree": tree,
                    "selection": "HEAD",
                    "status": "passed",
                    "foundation_checks": [],
                    "mutants": [verdict],
                });
                prop_assert_eq!(Journal::replay(&run_dir)?, Some(expected));
                prop_assert_eq!(
                    Journal::replay(&dir.path().join("missing-run"))
                        .unwrap_err()
                        .kind(),
                    ErrorKind::NotFound
                );

                let sup_dir = dir.path().join("run-legacy-sup");
                fs::create_dir_all(&sup_dir)?;
                let sup_lines = [
                    json!({"sequence":0,"unix_millis":base,"run":"run-legacy-sup","working_tree":&tree,"kind":"run_started","mutant":null,"details":null}),
                    json!({"sequence":1,"unix_millis":base + 1,"run":"run-legacy-sup","working_tree":&tree,"kind":"source_superseded","mutant":null,"details":&witness}),
                    json!({"sequence":2,"unix_millis":base + 2,"run":"run-legacy-sup","working_tree":&tree,"kind":"run_finished","mutant":null,"details":{"working_tree":&tree,"selection":"HEAD","status":"superseded","error":&witness,"foundation_checks":[]}}),
                ];
                let mut sup_body = sup_lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
                sup_body.push('\n');
                fs::write(sup_dir.join("events.jsonl"), sup_body)?;
                prop_assert_eq!(
                    Journal::replay(&sup_dir)?,
                    Some(json!({
                        "working_tree": &tree,
                        "selection": "HEAD",
                        "status": "superseded",
                        "error": &witness,
                        "foundation_checks": [],
                        "mutants": [],
                    }))
                );

                let bad_dir = dir.path().join("run-legacy-bad");
                fs::create_dir_all(&bad_dir)?;
                let bad_lines = [
                    json!({"sequence":0,"unix_millis":base,"run":"run-legacy-bad","working_tree":&tree,"kind":"run_started","mutant":null,"details":null}),
                    json!({"sequence":1,"unix_millis":base + 1,"run":"run-legacy-bad","working_tree":&tree,"kind":"foundation_passed","mutant":null,"details":["cargo check"]}),
                    json!({"sequence":2,"unix_millis":base + 2,"run":"run-legacy-bad","working_tree":&tree,"kind":"run_finished","mutant":null,"details":{"working_tree":&tree,"selection":"HEAD","status":"passed","error":&witness,"foundation_checks":["cargo check"]}}),
                ];
                let mut bad_body = bad_lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
                bad_body.push('\n');
                fs::write(bad_dir.join("events.jsonl"), bad_body)?;
                prop_assert_eq!(
                    Journal::replay(&bad_dir).unwrap_err().kind(),
                    ErrorKind::InvalidData
                );
            }

            #[test]
            fn rejects_malformed_wire_receipts_on_replay(id in any::<MutantId>()) {
                use std::io::ErrorKind;
                for (kind, scope, details) in [
                    ("restored", None, Value::Null),
                    ("mutant_verdict", None, json!({"id": id.as_inner(), "evidence": "proof", "detail": "ok"})),
                    ("source_superseded", Some(&id), json!("edited")),
                    ("source_superseded", None, json!("   ")),
                    ("tests_executed", Some(&id), json!({})),
                    ("foundation_passed", Some(&id), json!(["cargo check"])),
                    ("foundation_passed", None, json!([])),
                    ("   ", None, Value::Null),
                ] {
                    let run = Run::new(&tree_id(PRIMARY_TREE))?;
                    run.inject_raw(kind, scope, &details)?;
                    prop_assert_eq!(Journal::replay(run.dir.path()).unwrap_err().kind(), ErrorKind::InvalidData);
                }
            }
        }

        proptest! {
            #![proptest_config(config())]
            #[test]
            fn requires_the_projection_to_name_the_same_mutant(id in "[a-z]{1,32}") {
                let run = Run::new(&tree_id(PRIMARY_TREE))?;
                run.log
                    .record(&activity_event("activity", None, Value::Null))?;
                let original = run.rows()?;
                for (envelope, detail) in [(Value::Null, json!({})), (json!(&id),json!({})), (Value::Null,json!({"id":&id}))] {
                    let mut rows = original.clone();
                    let end = rows.last_mut().unwrap();
                    end["kind"] = json!("mutant_result");
                    end["mutant"] = envelope;
                    end["details"] = detail;
                    run.overwrite(&rows, "\n")?;
                    prop_assert!(Journal::replay(run.dir.path()).is_err());
                }
            }
        }
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn valid_prefix_has_no_verdict_and_only_terminal_replays(tree in any::<GitTreeId>(), payload in any::<i64>()) {
                use std::io::ErrorKind;
                let run = Run::new(&tree)?;
                let proof = mutant("p",json!("proof"),true);
                let pid = mutant_id("p");
                run.log
                    .record(&activity_event("verified", Some(&pid), json!(payload)))?;
                run.attest(&proof)?;
                let terminal = report(&tree,"passed",json!([proof]));
                run.log.finish(&terminal)?;
                let rows = run.rows()?;
                for position in 1..rows.len() {
                    run.overwrite(&rows[..position],"\n")?;
                    if rows[position-1]["kind"] == "mutant_result" {
                        let error=Journal::replay(run.dir.path()).unwrap_err();
                        prop_assert_eq!(error.kind(),ErrorKind::InvalidData);
                        prop_assert_eq!(error.to_string(),"interrupted terminal projection");
                    } else {
                        prop_assert_eq!(Journal::replay(run.dir.path())?,None);
                    }
                }
                run.overwrite(&rows,"\n")?;
                prop_assert_eq!(Journal::replay(run.dir.path())?,Some(terminal));
                let other_tree = distinct_tree(&tree);
                for (pos, key, value) in [
                    (1, "kind", json!("run_started")),
                    (1, "sequence", json!(3)),
                    (1, "run", json!("alien")),
                    (1, "working_tree", json!("alien")),
                    (1, "working_tree", json!(other_tree)),
                    (4, "mutant", json!("alien")),
                    (5, "mutant", json!("alien")),
                ] {
                    let mut broken = rows.clone(); broken[pos][key] = value;
                    run.overwrite(&broken,"\n")?;
                    prop_assert!(Journal::replay(run.dir.path()).is_err());
                }
                let mut interleaved = rows.clone();
                interleaved[5]["kind"] = json!("activity");
                interleaved[5]["details"] = Value::Null;
                let mut summary = rows[5].clone();
                summary["sequence"] = json!(interleaved.len());
                interleaved.push(summary);
                run.overwrite(&interleaved, "\n")?;
                let interleaved_error = Journal::replay(run.dir.path()).unwrap_err();
                prop_assert_eq!(interleaved_error.to_string(), "activity followed projected results");

                let mut malformed = rows.clone();
                malformed[5]["details"] = Value::Null;
                run.overwrite(&malformed, "\n")?;
                let malformed_error = Journal::replay(run.dir.path()).unwrap_err();
                prop_assert_eq!(malformed_error.to_string(), "malformed run summary");

                let mut repaired = rows.clone(); repaired[5]["details"]["mutants"] = json!([]);
                run.overwrite(&repaired,"\n")?;
                prop_assert!(Journal::replay(run.dir.path()).is_err());
                let mut broken = rows.clone(); let mut extra = rows[1].clone();
                extra["sequence"] = json!(rows.len()); broken.push(extra);
                run.overwrite(&broken,"\n")?;
                prop_assert!(Journal::replay(run.dir.path()).is_err());
                run.overwrite(&rows,"")?;
                prop_assert!(Journal::replay(run.dir.path()).is_err());
            }
        }
    }
}
