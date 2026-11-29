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

mod journal {

    mod debug {
        mod fmt {
            use crate::Journal;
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
                fn quotes_arbitrary_sources(suffix in any::<String>()) {
                    let directory = tempdir()?;
                    let run = directory.path().join("run");
                    fs::create_dir_all(&run)?;
                    let source = format!("tree/{suffix}");
                    let handle = Journal::create(&run, &source)?;
                    let path = run.join("events.jsonl");
                    let expected = format!("Journal {{ path: {path:?}, run: \"run\", working_tree: {source:?} }}");
                    prop_assert_eq!(format!("{handle:?}"), expected);
                }
            }
        }
    }

    use super::super::test_support::{Run, mutant};
    use crate::Journal;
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
            fn binds_any_nonempty_source(tree in ".{1,24}") {
                use std::{fs, io::ErrorKind};
                let empty=tempfile::tempdir()?;
                let blank_directory=empty.path().join(" ".repeat(tree.len()));
                fs::create_dir_all(&blank_directory)?;
                prop_assert_eq!(Journal::create(&blank_directory,"tree").unwrap_err().kind(),ErrorKind::InvalidData);
                prop_assert_eq!(fs::read_dir(&blank_directory)?.count(),0);
                fs::remove_dir(&blank_directory)?;
                if tree.trim().is_empty() {
                    prop_assert_eq!(Journal::create(empty.path(),&tree).unwrap_err().kind(),ErrorKind::InvalidData);
                    prop_assert_eq!(fs::read_dir(empty.path())?.count(),0);
                    return Ok(());
                }
                let run = Run::new(&tree)?;
                let rows = run.rows()?;
                prop_assert_eq!(rows.len(), 1);
                let header = &rows[0];
                prop_assert_eq!(header["working_tree"].as_str(),Some(tree.as_str()));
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
                for blank in ["", "  ", "\t"] {
                    prop_assert_eq!(Journal::create(empty.path(),blank).unwrap_err().kind(),ErrorKind::InvalidData);
                }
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
                let run = Run::new("source")?;
                for bytes in [format!("{prefix}{{"), format!("{prefix}{{\n"), String::new()] {
                    fs::write(run.dir.path().join("events.jsonl"), bytes)?;
                    let err = Journal::open(run.dir.path(), "source").unwrap_err();
                    prop_assert_eq!(err.kind(), ErrorKind::InvalidData);
                }
            }
        }
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn only_admits_an_intact_header(
                tree in "[a-z]{1,16}", detail in any::<i32>(), blank in "[ \t]{1,16}",
            ) {
                use std::io::ErrorKind;
                let run = Run::new(&tree)?;
                let rows = run.rows()?;
                let reopened = Journal::open(run.dir.path(), &tree)?;
                reopened.record("joined", None, &json!(detail))?;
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
                    ("working_tree", json!(format!("{tree}_other"))),
                    ("mutant", json!(tree)), ("run", json!(format!("{}_other", rows[0]["run"]))), ("sequence", json!(1)),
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
                let run = Run::new("tree")?;
                let name = |kill| if kill { "killed" } else { "survived" };
                let mut row = json!({"id":"M","detail":"observed","evidence":{"suites":[name(unit),name(property)]}});
                row["outcome"] = json!("suites");
                let (key, kill) = if publish_unit { ("unit", unit) } else { ("property", property) };
                row[key] = json!(name(kill ^ corrupt));
                prop_assert_eq!(run.log.record("mutant_verdict",Some("M"),&row).is_ok(), !corrupt);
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
                let run = Run::new("tree")?;
                run.log.record("mutant_verdict", Some("M"), &proposed)?;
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
                use std::io::ErrorKind;
                let run = Run::new("tree")?;
                let checks = json!(names);
                let diagnostic = json!(reason);
                for (kind, details) in [("foundation_passed", &checks), ("source_superseded", &diagnostic)] {
                    run.log.record(kind, None, details)?;
                    let before = run.rows()?;
                    prop_assert_eq!(&before.last().unwrap()["details"], details);
                    prop_assert_eq!(&before.last().unwrap()["kind"], kind);
                    prop_assert_eq!(&before.last().unwrap()["mutant"], &Value::Null);
                    prop_assert_eq!(run.log.record(kind, Some("M"), details).unwrap_err().kind(), ErrorKind::InvalidData);
                    prop_assert_eq!(run.rows()?, before);
                }
                let mut malformed = names;
                malformed.push(String::from("\t "));
                let before = run.rows()?;
                for invalid in [json!([]), json!(malformed)] {
                    prop_assert_eq!(run.log.record("foundation_passed", None, &invalid).unwrap_err().kind(), ErrorKind::InvalidData);
                }
                prop_assert_eq!(run.rows()?, before);
                let mut proof = mutant("M", json!("proof"), true);
                proof["detail"] = diagnostic;
                run.log.record("mutant_verdict", Some("M"), &proof)?;
                let recorded = run.rows()?;
                prop_assert_eq!(&recorded.last().unwrap()["details"], &proof);
            }
        }

        proptest! {
            #![proptest_config(config())]
            #[test]
            fn preserves_each_compiler_diagnostic_in_a_structural_verdict(
                id in "[A-Z]{1,16}", codes in prop::collection::vec(any::<u16>(), 1..5),
            ) {
                use std::io::ErrorKind;
                let run=Run::new(&id)?;
                let diagnostics=codes.iter().map(|code| json!({"code":format!("E{code:04}"),"spans":[]})).collect::<Vec<_>>();
                let mut row=mutant(&id,json!("structure"),true);
                let positive=Run::new(&id)?;
                let mut proof=mutant(&id,json!("proof"),true);
                proof["detail"]=json!({"verus":&codes});
                for claim in [json!(false),json!(null),json!(codes)] {
                    proof["closed"]=claim;
                    prop_assert_eq!(positive.log.record("mutant_verdict",Some(&id),&proof).unwrap_err().kind(),ErrorKind::InvalidData);
                }
                proof["closed"]=json!(true);
                positive.attest(&proof)?;
                prop_assert_eq!(run.log.record("restored",None,&json!({"path":&id})).unwrap_err().kind(),ErrorKind::InvalidData);
                for detail in [Value::Null, json!("  "), json!({})] {
                    prop_assert_eq!(run.log.record("source_superseded",None,&detail).unwrap_err().kind(),ErrorKind::InvalidData);
                }
                for invalid in [json!([]), json!([{}]), json!([&id])] {
                    row["detail"]=invalid;
                    prop_assert_eq!(run.log.record("mutant_verdict",Some(&id),&row).unwrap_err().kind(),ErrorKind::InvalidData);
                }
                let mut malformed=diagnostics.clone();
                malformed.push(Value::Null);
                row["detail"]=json!(malformed);
                prop_assert_eq!(run.log.record("mutant_verdict",Some(&id),&row).unwrap_err().kind(),ErrorKind::InvalidData);
                row["detail"]=json!(diagnostics);
                row["evidence"]=json!("open");
                prop_assert_eq!(run.log.record("mutant_verdict",Some(&id),&row).unwrap_err().kind(),ErrorKind::InvalidData);
                row["evidence"]=json!("structure");
                run.attest(&row)?;
            }
        }
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn detects_corruption_at_each_run_boundary(bytes in usize::MIN..1026, ordinal in any::<u64>(), text in ".{1,32}", flag in any::<bool>()) {
                use std::io::ErrorKind;
                let id=format!("M{text}");
                let run=Run::new(&id)?;
                let payload=if flag { json!({"detail":text}) } else {json!([null,flag,bytes])};
                run.log.record("run_finishes",Some(&id),&payload)?;
                run.log.record("unchanged",None,&json!("x".repeat(bytes)))?;
                let records=run.rows()?;
                prop_assert_eq!(&records[1]["details"],&payload);
                prop_assert_eq!(&records[1]["mutant"],&json!(&id));
                let mut cases=vec![vec![records[1].clone()],vec![records[0].clone(),records[0].clone()]];
                for (index,key,value) in [(0,"kind",json!("")),(0,"sequence",json!(1)),(1,"run",json!("alien")),(1,"kind",json!("run_finished")),(1,"kind",json!("mutant_result")),(2,"sequence",json!(u64::MAX)),(1,"sequence",json!(u64::MAX)),(2,"sequence",json!(0))] {
                    let mut wrong=records.clone();wrong[index][key]=value;cases.push(wrong);
                }
                let mut missing = records.clone();
                missing.last_mut().unwrap().as_object_mut().unwrap().remove("mutant");
                cases.push(missing);
                if ordinal!=2 {let mut wrong=records;wrong[2]["sequence"]=json!(ordinal);cases.push(wrong);}
                for damaged in cases {
                    run.overwrite(&damaged,"\n")?;
                    let error=run.log.record("next",None,&Value::Null).unwrap_err();
                    prop_assert_eq!(error.kind(),ErrorKind::InvalidData);
                    prop_assert_eq!(run.rows()?,damaged);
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
                let run = Run::new(&name)?;
                let header = run.rows()?;
                for blank in ["", " ", "\t"] {
                    prop_assert_eq!(run.log.record(&activity,Some(blank),&json!(payload)).unwrap_err().kind(),ErrorKind::InvalidData);
                    prop_assert_eq!(run.log.record(blank,None,&json!(payload)).unwrap_err().kind(),ErrorKind::InvalidData);
                    let raw=json!({"id":&name,"detail":blank,"evidence":"proof"});
                    prop_assert_eq!(run.log.record("mutant_verdict",Some(&name),&raw).unwrap_err().kind(),ErrorKind::InvalidData);
                }
                for malformed in [json!(null),json!(payload),json!({}),json!([])] {
                    let raw=json!({"id":&name,"detail":malformed,"evidence":"proof"});
                    prop_assert_eq!(run.log.record("mutant_verdict",Some(&name),&raw).unwrap_err().kind(),ErrorKind::InvalidData);
                }
                prop_assert_eq!(&run.rows()?, &header);
                run.log.record(&activity, None, &json!(payload))?;
                let activities = run.rows()?;
                for (source, key, invalid) in [
                    (&header, "kind", json!(&name)),
                    (&header, "mutant", json!(&name)),
                    (&header, "details", json!(payload)),
                    (&activities, "kind", json!("run_started")),
                    (&activities, "kind", json!("")),
                    (&activities, "mutant", json!("")),
                ] {
                    let mut altered = source.clone();
                    altered.last_mut().unwrap()[key] = invalid;
                    run.overwrite(&altered, "\n")?;
                    prop_assert!(run.log.record(&activity, None, &json!(payload)).is_err());
                    prop_assert_eq!(run.rows()?, altered);
                }
            }
        }
        proptest! {
            #![proptest_config(config())]
            #[test]
            fn arbitrary_payloads_preserve_order_and_run_identity(payloads in prop::collection::vec(".{0,32}", 1..8)) {
                let run = Run::new("tree")?;
                for text in &payloads { run.log.record("check",Some("id"), &json!(text.repeat(32)))?; }
                let rows = run.rows()?;
                prop_assert_eq!(rows.len(), payloads.len()+1);
                for (index,(row,text)) in rows.iter().skip(1).zip(&payloads).enumerate() {
                    prop_assert_eq!(row["sequence"].as_u64(),u64::try_from(index+1).ok());
                    prop_assert_eq!(&row["details"],&json!(text.repeat(32)));
                    prop_assert_eq!(&row["mutant"],"id");
                }
                for reserved in ["", "run_finished","mutant_result","run_started"] {
                    prop_assert!(run.log.record(reserved,None,&Value::Null).is_err());
                }
                for (key, new) in [
                    ("working_tree", "other"), ("run", "other"),
                    ("kind", "mutant_result"), ("kind", "run_finished"),
                ] {
                    let mut changed = rows.clone(); changed.last_mut().unwrap()[key] = json!(new);
                    run.overwrite(&changed,"\n")?;
                    prop_assert!(run.log.record("extra",None,&Value::Null).is_err());
                }
                run.overwrite(&rows,"")?;
                prop_assert!(run.log.record("extra",None,&Value::Null).is_err());
            }
        }
    }
}
