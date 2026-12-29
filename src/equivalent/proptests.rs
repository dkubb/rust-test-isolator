//! Exhaustive properties over independent Cargo target fields and diagnostic coordinates.

#![expect(
    clippy::inline_modules,
    reason = "module names bind test evidence to its public operation"
)]

mod rule {
    mod try_from {
        mod raw_rule {
            #![expect(
                clippy::expect_used,
                reason = "generated identifiers satisfy MutantId, SourcePath, and GitBlobId bounds"
            )]
            use crate::checkout::GitBlobId;
            use crate::equivalent::{EquivalentError, RawRule, Rule};
            use crate::mutation::MutantId;
            use crate::workspace::SourcePath;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const ZERO: usize = 0;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn converts_valid_lint_segments_preserving_all_fields_and_rejects_unprefixed(
                    id_raw in "[a-z][a-z0-9-]{0,8}",
                    file_stem in "[a-z]{2,8}",
                    start in ZERO..500,
                    original in "[a-z]{1,8}",
                    replacement in "[a-z]{1,8}",
                    justification in "[a-z ]{1,16}",
                    segment in "[a-z][a-z0-9_]{0,12}",
                    lib_name in "[a-z][a-z0-9_]{0,8}",
                ) {
                    let file_rel = format!("src/{file_stem}.rs");
                    let blob = "a".repeat(40);
                    let make = |lint: String, dylint_library: Option<String>| RawRule {
                        dylint_library,
                        file: SourcePath::try_new(file_rel.clone()).expect("valid path"),
                        id: MutantId::try_new(id_raw.clone()).expect("valid id"),
                        justification: justification.clone(),
                        lint,
                        original: original.clone(),
                        replacement: replacement.clone(),
                        source_blob: GitBlobId::try_new(blob.clone()).expect("valid blob"),
                        start,
                    };

                    let clippy_code = format!("clippy::{segment}");
                    let clippy = Rule::try_from(make(clippy_code.clone(), None)).expect("clippy");
                    prop_assert_eq!(clippy.id.as_inner(), &id_raw);
                    prop_assert_eq!(clippy.file.as_inner(), &file_rel);
                    prop_assert_eq!(clippy.source_blob.as_inner(), &blob);
                    prop_assert_eq!(clippy.start, start);
                    prop_assert_eq!(clippy.original.as_str(), original.as_str());
                    prop_assert_eq!(clippy.replacement.as_str(), replacement.as_str());
                    prop_assert_eq!(clippy.justification.as_str(), justification.as_str());
                    prop_assert_eq!(clippy.lint.code(), clippy_code);
                    prop_assert_eq!(clippy.lint.dylint_library(), None);

                    let lib_path = format!("/opt/{lib_name}.so");
                    let dylint =
                        Rule::try_from(make(segment.clone(), Some(lib_path.clone()))).expect("dylint");
                    prop_assert_eq!(dylint.lint.code(), segment.as_str());
                    prop_assert_eq!(dylint.lint.dylint_library(), Some(lib_path.as_str()));

                    let rejected = matches!(
                        Rule::try_from(make(segment, None)),
                        Err(EquivalentError::ExpectedClippyLint)
                    );
                    prop_assert!(rejected);
                }
            }
        }
    }
}

mod baseline {
    use super::super::test_support::{TestResult, Trial, ensure};
    use core::slice::from_ref;
    use serde_json::json;
    use std::fs;

    #[test]
    fn preserves_claim_identity_for_each_repository_override() -> TestResult {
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
    fn accepts_exactly_its_target_from_a_successful_build() -> TestResult {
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
            ensure(
                trial.baseline().is_ok()
                    == (name == "subject" && kind == "lib" && reason == "compiler-artifact"),
                "unexpected baseline artifact match",
            )?;
        }
        let good = trial.artifact();
        trial.reply(from_ref(&good), 0, true)?;
        trial.baseline()?;
        let config = trial.receipt()?["configuration"].clone();
        ensure(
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
                ]),
            "unexpected recorded cargo_arguments",
        )?;
        ensure(
            config["policy_blob"]
                .as_str()
                .is_some_and(|blob| blob.len() == 64),
            "expected SHA-256 policy_blob",
        )?;
        let mut error = trial.diagnostic();
        error["message"]["code"]["code"] = json!("unrelated");
        trial.reply(&[good, error], 0, true)?;
        ensure(
            trial.baseline().is_err(),
            "expected unrelated diagnostic error",
        )?;
        trial.reply(&[trial.artifact()], 0, true)?;
        let source = trial.root().join("src/lib.rs");
        for text in [
            "PREFIX abc suffix",
            "prefix abc changed",
            "prefix abc suffix",
        ] {
            fs::write(&source, text)?;
            ensure(
                trial.baseline().is_ok() == (text == "prefix abc suffix"),
                "unexpected baseline source match",
            )?;
        }
        for original in ["aaa", "abd", "abc"] {
            trial.claim_original(original)?;
            ensure(
                trial.baseline().is_ok() == (original == "abc"),
                "unexpected baseline original claim match",
            )?;
        }
        trial.substitute("abc")?;
        ensure(
            trial.baseline().is_err(),
            "expected noop substitution error",
        )?;
        Ok(())
    }
}

mod check {
    use super::super::test_support::{TestResult, Trial, ensure};
    use core::ops::RangeInclusive;
    use serde_json::json;

    #[test]
    fn preserves_configured_dylint_flags_while_requesting_physical_paths() -> TestResult {
        use std::env;
        use std::process::Command;

        const TEST: &str = "equivalent::proptests::check::preserves_configured_dylint_flags_while_requesting_physical_paths";
        if let Ok(configured) = env::var("RTI_DYLINT_FLAGS_UNDER_TEST") {
            let flags = Trial::new()?.dylint_flags("positive_bound")?;
            ensure(
                flags
                    == format!(
                        "{configured} -D positive_bound --remap-path-scope=macro,debuginfo,coverage,object"
                    ),
                "unexpected dylint flags",
            )?;
        } else {
            for configured in ["", "--cfg custom_lint", "-W positive_bound --cfg keep_me"] {
                let result = Command::new(env::current_exe()?)
                    .env("RTI_DYLINT_FLAGS_UNDER_TEST", configured)
                    .env("DYLINT_RUSTFLAGS", configured)
                    .args(["--exact", TEST])
                    .output()?;
                let stdout = String::from_utf8(result.stdout)?;
                ensure(
                    result.status.success()
                        && stdout
                            .lines()
                            .any(|line| line == format!("test {TEST} ... ok")),
                    stdout,
                )?;
            }
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn resolves_relative_and_absolute_diagnostics_with_colliding_member_names() -> TestResult {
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
                ensure(
                    trial.check().is_ok_and(|evidence| evidence.is_some()) == expected,
                    "unexpected colliding member path resolution",
                )?;
            }
        }
        Ok(())
    }

    #[test]
    fn requires_every_byte_of_the_applied_source() -> TestResult {
        use std::fs;

        let trial = Trial::new()?;
        trial.prepare()?;
        trial.reply(&[trial.diagnostic()], 101, false)?;
        let path = trial.root().join("src/lib.rs");
        let applied = fs::read(&path)?;
        for index in 0..applied.len() {
            let mut other = applied.clone();
            let byte = other.get_mut(index).ok_or("fixture byte")?;
            *byte ^= 1;
            fs::write(&path, other)?;
            ensure(
                trial.check().is_err(),
                "bit-flipped applied source must fail",
            )?;
        }
        fs::write(path, applied)?;
        ensure(
            trial.check()?.is_some(),
            "expected evidence for exact bytes",
        )?;
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn excludes_empty_and_adjacent_diagnostics_on_every_side() -> TestResult {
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
                ensure(
                    trial.check().is_ok_and(|evidence| evidence.is_some()) == expected,
                    format!("unexpected deletion range {lo}..{hi}"),
                )?;
            }
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn attributes_only_a_primary_error_on_the_substituted_byte() -> TestResult {
        let trial = Trial::new()?;
        trial.prepare()?;
        let low: RangeInclusive<u64> = 7..=9;
        for lo in low {
            for hi in lo..=10 {
                let mut message = trial.diagnostic();
                message["message"]["spans"][0]["byte_start"] = json!(lo);
                message["message"]["spans"][0]["byte_end"] = json!(hi);
                trial.reply(&[message], 101, false)?;
                ensure(
                    trial.check().is_ok_and(|evidence| evidence.is_some()) == (lo..hi).contains(&8),
                    format!("unexpected primary error range {lo}..{hi}"),
                )?;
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
            *message.pointer_mut(field).ok_or("bad fixture")? = other;
            trial.reply(&[message], 101, false)?;
            ensure(trial.check().is_err(), field)?;
        }
        trial.reply(&[], 0, true)?;
        ensure(trial.check()?.is_none(), "expected no evidence on exit 0")?;
        Ok(())
    }
}

mod changed {
    use super::super::changed;
    use crate::equivalent::test_support::{TestResult, Trial, ensure};
    use core::slice::from_ref;
    use std::fs;

    #[test]
    fn exact_membership_and_identity_determine_each_replay() -> TestResult {
        let trial = Trial::new()?;
        let document = fs::read_to_string(trial.root().join(".rti-equivalents.toml"))?;
        let candidate = trial.candidate();
        let alternative = document.replace("approved fixture substitution", "new argument");
        let values = [None, Some(document.as_str()), Some(alternative.as_str())];
        for before in values {
            for after in values {
                let cases = changed(trial.root(), before, after, after, from_ref(candidate));
                if before == after {
                    ensure(cases.is_err(), "unchanged policy must fail")?;
                } else {
                    let results = cases?;
                    let [case] = <[_; 1]>::try_from(results).map_err(|unexpected| {
                        format!("expected one reassessment, found {}", unexpected.len())
                    })?;
                    ensure(
                        case.candidate.id == candidate.id && case.expects_lint == after.is_some(),
                        "unexpected reassessment case",
                    )?;
                }
            }
        }
        let too_wide = candidate.end.checked_add(1).ok_or("fixture end overflow")?;
        for bad_end in [candidate.start, too_wide] {
            let mut invalid = candidate.clone();
            invalid.end = bad_end;
            ensure(
                changed(
                    trial.root(),
                    Some(&document),
                    None,
                    None,
                    from_ref(&invalid),
                )
                .is_err(),
                "invalid end must fail",
            )?;
        }
        for original in ["aaa", "xyz"] {
            let mut invalid = candidate.clone();
            original.clone_into(&mut invalid.original);
            let forged = document.replace("abc", original);
            ensure(
                changed(trial.root(), Some(&forged), None, None, from_ref(&invalid)).is_err(),
                "forged original must fail",
            )?;
        }
        for wrong in [
            document.replace("id='M1'", "id='M2'"),
            document.replace("abc", "aaa"),
            document.replace("aXc", "aaa"),
            document.replace("src/lib.rs", "src/main.rs"),
            document.replace("start=7", "start=8"),
        ] {
            ensure(
                changed(trial.root(), Some(&wrong), None, None, from_ref(candidate)).is_err(),
                "mismatched policy field must fail",
            )?;
        }
        Ok(())
    }
}

mod changed_at {
    use super::super::changed_at;
    use crate::{
        checkout::Checkout,
        equivalent::test_support::{TestResult, Trial, ensure, stale_source_blob},
    };
    use core::ops::RangeInclusive;
    use core::slice::from_ref;
    use std::fs;

    #[test]
    fn binds_additions_and_removals_to_the_same_captured_byte_range() -> TestResult {
        let trial = Trial::new()?;
        let root = trial.root();
        let document = fs::read_to_string(root.join(".rti-equivalents.toml"))?;
        let config = root.join(".rti-equivalents.toml");
        let source = root.join("src/lib.rs");
        let original = fs::read(&source)?;
        let offsets: RangeInclusive<usize> = 6..=8;
        for offset in offsets {
            let mut candidate = trial.candidate().clone();
            candidate.start = offset;
            candidate.end = offset.checked_add(3).ok_or("bounded offset")?;
            let text = document.replace("start=7", &format!("start={offset}"));
            for (before, after) in [(None, Some(text.as_str())), (Some(text.as_str()), None)] {
                fs::write(&source, &original)?;
                if let Some(policy) = after {
                    fs::write(&config, policy)?;
                } else {
                    fs::remove_file(&config)?;
                }
                let checkout = Checkout::capture(root, &root.join("target"), &[])?;
                fs::remove_file(&source)?;
                let cases = changed_at(&checkout, before, after, from_ref(&candidate));
                ensure(
                    cases.is_ok_and(|found| matches!(found.as_slice(), [case] if case.expects_lint == after.is_some()))
                        == (offset == 7),
                    format!("unexpected offset {offset} replay"),
                )?;
            }
        }
        fs::write(&source, &original)?;
        fs::write(&config, &document)?;
        let original_checkout = Checkout::capture(root, &root.join("target"), &[])?;
        for rationale in ["new", "another", "approved fixture substitution"] {
            let proposed = document.replace("approved fixture substitution", rationale);
            let cases = changed_at(
                &original_checkout,
                None,
                Some(&proposed),
                from_ref(trial.candidate()),
            );
            ensure(
                cases.is_ok() == (proposed == document),
                "unexpected rationale match",
            )?;
        }
        for malformed in [
            document.replace("source_blob='", "source_blob='0"),
            document.replace("source_blob='", "source_blob='ff"),
        ] {
            fs::write(&config, &malformed)?;
            let checkout = Checkout::capture(root, &root.join("target"), &[])?;
            ensure(
                matches!(
                    changed_at(
                        &checkout,
                        None,
                        Some(&malformed),
                        from_ref(trial.candidate()),
                    ),
                    Err(super::super::EquivalentError::Toml(_))
                ),
                "malformed source blob must fail TOML validation",
            )?;
        }
        for offset in [0, 1] {
            let stale = stale_source_blob(&document, offset)?;
            fs::write(&config, &stale)?;
            let checkout = Checkout::capture(root, &root.join("target"), &[])?;
            ensure(
                matches!(
                    changed_at(&checkout, None, Some(&stale), from_ref(trial.candidate())),
                    Err(super::super::EquivalentError::StaleSourceBlob { id })
                        if id == trial.candidate().id
                ),
                "stale source blob must return StaleSourceBlob",
            )?;
        }
        Ok(())
    }

    use proptest::test_runner::Config as ProptestConfig;

    proptest::proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn dylint_library_validation_matches_nonblank_nul_free_paths(
            library in "[ \t\n\0a-z0-9_./-]{0,16}",
        ) {
            let result = super::super::PolicyLint::parse(
                String::from("positive_bound"),
                Some(library.clone()),
            );
            let valid = !library.trim().is_empty() && !library.contains('\0');
            proptest::prop_assert_eq!(result.is_ok(), valid);
            if !valid {
                proptest::prop_assert!(matches!(
                    result,
                    Err(super::super::EquivalentError::InvalidDylintLibrary)
                ));
            }
        }
    }
}
