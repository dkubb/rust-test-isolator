//! Exhaustive properties over independent Cargo target fields and diagnostic coordinates.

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
    fn preserves_claim_identity_for_each_repository_override() -> Result<()> {
        const TEST: &str =
            "equivalent::proptests::baseline::accepts_exactly_its_target_from_a_successful_build";
        for variables in [
            &["GIT_DIR"][..],
            &["GIT_COMMON_DIR"],
            &["GIT_OBJECT_DIRECTORY"],
            &["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE"],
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
    fn accepts_exactly_its_target_from_a_successful_build() -> Result<()> {
        let mut trial = Trial::new()?;
        for (name, kind, reason) in [
            ("subject", "lib", "compiler-artifact"),
            ("subject", "bin", "compiler-artifact"),
            ("neighbor", "lib", "compiler-artifact"),
            ("subject", "lib", "other"),
        ] {
            let mut record = trial.artifact();
            record["target"] = json!({"name":name,"kind":[kind]});
            record["reason"] = json!(reason);
            trial.reply(&[record], 0, true)?;
            ensure!(
                trial.baseline().is_ok()
                    == (name == "subject" && kind == "lib" && reason == "compiler-artifact")
            );
        }
        let good = trial.artifact();
        trial.reply(from_ref(&good), 0, true)?;
        trial.baseline()?;
        let config = trial.receipt()?["configuration"].clone();
        ensure!(
            config["cargo_arguments"]
                == json!([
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
                ])
        );
        ensure!(
            config["policy_blob"]
                .as_str()
                .is_some_and(|blob| blob.len() == 64)
        );
        let mut error = trial.diagnostic();
        error["message"]["code"]["code"] = json!("unrelated");
        trial.reply(&[good, error], 0, true)?;
        ensure!(trial.baseline().is_err());
        trial.reply(&[trial.artifact()], 0, true)?;
        let source = trial.root().join("src/lib.rs");
        for text in [
            "PREFIX abc suffix",
            "prefix abc changed",
            "prefix abc suffix",
        ] {
            fs::write(&source, text)?;
            ensure!(trial.baseline().is_ok() == (text == "prefix abc suffix"));
        }
        for original in ["aaa", "abd", "abc"] {
            trial.claim_original(original)?;
            ensure!(trial.baseline().is_ok() == (original == "abc"));
        }
        trial.substitute("abc")?;
        ensure!(trial.baseline().is_err());
        Ok(())
    }
}
mod check {
    use super::super::test_support::Trial;
    use anyhow::{Result, ensure};
    use core::ops::RangeInclusive;
    use serde_json::json;

    #[test]
    fn preserves_configured_dylint_flags_while_requesting_physical_paths() -> Result<()> {
        use std::env;
        use std::process::Command;

        const TEST: &str = "equivalent::proptests::check::preserves_configured_dylint_flags_while_requesting_physical_paths";
        if let Ok(configured) = env::var("RTI_DYLINT_FLAGS_UNDER_TEST") {
            let flags = Trial::new()?.dylint_flags("positive_bound")?;
            ensure!(
                flags
                    == format!(
                        "{configured} -D positive_bound --remap-path-scope=macro,debuginfo,coverage,object"
                    )
            );
        } else {
            for configured in ["", "--cfg custom_lint", "-W positive_bound --cfg keep_me"] {
                let result = Command::new(env::current_exe()?)
                    .env("RTI_DYLINT_FLAGS_UNDER_TEST", configured)
                    .env("DYLINT_RUSTFLAGS", configured)
                    .args(["--exact", TEST])
                    .output()?;
                let stdout = String::from_utf8(result.stdout)?;
                ensure!(
                    result.status.success()
                        && stdout
                            .lines()
                            .any(|line| line == format!("test {TEST} ... ok")),
                    "{stdout}"
                );
            }
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn resolves_relative_and_absolute_diagnostics_with_colliding_member_names() -> Result<()> {
        use core::slice::from_ref;
        use std::fs;

        let trial = Trial::new()?;
        let mut message = trial.member_diagnostic()?;
        let workspace = trial.root().join("lib.rs");
        for present in [false, true] {
            if present {
                fs::write(&workspace, "macro definition")?;
            }
            for (path, expected) in [
                (json!("lib.rs"), !present),
                (json!("./lib.rs"), !present),
                (json!("src/lib.rs"), true),
                (json!(trial.root().join("src/lib.rs")), true),
                (json!(workspace), false),
            ] {
                message["message"]["spans"][0]["file_name"] = path;
                trial.reply(from_ref(&message), 101, false)?;
                ensure!(trial.check().is_ok_and(|evidence| evidence.is_some()) == expected);
            }
        }
        Ok(())
    }

    #[test]
    fn requires_every_byte_of_the_applied_source() -> Result<()> {
        use anyhow::Context as _;
        use std::fs;

        let trial = Trial::new()?;
        trial.prepare()?;
        trial.reply(&[trial.diagnostic()], 101, false)?;
        let path = trial.root().join("src/lib.rs");
        let applied = fs::read(&path)?;
        for index in 0..applied.len() {
            let mut other = applied.clone();
            let byte = other.get_mut(index).context("fixture byte")?;
            *byte ^= 1;
            fs::write(&path, other)?;
            ensure!(trial.check().is_err());
        }
        fs::write(path, applied)?;
        ensure!(trial.check()?.is_some());
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn excludes_empty_and_adjacent_diagnostics_on_every_side() -> Result<()> {
        let mut trial = Trial::new()?;
        trial.delete_middle()?;
        let points: RangeInclusive<u64> = 6..=10;
        for lo in points.clone() {
            for hi in points.clone() {
                let expected = (lo..hi).contains(&8);
                let mut message = trial.diagnostic();
                message["message"]["spans"][0]["byte_start"] = json!(lo);
                message["message"]["spans"][0]["byte_end"] = json!(hi);
                trial.reply(&[message], 101, false)?;
                ensure!(trial.check().is_ok_and(|evidence| evidence.is_some()) == expected);
            }
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn attributes_only_a_primary_error_on_the_substituted_byte() -> Result<()> {
        let trial = Trial::new()?;
        trial.prepare()?;
        let low: RangeInclusive<u64> = 7..=9;
        for lo in low {
            for hi in lo..=10 {
                let mut message = trial.diagnostic();
                message["message"]["spans"][0]["byte_start"] = json!(lo);
                message["message"]["spans"][0]["byte_end"] = json!(hi);
                trial.reply(&[message], 101, false)?;
                ensure!(
                    trial.check().is_ok_and(|evidence| evidence.is_some()) == (lo..hi).contains(&8)
                );
            }
        }
        for (field, other) in [
            ("/message/level", json!("warning")),
            ("/reason", json!("not-a-diagnostic")),
            ("/target/name", json!("other")),
            ("/target/kind", json!(["other"])),
            ("/message/spans/0/is_primary", json!(false)),
            (
                "/message/spans/0/expansion",
                json!({"macro_decl_name":"foreign!"}),
            ),
            ("/message/spans/0/file_name", json!("Cargo.toml")),
        ] {
            let mut message = trial.diagnostic();
            *message
                .pointer_mut(field)
                .ok_or_else(|| anyhow::anyhow!("bad fixture"))? = other;
            trial.reply(&[message], 101, false)?;
            ensure!(trial.check().is_err());
        }
        trial.reply(&[], 0, true)?;
        ensure!(trial.check()?.is_none());
        Ok(())
    }
}
