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

    use super::super::test_support::Run;
    use crate::Journal;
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
}
