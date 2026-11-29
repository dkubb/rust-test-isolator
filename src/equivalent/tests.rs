//! Fixed boundary cases for the original and mutated lint builds.

#![expect(
    clippy::inline_modules,
    reason = "module names bind test evidence to its public operation"
)]

mod baseline {
    use super::super::test_support::Trial;
    use anyhow::{Result, ensure};
    use core::slice::from_ref;
    use serde_json::json;
    use std::fs;

    #[test]
    fn uses_the_selected_repository_for_each_hook_override() -> Result<()> {
        const TEST: &str =
            "equivalent::tests::baseline::requires_the_original_selected_package_and_target";
        for variables in [
            &["GIT_DIR", "GIT_WORK_TREE"][..],
            &["GIT_COMMON_DIR"],
            &["GIT_OBJECT_DIRECTORY"],
        ] {
            super::super::test_support::redirected(TEST, variables)?;
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn requires_the_original_selected_package_and_target() -> Result<()> {
        let mut trial = Trial::new()?;
        let artifact = trial.artifact();
        trial.reply(from_ref(&artifact), 0, true)?;
        trial.baseline()?;
        ensure!(trial.receipt()?["package_id"] == "subject-id");
        let args = fs::read_to_string(trial.root().join("arguments"))?;
        ensure!(
            args.lines().collect::<Vec<_>>()
                == [
                    "clippy",
                    "--locked",
                    "--message-format=json",
                    "-p",
                    "subject",
                    "--lib",
                    "--",
                    "-D",
                    "clippy::bool_comparison",
                    "--remap-path-scope=macro,debuginfo,coverage,object"
                ]
        );
        let mut elsewhere = artifact.clone();
        elsewhere["target"]["kind"] = json!(["bin"]);
        trial.reply(&[elsewhere], 0, true)?;
        ensure!(trial.baseline().is_err());
        let mut error = trial.diagnostic();
        error["message"]["code"]["code"] = json!("some_other_error");
        trial.reply(&[artifact, error], 0, true)?;
        ensure!(trial.baseline().is_err());
        trial.reply(&[trial.artifact()], 0, true)?;
        let source = trial.root().join("src/lib.rs");
        let original = fs::read(&source)?;
        fs::write(&source, "prefix abc revised")?;
        ensure!(trial.baseline().is_err());
        fs::write(source, original)?;
        trial.claim_original("def")?;
        ensure!(trial.baseline().is_err());
        trial.claim_original("abc")?;
        trial.substitute("abc")?;
        ensure!(trial.baseline().is_err());
        Ok(())
    }
}
mod check {
    use super::super::test_support::Trial;
    use anyhow::{Result, ensure};
    use core::slice::from_ref;
    use serde_json::json;
    use std::fs;

    #[test]
    fn requests_source_paths_from_the_dylint_driver() -> Result<()> {
        let flags = Trial::new()?.dylint_flags("positive_bound")?;
        ensure!(
            flags
                .ends_with(" -D positive_bound --remap-path-scope=macro,debuginfo,coverage,object")
        );
        Ok(())
    }

    #[test]
    fn the_workspace_source_owns_its_reported_name() -> Result<()> {
        let trial = Trial::new()?;
        let diagnostic = trial.member_diagnostic()?;
        trial.reply(from_ref(&diagnostic), 101, false)?;
        ensure!(trial.check()?.is_some());
        fs::write(trial.root().join("lib.rs"), "dependency macro")?;
        ensure!(trial.check().is_err());
        Ok(())
    }

    #[test]
    fn accepts_the_reviewed_replacement_only_on_its_original_file() -> Result<()> {
        let trial = Trial::new()?;
        trial.prepare()?;
        trial.reply(&[trial.diagnostic()], 101, false)?;
        let path = trial.root().join("src/lib.rs");
        for content in [
            "prefix abc suffix",
            "prefix aYc suffix",
            "wrong: aXc suffix",
            "prefix aXc after",
            "",
        ] {
            fs::write(&path, content)?;
            ensure!(
                trial
                    .check()
                    .is_err_and(|error| error.to_string().contains("applied source differs"))
            );
        }
        fs::write(path, "prefix aXc suffix")?;
        ensure!(trial.check()?.is_some());
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn attributes_suffix_deletion_to_the_retained_expression() -> Result<()> {
        let mut trial = Trial::new()?;
        trial.substitute("a")?;
        trial.reply(&[trial.artifact()], 0, true)?;
        trial.baseline()?;
        fs::write(trial.root().join("src/lib.rs"), "prefix a suffix")?;

        let cases: [(u64, u64, bool); 3] = [(6, 7, false), (7, 8, true), (8, 9, false)];
        for (lo, hi, expected) in cases {
            let mut message = trial.diagnostic();
            message["message"]["spans"][0]["byte_start"] = json!(lo);
            message["message"]["spans"][0]["byte_end"] = json!(hi);
            trial.reply(&[message], 101, false)?;
            ensure!(trial.check().is_ok_and(|evidence| evidence.is_some()) == expected);
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn contains_the_deletion_site() -> Result<()> {
        let mut trial = Trial::new()?;
        trial.delete_middle()?;
        let cases: [(u64, u64, bool); 4] =
            [(7, 8, false), (8, 8, false), (8, 9, true), (9, 10, false)];
        for (lo, hi, expected) in cases {
            let mut message = trial.diagnostic();
            message["message"]["spans"][0]["byte_start"] = json!(lo);
            message["message"]["spans"][0]["byte_end"] = json!(hi);
            trial.reply(&[message], 101, false)?;
            ensure!(trial.check().is_ok_and(|evidence| evidence.is_some()) == expected);
        }

        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn credits_only_matching_diagnostics_on_the_edited_bytes() -> Result<()> {
        let trial = Trial::new()?;
        trial.prepare()?;
        let good = trial.diagnostic();
        trial.reply(from_ref(&good), 101, false)?;
        let evidence = trial
            .check()?
            .ok_or_else(|| anyhow::anyhow!("missing policy evidence"))?;
        ensure!(evidence["justification"] == "approved fixture substitution");
        ensure!(
            evidence["baseline"]["configuration"]["policy_blob"]
                .as_str()
                .is_some_and(|blob| blob.len() == 64)
        );
        let end: u64 = 9;
        let start: u64 = 8;
        for (pointer, value) in [
            ("/target/name", json!("neighbor")),
            ("/target/kind", json!(["bin"])),
            ("/message/level", json!("warning")),
            ("/reason", json!("other")),
            ("/message/spans/0/byte_start", json!(end)),
            ("/message/spans/0/byte_end", json!(start)),
            ("/message/spans/0/is_primary", json!(false)),
            (
                "/message/spans/0/expansion",
                json!({"macro_decl_name":"foreign!"}),
            ),
            ("/message/spans/0/file_name", json!("Cargo.toml")),
        ] {
            let mut wrong = good.clone();
            *wrong
                .pointer_mut(pointer)
                .ok_or_else(|| anyhow::anyhow!("bad fixture"))? = value;
            trial.reply(&[wrong], 101, false)?;
            ensure!(trial.check().is_err(), "{pointer}");
        }
        let boundaries: [(u64, u64); 2] = [(7, 8), (9, 10)];
        for (lo, hi) in boundaries {
            let mut adjacent = good.clone();
            adjacent["message"]["spans"][0]["byte_start"] = json!(lo);
            adjacent["message"]["spans"][0]["byte_end"] = json!(hi);
            trial.reply(&[adjacent], 101, false)?;
            ensure!(trial.check().is_err());
        }
        trial.reply(&[], 0, true)?;
        ensure!(trial.check()?.is_none());
        fs::write(
            trial.root().join(".rti-equivalents.toml"),
            "equivalent=[]\n",
        )?;
        ensure!(trial.check().is_err());
        Ok(())
    }
}
