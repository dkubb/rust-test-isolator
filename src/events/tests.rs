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

mod journal {

    mod debug {
        mod fmt {
            use crate::Journal;
            use std::fs;
            use std::io;
            use tempfile::tempdir;

            #[test]
            fn preserves_compact_and_pretty_fields() -> io::Result<()> {
                let directory = tempdir()?;
                let run = directory.path().join("run");
                fs::create_dir_all(&run)?;
                let handle = Journal::create(&run, "tree")?;
                let path = run.join("events.jsonl");
                assert_eq!(
                    format!("{handle:?}"),
                    format!("Journal {{ path: {path:?}, run: \"run\", working_tree: \"tree\" }}")
                );
                assert_eq!(
                    format!("{handle:#?}"),
                    format!(
                        "Journal {{\n    path: {path:?},\n    run: \"run\",\n    working_tree: \"tree\",\n}}"
                    )
                );
                Ok(())
            }
        }
    }

    use super::super::test_support::{Run, mutant};
    use crate::Journal;
    use serde_json::{Value, json};
    use std::io;

    mod create {
        use super::*;
        #[cfg(unix)]
        #[test]
        fn preserves_an_existing_journal_even_in_a_read_only_directory() -> io::Result<()> {
            use std::{fs, os::unix::fs::PermissionsExt as _};

            let run = Run::new("tree")?;
            let path = run.dir.path().join("events.jsonl");
            let original = fs::read(&path)?;
            let permissions = fs::metadata(run.dir.path())?.permissions();
            fs::set_permissions(run.dir.path(), fs::Permissions::from_mode(0o555))?;
            let result = Journal::create(run.dir.path(), "other");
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
                let result = Journal::create(Path::new(&directory), "tree");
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
            assert_eq!(
                Journal::create(&blank_dir, "tree").unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read_dir(&blank_dir)?.count(), 0);
            fs::remove_dir(&blank_dir)?;
            for blank in ["", "  ", "\t"] {
                assert_eq!(
                    Journal::create(dir.path(), blank).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(fs::read_dir(dir.path())?.count(), 0);
            }
            let run = Run::new("tree")?;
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
            assert_eq!(header["working_tree"], "tree");
            assert_eq!(header["kind"], "run_started");
            assert_eq!(header["sequence"], 0);
            assert_eq!(header.get("mutant"), Some(&serde_json::Value::Null));
            assert_eq!(header.get("details"), Some(&serde_json::Value::Null));
            assert!(header["unix_millis"].is_u64());
            assert_eq!(
                Journal::create(run.dir.path(), "other").unwrap_err().kind(),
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
            for bytes in ["", "\n", "{", "{\n", "{}{}\n"] {
                fs::write(&journal, bytes)?;
                assert_eq!(
                    Journal::open(dir.path(), "tree").unwrap_err().kind(),
                    io::ErrorKind::InvalidData,
                    "accepted damaged header {bytes:?}",
                );
            }
            assert_eq!(
                Journal::open(Path::new("."), "tree").unwrap_err().kind(),
                io::ErrorKind::InvalidData,
            );
            Ok(())
        }
        #[test]
        fn rejects_every_invalid_header_field() -> io::Result<()> {
            let run = Run::new("tree")?;
            let rows = run.rows()?;
            for (field, bad) in [
                ("extra_field", json!(true)),
                ("kind", json!("other")),
                ("sequence", json!(1)),
                ("run", json!("other")),
                ("working_tree", json!("")),
                ("working_tree", json!(" \t")),
                ("working_tree", json!("other")),
                ("mutant", json!("stray")),
                ("details", json!({})),
            ] {
                let mut broken = rows.clone();
                broken[0][field] = bad;
                run.overwrite(&broken, "\n")?;
                assert_eq!(
                    Journal::open(run.dir.path(), "tree").unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
            run.overwrite(&rows, "")?;
            assert_eq!(
                Journal::open(run.dir.path(), "tree").unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            run.overwrite(&rows, "\n")?;
            Journal::open(run.dir.path(), "tree")?.record("run_joined", None, &Value::Null)?;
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
            let run = Run::new("tree")?;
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
                let received = run.log.record("mutant_verdict", Some("M"), &row);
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
                let run = Run::new("tree")?;
                run.log.record("mutant_verdict", Some("M"), &proposed)?;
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
            let run = Run::new("tree")?;
            let checks = json!(["cargo fmt", "cargo clippy"]);
            let diagnostic = json!("saved src/lib.rs");
            for (kind, details) in [
                ("foundation_passed", &checks),
                ("source_superseded", &diagnostic),
            ] {
                let before = run.rows()?;
                assert_eq!(
                    run.log.record(kind, Some("M"), details).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(run.rows()?, before);
                run.log.record(kind, None, details)?;
                let rows = run.rows()?;
                let last = rows.last().unwrap();
                assert_eq!(&last["details"], details);
                assert_eq!(last["kind"], kind);
                assert_eq!(last["mutant"], Value::Null);
            }
            let before = run.rows()?;
            for invalid in [json!([]), json!(true), json!(["cargo fmt", "\t"])] {
                assert_eq!(
                    run.log
                        .record("foundation_passed", None, &invalid)
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            }
            assert_eq!(run.rows()?, before);
            let mut proof = mutant("M", json!("proof"), true);
            proof["detail"] = json!("Verus rejected the postcondition");
            run.log.record("mutant_verdict", Some("M"), &proof)?;
            assert_eq!(run.rows()?.last().unwrap()["details"], proof);
            Ok(())
        }

        #[test]
        fn refuses_damaged_headers_and_discontinuous_tail_pairs_without_appending() -> io::Result<()>
        {
            let run = Run::new("tree")?;
            run.log.record("first", Some("M"), &json!("a"))?;
            run.log.record("last", None, &json!(["b"]))?;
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
                        .record("next", None, &Value::Null)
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
            let run = Run::new("tree")?;
            run.log.record("chunk", Some("M"), &json!(""))?;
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
                run.log.record("next", None, &Value::Null)?;
                let records = run.rows()?;
                assert_eq!(&records[..2], prefix.as_slice());
                assert_eq!(records[2]["sequence"], 2);
            }
            Ok(())
        }

        #[test]
        fn accepts_the_compiler_diagnostic_array_for_a_structural_kill() -> io::Result<()> {
            let run = Run::new("source")?;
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
                        .record("mutant_verdict", Some("M"), &row)
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            }
            row["evidence"] = json!("proof");
            row["detail"] = json!({});
            assert_eq!(
                run.log
                    .record("mutant_verdict", Some("M"), &row)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            let original = Run::new("source")?;
            row["detail"] = json!({"verus":"invariant not satisfied"});
            original.attest(&row)?;
            for malformed in [json!(null), json!(false), json!("true")] {
                let mut bad = row.clone();
                bad["closed"] = malformed;
                assert_eq!(
                    original
                        .log
                        .record("mutant_verdict", Some("M"), &bad)
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            }
            row["detail"] = diagnostics;
            row["evidence"] = json!("proof");
            assert_eq!(
                run.log
                    .record("mutant_verdict", Some("M"), &row)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            row["evidence"] = json!("structure");
            run.attest(&row)?;
            Ok(())
        }

        #[test]
        fn preserves_the_stream_when_a_header_or_activity_is_invalid() -> io::Result<()> {
            let run = Run::new("tree")?;
            let header = run.rows()?;
            for (kind, id, details) in [
                ("operation", Some("  "), Value::Null),
                ("  ", None, Value::Null),
                ("restored", None, json!(12)),
                ("source_superseded", Some("M"), json!("edit")),
                ("source_superseded", None, json!(" ")),
                (
                    "mutant_verdict",
                    None,
                    json!({"id":"M","detail":"x","evidence":"proof"}),
                ),
                (
                    "mutant_verdict",
                    Some("M"),
                    json!({"id":"M","detail":null,"evidence":"proof"}),
                ),
                (
                    "mutant_verdict",
                    Some("M"),
                    json!({"id":"M","detail":"   ","evidence":"proof"}),
                ),
                (
                    "mutant_verdict",
                    Some("M"),
                    json!({"id":"M","detail":"x","evidence":"inven ted"}),
                ),
            ] {
                assert_eq!(
                    run.log.record(kind, id, &details).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
            assert!(run.log.record("operation", Some(""), &Value::Null).is_err());
            assert_eq!(run.rows()?, header);
            run.log.record("operation", None, &Value::Null)?;
            let activities = run.rows()?;
            for (source, key, value) in [
                (&header, "kind", json!("")),
                (&header, "kind", json!("operation")),
                (&header, "mutant", json!("stray")),
                (&header, "details", json!("unexpected")),
                (&activities, "kind", json!("run_started")),
                (&activities, "kind", json!("")),
                (&activities, "mutant", json!("")),
            ] {
                let mut damaged = source.clone();
                damaged.last_mut().unwrap()[key] = value;
                run.overwrite(&damaged, "\n")?;
                assert!(run.log.record("operation", None, &Value::Null).is_err());
                assert_eq!(run.rows()?, damaged);
            }
            Ok(())
        }
        #[test]
        fn appends_without_interleaving_and_rejects_closed_writers() -> io::Result<()> {
            let run = Run::new("tree")?;
            for reserved in ["", "run_started", "mutant_result", "run_finished"] {
                assert!(run.log.record(reserved, None, &Value::Null).is_err());
            }
            scope(|scope| {
                let workers = (0..4)
                    .map(|index| {
                        let log = run.log.clone();
                        scope.spawn(move || log.record("worker", Some("m"), &json!(index)))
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
                ("kind", json!("mutant_result")),
                ("kind", json!("run_finished")),
            ] {
                let mut broken = original.clone();
                broken.last_mut().unwrap()[key] = value;
                run.overwrite(&broken, "\n")?;
                assert!(run.log.record("worker", None, &Value::Null).is_err());
            }
            run.overwrite(&original, "")?;
            assert!(run.log.record("worker", None, &Value::Null).is_err());
            Ok(())
        }
    }
}
