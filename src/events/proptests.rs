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

    use super::super::test_support::Run;
    use crate::Journal;
    use proptest::prelude::*;
    use proptest::test_runner::FileFailurePersistence;

    mod create {
        use super::*;
        proptest! {
            #![proptest_config(ProptestConfig {
            cases: 16,
            failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                "proptest-regressions/lib.txt",
            ))),
            ..ProptestConfig::default()
        })]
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
}
