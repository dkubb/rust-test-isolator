//! Fixed boundary cases for the original and mutated lint builds.

#![expect(
    clippy::inline_modules,
    reason = "module names bind test evidence to its public operation"
)]

mod rule {
    mod try_from {
        mod raw_rule {
            #![expect(
                clippy::expect_used,
                reason = "fixed valid identifiers construct RawRule conversion fixtures"
            )]
            use crate::checkout::GitBlobId;
            use crate::equivalent::{EquivalentError, RawRule, Rule};
            use crate::mutation::{CandidateError, MutantId};
            use crate::workspace::SourcePath;

            fn sample_raw(
                start: usize,
                original: &str,
                replacement: &str,
                justification: &str,
                lint: &str,
                dylint_library: Option<&str>,
            ) -> RawRule {
                RawRule {
                    dylint_library: dylint_library.map(str::to_owned),
                    file: SourcePath::try_new("src/lib.rs".to_owned()).expect("valid path"),
                    id: MutantId::try_new("M1".to_owned()).expect("valid id"),
                    justification: justification.to_owned(),
                    lint: lint.to_owned(),
                    original: original.to_owned(),
                    replacement: replacement.to_owned(),
                    source_blob: GitBlobId::try_new("a".repeat(40)).expect("valid blob"),
                    start,
                }
            }

            #[test]
            fn converts_valid_clippy_rule_preserving_every_field() {
                let raw = sample_raw(
                    10,
                    "a == true",
                    "a",
                    "equivalent logic",
                    "clippy::bool_comparison",
                    None,
                );

                let rule = Rule::try_from(raw).expect("clippy ok");

                assert_eq!(rule.id.as_inner(), "M1");
                assert_eq!(rule.file.as_inner(), "src/lib.rs");
                assert_eq!(rule.source_blob.as_inner(), &"a".repeat(40));
                assert_eq!(rule.substitution.span().range(), 10..19);
                assert_eq!(rule.substitution.original(), "a == true");
                assert_eq!(rule.substitution.replacement(), "a");
                assert_eq!(rule.justification.as_inner(), "equivalent logic");
                assert_eq!(rule.lint.code(), "clippy::bool_comparison");
                assert_eq!(rule.lint.dylint_library(), None);
            }

            #[test]
            fn converts_valid_dylint_rule_preserving_every_field() {
                let raw = sample_raw(
                    10,
                    "a == true",
                    "a",
                    "equivalent logic",
                    "custom_lint",
                    Some("/opt/libcustom.so"),
                );

                let rule = Rule::try_from(raw).expect("dylint ok");

                assert_eq!(rule.id.as_inner(), "M1");
                assert_eq!(rule.file.as_inner(), "src/lib.rs");
                assert_eq!(rule.source_blob.as_inner(), &"a".repeat(40));
                assert_eq!(rule.substitution.span().range(), 10..19);
                assert_eq!(rule.substitution.original(), "a == true");
                assert_eq!(rule.substitution.replacement(), "a");
                assert_eq!(rule.justification.as_inner(), "equivalent logic");
                assert_eq!(rule.lint.code(), "custom_lint");
                assert_eq!(rule.lint.dylint_library(), Some("/opt/libcustom.so"));
            }

            #[test]
            fn decodes_valid_multibyte_substitution() {
                let raw = sample_raw(
                    7,
                    "caf\u{e9}",
                    "cafe",
                    "reviewed",
                    "clippy::bool_comparison",
                    None,
                );

                let rule = Rule::try_from(raw).expect("multibyte substitution ok");

                assert_eq!(rule.substitution.span().range(), 7..12);
                assert_eq!(rule.substitution.original(), "caf\u{e9}");
                assert_eq!(rule.substitution.replacement(), "cafe");
            }

            #[test]
            fn rejects_empty_original_fragment() {
                let raw = sample_raw(7, "", "x", "reviewed", "clippy::bool_comparison", None);

                let result = Rule::try_from(raw);

                assert!(matches!(
                    result,
                    Err(EquivalentError::Candidate(
                        CandidateError::InvalidByteSpan {
                            start: 7,
                            end: 7,
                            id,
                        }
                    )) if id.as_inner() == "M1"
                ));
            }

            #[test]
            fn rejects_unchanged_substitution() {
                let raw = sample_raw(7, "abc", "abc", "reviewed", "clippy::bool_comparison", None);

                let result = Rule::try_from(raw);

                assert!(matches!(
                    result,
                    Err(EquivalentError::Candidate(
                        CandidateError::Unchanged { id }
                    )) if id.as_inner() == "M1"
                ));
            }

            #[test]
            fn rejects_overflowed_byte_span() {
                let raw = sample_raw(
                    usize::MAX,
                    "a",
                    "b",
                    "reviewed",
                    "clippy::bool_comparison",
                    None,
                );

                let result = Rule::try_from(raw);

                assert!(matches!(
                    result,
                    Err(EquivalentError::SpanOverflow {
                        id,
                        len: 1,
                        start: usize::MAX,
                    }) if id.as_inner() == "M1"
                ));
            }

            #[test]
            fn rejects_unprefixed_clippy_lint() {
                let raw = sample_raw(10, "a == true", "a", "reviewed", "bool_comparison", None);

                let result = Rule::try_from(raw);

                assert!(matches!(result, Err(EquivalentError::ExpectedClippyLint)));
            }

            #[test]
            fn rejects_invalid_lint_segment() {
                let raw = sample_raw(10, "a == true", "a", "reviewed", "clippy::BadLint", None);

                let result = Rule::try_from(raw);

                assert!(matches!(
                    result,
                    Err(EquivalentError::InvalidPolicyLintName { source })
                        if !source.to_string().is_empty()
                ));
            }

            #[test]
            fn rejects_blank_dylint_library() {
                let raw = sample_raw(10, "a == true", "a", "reviewed", "custom_lint", Some("   "));

                let result = Rule::try_from(raw);

                assert!(matches!(result, Err(EquivalentError::InvalidDylintLibrary)));
            }

            #[test]
            fn rejects_nul_dylint_library() {
                let raw = sample_raw(
                    10,
                    "a == true",
                    "a",
                    "reviewed",
                    "custom_lint",
                    Some("/opt/a\0b.so"),
                );

                let result = Rule::try_from(raw);

                assert!(matches!(result, Err(EquivalentError::InvalidDylintLibrary)));
            }

            #[test]
            fn rejects_empty_justification() {
                let raw = sample_raw(7, "abc", "aXc", "", "clippy::bool_comparison", None);

                let result = Rule::try_from(raw);

                assert!(matches!(
                    result,
                    Err(EquivalentError::MissingJustification { id }) if id.as_inner() == "M1"
                ));
            }

            #[test]
            fn rejects_ascii_whitespace_justification() {
                let raw = sample_raw(7, "abc", "aXc", " \t\r\n", "clippy::bool_comparison", None);

                let result = Rule::try_from(raw);

                assert!(matches!(
                    result,
                    Err(EquivalentError::MissingJustification { id }) if id.as_inner() == "M1"
                ));
            }

            #[test]
            fn rejects_unicode_whitespace_justification() {
                let raw = sample_raw(
                    7,
                    "abc",
                    "aXc",
                    "\u{00a0}\u{2003}",
                    "clippy::bool_comparison",
                    None,
                );

                let result = Rule::try_from(raw);

                assert!(matches!(
                    result,
                    Err(EquivalentError::MissingJustification { id }) if id.as_inner() == "M1"
                ));
            }

            #[test]
            fn preserves_multiline_unicode_justification() {
                let raw = sample_raw(
                    7,
                    "abc",
                    "aXc",
                    "caf\u{e9}\nline 2",
                    "clippy::bool_comparison",
                    None,
                );

                let rule = Rule::try_from(raw).expect("multiline unicode justification ok");

                assert_eq!(rule.justification.as_inner(), "caf\u{e9}\nline 2");
            }
        }
    }
}

mod baseline {
    use super::super::test_support::{TestResult, Trial, ensure};
    use crate::mutation::CandidateError;
    use core::slice::from_ref;
    use serde_json::json;
    use std::fs;

    #[test]
    fn uses_the_selected_repository_for_each_hook_override() -> TestResult {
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
    fn requires_the_original_selected_package_and_target() -> TestResult {
        let mut trial = Trial::new()?;
        let artifact = trial.artifact();
        trial.reply(from_ref(&artifact), 0, true)?;
        trial.baseline()?;
        ensure(
            trial.receipt()?["package_id"] == "subject-id",
            "expected subject-id package",
        )?;
        let args = fs::read_to_string(trial.root().join("arguments"))?;
        ensure(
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
                    "--remap-path-scope=macro,debuginfo,coverage,object",
                ],
            "unexpected clippy arguments",
        )?;
        let mut elsewhere = artifact.clone();
        elsewhere["target"]["kind"] = json!(["bin"]);
        trial.reply(&[elsewhere], 0, true)?;
        ensure(trial.baseline().is_err(), "expected bin target rejection")?;
        let mut error = trial.diagnostic();
        error["message"]["code"]["code"] = json!("some_other_error");
        trial.reply(&[artifact, error], 0, true)?;
        ensure(trial.baseline().is_err(), "expected baseline lint error")?;
        trial.reply(&[trial.artifact()], 0, true)?;
        let source = trial.root().join("src/lib.rs");
        let original = fs::read(&source)?;
        fs::write(&source, "prefix abc revised")?;
        ensure(trial.baseline().is_err(), "expected revised source failure")?;
        fs::write(source, original)?;
        trial.claim_original("def")?;
        ensure(
            matches!(
                trial.baseline(),
                Err(super::super::EquivalentError::ClaimSourceMismatch { id }) if id.as_inner() == "M1"
            ),
            "expected ClaimSourceMismatch for M1",
        )?;
        trial.claim_original("abc")?;
        trial.substitute("abc")?;
        ensure(
            matches!(
                trial.baseline(),
                Err(super::super::EquivalentError::Candidate(
                    CandidateError::Unchanged { id }
                )) if id.as_inner() == "M1"
            ),
            "expected CandidateError::Unchanged for M1",
        )?;
        Ok(())
    }

    #[test]
    fn rejects_stale_policy_substitution_with_stale_claim_error() -> TestResult {
        let trial = Trial::new()?;
        let policy_path = trial.root().join(".rti-equivalents.toml");
        let stale =
            fs::read_to_string(&policy_path)?.replace("replacement='aXc'", "replacement='aYc'");
        fs::write(&policy_path, stale)?;

        let result = trial.baseline();

        let Err(err) = result else {
            return Err("expected StaleClaim error".into());
        };
        ensure(
            err.to_string() == "stale equivalence claim for M1",
            format!("unexpected error message: {err}"),
        )?;
        ensure(
            matches!(
                err,
                super::super::EquivalentError::StaleClaim { id } if id.as_inner() == "M1"
            ),
            "expected StaleClaim variant for M1",
        )
    }

    #[test]
    fn interrupts_equivalent_lint_command_without_spawning_when_latched() -> TestResult {
        use crate::checkout::CheckoutError;
        use crate::equivalent::{EquivalentError, Invocation, run_with_interrupt};
        use core::sync::atomic::AtomicBool;
        use std::path::Path;

        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("should-not-run");
        let invocation = Invocation {
            arguments: vec![
                String::from("-c"),
                String::from(": > \"$1\""),
                String::from("_"),
                marker.to_string_lossy().into_owned(),
            ],
            dylint_flags: None,
        };
        let latched = AtomicBool::new(true);
        let outcome = run_with_interrupt(
            dir.path(),
            Path::new("/bin/sh"),
            dir.path(),
            "interrupted",
            &invocation,
            Some(&latched),
        );
        ensure(
            matches!(
                outcome,
                Err(EquivalentError::Checkout(CheckoutError::Interrupted))
            ),
            "latched interrupt must fail closed with CheckoutError::Interrupted",
        )?;
        ensure(
            !marker.exists(),
            "command must not execute when interrupted",
        )
    }

    #[test]
    fn public_baseline_inherits_caller_process_group_on_sigterm() -> TestResult {
        super::super::test_support::assert_public_sigterm_terminates_cargo(
            "equivalent::test_support::probe_public_baseline_inherits_caller_process_group",
        )
    }
}

mod baseline_with_interrupt {
    use super::super::EquivalentError;
    use super::super::test_support::{TestResult, Trial, ensure};
    use crate::checkout::CheckoutError;
    use core::sync::atomic::AtomicBool;
    use serde_json::json;
    use std::fs;

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn forwards_latched_interrupt_and_enforces_baseline_contract() -> TestResult {
        let trial = Trial::new()?;
        trial.reply(&[trial.artifact()], 0, true)?;
        let err = trial.baseline_with_interrupt(&AtomicBool::new(true));
        ensure(
            matches!(
                err,
                Err(EquivalentError::Checkout(CheckoutError::Interrupted))
            ),
            "latched baseline_with_interrupt must return CheckoutError::Interrupted",
        )?;
        ensure(
            !trial
                .root()
                .join("evidence/M1.policy-original.json")
                .exists(),
            "interrupted baseline must not write baseline receipt",
        )?;
        let unlatched = AtomicBool::new(false);
        trial.baseline_with_interrupt(&unlatched)?;
        ensure(
            trial
                .root()
                .join("evidence/M1.policy-original.json")
                .exists(),
            "unlatched baseline_with_interrupt must write baseline receipt",
        )?;

        let mut no_manifest = trial.artifact();
        no_manifest["manifest_path"] = json!(null);
        trial.reply(&[no_manifest], 0, true)?;
        ensure(
            matches!(
                trial.baseline_with_interrupt(&unlatched),
                Err(EquivalentError::MissingCargoManifestPath)
            ),
            "missing manifest_path must return MissingCargoManifestPath",
        )?;

        let mut no_pkg = trial.artifact();
        no_pkg["package_id"] = json!(null);
        trial.reply(&[no_pkg], 0, true)?;
        ensure(
            matches!(
                trial.baseline_with_interrupt(&unlatched),
                Err(EquivalentError::MissingCargoPackageId)
            ),
            "missing package_id must return MissingCargoPackageId",
        )?;

        trial.reply(&[], 0, true)?;
        ensure(
            matches!(
                trial.baseline_with_interrupt(&unlatched),
                Err(EquivalentError::AmbiguousOrAbsentPackage)
            ),
            "absent package must return AmbiguousOrAbsentPackage",
        )?;

        fs::write(
            trial.root().join(".rti-equivalents.toml"),
            "equivalent=[]\n",
        )?;
        trial.baseline_with_interrupt(&unlatched)?;
        Ok(())
    }
}

mod check_with_interrupt {
    use super::super::EquivalentError;
    use super::super::test_support::{TestResult, Trial, ensure};
    use crate::checkout::CheckoutError;
    use core::sync::atomic::AtomicBool;
    use serde_json::json;
    use std::fs;

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn forwards_latched_interrupt_and_enforces_diagnostic_contract() -> TestResult {
        const BAD_EXIT: i32 = 2;

        let trial = Trial::new()?;
        trial.prepare()?;
        trial.reply(&[trial.artifact(), trial.diagnostic()], 101, false)?;
        let err = trial.check_with_interrupt(&AtomicBool::new(true));
        ensure(
            matches!(
                err,
                Err(EquivalentError::Checkout(CheckoutError::Interrupted))
            ),
            "latched check_with_interrupt must return CheckoutError::Interrupted",
        )?;
        let unlatched = AtomicBool::new(false);
        let evidence = trial.check_with_interrupt(&unlatched)?;
        ensure(
            evidence.is_some(),
            "unlatched check_with_interrupt must return equivalence evidence",
        )?;

        // Exit 0 with compiler error -> LintSucceededWithErrors.
        trial.reply(&[trial.diagnostic()], 0, true)?;
        ensure(
            matches!(
                trial.check_with_interrupt(&unlatched),
                Err(EquivalentError::LintSucceededWithErrors)
            ),
            "exit 0 with error must return LintSucceededWithErrors",
        )?;

        // Unexpected non-zero exit code -> UnexpectedLintExit.
        trial.reply(&[trial.diagnostic()], BAD_EXIT, false)?;
        ensure(
            matches!(
                trial.check_with_interrupt(&unlatched),
                Err(EquivalentError::UnexpectedLintExit { code }) if code == BAD_EXIT
            ),
            "exit 2 must return UnexpectedLintExit",
        )?;

        // Expected non-zero exit without compiler error -> LintFailedWithoutError.
        trial.reply(&[], 101, false)?;
        ensure(
            matches!(
                trial.check_with_interrupt(&unlatched),
                Err(EquivalentError::LintFailedWithoutError)
            ),
            "exit 101 without error must return LintFailedWithoutError",
        )?;

        // Error diagnostic lacking manifest_path -> InvalidLintManifest.
        let mut missing_manifest = trial.diagnostic();
        missing_manifest["manifest_path"] = json!(null);
        trial.reply(&[missing_manifest], 101, false)?;
        ensure(
            matches!(
                trial.check_with_interrupt(&unlatched),
                Err(EquivalentError::InvalidLintManifest)
            ),
            "missing diagnostic manifest_path must return InvalidLintManifest",
        )?;

        // Policy configuration drift between baseline and check -> PolicyConfigurationChanged.
        let policy_path = trial.root().join(".rti-equivalents.toml");
        let original_policy = fs::read_to_string(&policy_path)?;
        fs::write(
            &policy_path,
            original_policy.replace("approved fixture substitution", "edited after baseline"),
        )?;
        ensure(
            matches!(
                trial.check_with_interrupt(&unlatched),
                Err(EquivalentError::PolicyConfigurationChanged { id }) if id.as_inner() == "M1"
            ),
            "policy drift must return PolicyConfigurationChanged",
        )?;

        // Claim disappears after baseline -> ClaimDisappeared; removing baseline -> Ok(None).
        fs::write(&policy_path, "equivalent=[]\n")?;
        ensure(
            matches!(
                trial.check_with_interrupt(&unlatched),
                Err(EquivalentError::ClaimDisappeared { id }) if id.as_inner() == "M1"
            ),
            "removed policy after baseline must return ClaimDisappeared",
        )?;
        fs::remove_file(trial.root().join("evidence/M1.policy-original.json"))?;
        ensure(
            trial.check_with_interrupt(&unlatched)?.is_none(),
            "absent policy and baseline must return Ok(None)",
        )
    }
}

mod check {
    use super::super::EquivalentError;
    use super::super::test_support::{TestResult, Trial, ensure};
    use core::slice::from_ref;
    use serde_json::json;
    use std::fs;

    #[test]
    fn requests_source_paths_from_the_dylint_driver() -> TestResult {
        let flags = Trial::new()?.dylint_flags("positive_bound")?;
        ensure(
            flags
                .ends_with(" -D positive_bound --remap-path-scope=macro,debuginfo,coverage,object"),
            "missing dylint flags suffix",
        )?;
        Ok(())
    }

    #[test]
    fn the_workspace_source_owns_its_reported_name() -> TestResult {
        let trial = Trial::new()?;
        let diagnostic = trial.member_diagnostic()?;
        trial.reply(from_ref(&diagnostic), 101, false)?;
        ensure(trial.check()?.is_some(), "expected member lint evidence")?;
        fs::write(trial.root().join("lib.rs"), "dependency macro")?;
        ensure(trial.check().is_err(), "expected shadowed root path error")?;
        Ok(())
    }

    #[test]
    fn accepts_the_reviewed_replacement_only_on_its_original_file() -> TestResult {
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
            ensure(
                matches!(
                    trial.check(),
                    Err(EquivalentError::AppliedSourceDiffers { id }) if id.as_inner() == "M1"
                ),
                "expected AppliedSourceDiffers for M1",
            )?;
        }
        fs::write(path, "prefix aXc suffix")?;
        ensure(trial.check()?.is_some(), "expected evidence on valid edit")?;
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn attributes_suffix_deletion_to_the_retained_expression() -> TestResult {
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
            ensure(
                trial.check().is_ok_and(|evidence| evidence.is_some()) == expected,
                format!("unexpected attribution for {lo}..{hi}"),
            )?;
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn contains_the_deletion_site() -> TestResult {
        let mut trial = Trial::new()?;
        trial.delete_middle()?;
        let cases: [(u64, u64, bool); 4] =
            [(7, 8, false), (8, 8, false), (8, 9, true), (9, 10, false)];
        for (lo, hi, expected) in cases {
            let mut message = trial.diagnostic();
            message["message"]["spans"][0]["byte_start"] = json!(lo);
            message["message"]["spans"][0]["byte_end"] = json!(hi);
            trial.reply(&[message], 101, false)?;
            ensure(
                trial.check().is_ok_and(|evidence| evidence.is_some()) == expected,
                format!("unexpected deletion attribution for {lo}..{hi}"),
            )?;
        }

        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn credits_only_matching_diagnostics_on_the_edited_bytes() -> TestResult {
        let trial = Trial::new()?;
        trial.prepare()?;
        let good = trial.diagnostic();
        trial.reply(from_ref(&good), 101, false)?;
        let evidence = trial.check()?.ok_or("missing policy evidence")?;
        ensure(
            evidence["justification"] == "approved fixture substitution",
            "justification mismatch",
        )?;
        ensure(
            evidence["baseline"]["configuration"]["policy_blob"]
                .as_str()
                .is_some_and(|blob| blob.len() == 64),
            "policy_blob must be SHA-256",
        )?;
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
            *wrong.pointer_mut(pointer).ok_or("bad fixture")? = value;
            trial.reply(&[wrong], 101, false)?;
            ensure(trial.check().is_err(), pointer)?;
        }
        let boundaries: [(u64, u64); 2] = [(7, 8), (9, 10)];
        for (lo, hi) in boundaries {
            let mut adjacent = good.clone();
            adjacent["message"]["spans"][0]["byte_start"] = json!(lo);
            adjacent["message"]["spans"][0]["byte_end"] = json!(hi);
            trial.reply(&[adjacent], 101, false)?;
            ensure(trial.check().is_err(), format!("adjacent {lo}..{hi}"))?;
        }
        trial.reply(&[], 0, true)?;
        ensure(trial.check()?.is_none(), "expected no lint evidence")?;
        fs::write(
            trial.root().join(".rti-equivalents.toml"),
            "equivalent=[]\n",
        )?;
        ensure(
            matches!(
                trial.check(),
                Err(EquivalentError::ClaimDisappeared { id }) if id.as_inner() == "M1"
            ),
            "expected ClaimDisappeared for M1",
        )?;
        Ok(())
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "JSON field lookup returns null for absent fields"
    )]
    fn serializes_non_blank_unicode_justification_in_evidence_json() -> TestResult {
        let trial = Trial::new()?;
        let policy_path = trial.root().join(".rti-equivalents.toml");
        let multiline = "caf\u{e9} equivalence\nverified by clippy";
        let updated = fs::read_to_string(&policy_path)?.replace(
            "justification='approved fixture substitution'",
            &format!("justification={multiline:?}"),
        );
        fs::write(&policy_path, updated)?;
        trial.prepare()?;
        trial.reply(from_ref(&trial.diagnostic()), 101, false)?;

        let evidence = trial.check()?.ok_or("missing policy evidence")?;

        ensure(
            evidence["justification"] == json!(multiline),
            format!("unexpected serialized justification: {evidence}"),
        )
    }

    #[test]
    fn public_check_inherits_caller_process_group_on_sigterm() -> TestResult {
        super::super::test_support::assert_public_sigterm_terminates_cargo(
            "equivalent::test_support::probe_public_check_inherits_caller_process_group",
        )
    }
}

mod changed {
    use super::super::changed;
    use crate::equivalent::test_support::{TestResult, Trial, ensure};
    use core::slice::from_ref;
    use std::fs;

    #[test]
    fn replays_the_exact_claim_on_addition_replacement_and_removal() -> TestResult {
        let trial = Trial::new()?;
        let document = fs::read_to_string(trial.root().join(".rti-equivalents.toml"))?;
        let revised = document.replace("approved fixture substitution", "revised argument");
        let candidate = trial.candidate();
        let live = from_ref(candidate);
        for (before, after, expects) in [
            (None, Some(document.as_str()), true),
            (Some(document.as_str()), Some(revised.as_str()), true),
            (Some(document.as_str()), None, false),
        ] {
            let cases = changed(trial.root(), before, after, after, live)?;
            let [case] = <[_; 1]>::try_from(cases)
                .map_err(|unexpected| format!("expected one replay, found {}", unexpected.len()))?;
            ensure(
                case.candidate.id == candidate.id && case.expects_lint == expects,
                "unexpected replay case",
            )?;
        }
        ensure(
            changed(
                trial.root(),
                Some(&document),
                Some(&document),
                Some(&document),
                live,
            )
            .is_err(),
            "unchanged policy must fail",
        )?;
        ensure(
            changed(trial.root(), None, Some(&document), None, live).is_err(),
            "working policy mismatch must fail",
        )?;
        ensure(
            changed(trial.root(), None, Some(&document), Some(&document), &[]).is_err(),
            "missing mutant must fail",
        )?;
        let mut invalid = candidate.clone();
        invalid.substitution =
            super::super::alloc::sync::Arc::new(crate::SourceSubstitution::try_new(
                *candidate.substitution.span(),
                "def".to_owned(),
                candidate.substitution.replacement().clone(),
            )?);
        let forged = document.replace("abc", "def");
        ensure(
            changed(
                trial.root(),
                None,
                Some(&forged),
                Some(&forged),
                from_ref(&invalid),
            )
            .is_err(),
            "forged original must fail",
        )?;
        let stale = document.replace("start=7", "start=8");
        ensure(
            changed(
                trial.root(),
                Some(&stale),
                Some(&document),
                Some(&document),
                live,
            )
            .is_err(),
            "stale prior rule must fail",
        )?;
        let duplicate = format!("{document}\n{document}");
        ensure(
            changed(trial.root(), None, Some(&duplicate), Some(&duplicate), live).is_err(),
            "duplicate policy ID must fail",
        )?;
        // Malformed pre-existing `before` rules (blank justification or bad lint) can be fixed or removed.
        for malformed_before in [
            document.replace("approved fixture substitution", "   "),
            document.replace("clippy::bool_comparison", "not_clippy"),
        ] {
            let fixed = changed(
                trial.root(),
                Some(&malformed_before),
                Some(&document),
                Some(&document),
                live,
            )?;
            ensure(
                matches!(fixed.as_slice(), [case] if case.expects_lint),
                "fixing malformed before rule must produce a lint replay case",
            )?;
            let removed = changed(trial.root(), Some(&malformed_before), None, None, live)?;
            ensure(
                matches!(removed.as_slice(), [case] if !case.expects_lint),
                "removing malformed before rule must produce a non-lint replay case",
            )?;
        }
        Ok(())
    }

    #[test]
    fn rejects_active_replay_substitution_mismatch() -> TestResult {
        let trial = Trial::new()?;
        let document = fs::read_to_string(trial.root().join(".rti-equivalents.toml"))?;
        let active_mismatch = document.replace("replacement='aXc'", "replacement='aYc'");
        let live = from_ref(trial.candidate());

        let result = changed(
            trial.root(),
            None,
            Some(&active_mismatch),
            Some(&active_mismatch),
            live,
        );

        ensure(
            matches!(
                result,
                Err(super::super::EquivalentError::ReviewedSubstitutionMismatch { id })
                    if id.as_inner() == "M1"
            ),
            "active replay mismatch must fail with ReviewedSubstitutionMismatch for M1",
        )
    }
}

mod changed_at {
    use super::super::changed_at;
    use crate::{
        checkout::Checkout,
        equivalent::test_support::{TestResult, Trial, ensure, stale_source_blob},
    };
    use core::slice::from_ref;
    use std::fs;

    #[test]
    fn uses_the_original_blob_after_the_checkout_is_edited() -> TestResult {
        let trial = Trial::new()?;
        let root = trial.root();
        let checkout = Checkout::capture(root, &root.join("target"), &[])?;
        let document = fs::read_to_string(root.join(".rti-equivalents.toml"))?;
        let live = from_ref(trial.candidate());
        fs::write(root.join("src/lib.rs"), "later edit")?;
        let cases = changed_at(&checkout, None, Some(&document), live)?;
        ensure(
            matches!(cases.as_slice(), [case] if case.expects_lint),
            "expected one lint replay case",
        )?;
        ensure(
            changed_at(&checkout, Some(&document), None, live).is_err(),
            "removed policy mismatch must fail",
        )?;
        let revised = document.replace("approved fixture substitution", "another justification");
        ensure(
            changed_at(&checkout, None, Some(&revised), live).is_err(),
            "revised policy mismatch must fail",
        )?;
        let malformed_hash = document.replace("source_blob='", "source_blob='0");
        fs::write(root.join(".rti-equivalents.toml"), &malformed_hash)?;
        fs::write(root.join("src/lib.rs"), "prefix abc suffix")?;
        let malformed_checkout = Checkout::capture(root, &root.join("target"), &[])?;
        ensure(
            matches!(
                changed_at(&malformed_checkout, None, Some(&malformed_hash), live),
                Err(super::super::EquivalentError::Toml(_))
            ),
            "malformed source blob must fail TOML validation",
        )?;
        let stale_hash = stale_source_blob(&document, 0)?;
        fs::write(root.join(".rti-equivalents.toml"), &stale_hash)?;
        let stale_checkout = Checkout::capture(root, &root.join("target"), &[])?;
        ensure(
            matches!(
                changed_at(&stale_checkout, None, Some(&stale_hash), live),
                Err(super::super::EquivalentError::StaleSourceBlob { id }) if id.as_inner() == "M1"
            ),
            "stale source blob must return StaleSourceBlob for M1",
        )?;
        let mut invalid = trial.candidate().clone();
        invalid.substitution =
            super::super::alloc::sync::Arc::new(crate::SourceSubstitution::try_new(
                *invalid.substitution.span(),
                "xyz".to_owned(),
                invalid.substitution.replacement().clone(),
            )?);
        let forged = document.replace("abc", "xyz");
        fs::write(root.join(".rti-equivalents.toml"), &forged)?;
        let forged_checkout = Checkout::capture(root, &root.join("target"), &[])?;
        ensure(
            changed_at(&forged_checkout, None, Some(&forged), from_ref(&invalid)).is_err(),
            "forged candidate must fail",
        )?;
        Ok(())
    }

    #[test]
    fn validates_active_lints_and_allows_fixing_or_removing_historical_rules() -> TestResult {
        let trial = Trial::new()?;
        let root = trial.root();
        let document = fs::read_to_string(root.join(".rti-equivalents.toml"))?;
        let live = from_ref(trial.candidate());

        let missing_clippy_prefix = document.replace("clippy::bool_comparison", "not_clippy");
        fs::write(root.join(".rti-equivalents.toml"), &missing_clippy_prefix)?;
        let missing_prefix_checkout = Checkout::capture(root, &root.join("target"), &[])?;
        ensure(
            matches!(
                changed_at(
                    &missing_prefix_checkout,
                    None,
                    Some(&missing_clippy_prefix),
                    live
                ),
                Err(super::super::EquivalentError::ExpectedClippyLint)
            ),
            "missing clippy:: prefix must fail replay validation",
        )?;
        let bad_clippy_lint = document.replace("clippy::bool_comparison", "clippy::bad-name");
        fs::write(root.join(".rti-equivalents.toml"), &bad_clippy_lint)?;
        let bad_clippy_checkout = Checkout::capture(root, &root.join("target"), &[])?;
        ensure(
            matches!(
                changed_at(&bad_clippy_checkout, None, Some(&bad_clippy_lint), live),
                Err(super::super::EquivalentError::InvalidPolicyLintName {
                    source: super::super::LintSegmentError::InvalidChar {
                        byte_offset: 3,
                        ch: '-',
                    },
                })
            ),
            "invalid clippy lint segment must fail replay validation",
        )?;
        let bad_dylint_lint = format!(
            "{}dylint_library='rule.dylib'\n",
            document.replace("clippy::bool_comparison", "bad-dylint")
        );
        fs::write(root.join(".rti-equivalents.toml"), &bad_dylint_lint)?;
        let bad_dylint_checkout = Checkout::capture(root, &root.join("target"), &[])?;
        ensure(
            matches!(
                changed_at(&bad_dylint_checkout, None, Some(&bad_dylint_lint), live),
                Err(super::super::EquivalentError::InvalidPolicyLintName {
                    source: super::super::LintSegmentError::InvalidChar {
                        byte_offset: 3,
                        ch: '-',
                    },
                })
            ),
            "invalid dylint lint segment must fail replay validation",
        )?;
        for bad_lib in ["", "   \t", "rule\\u0000.dylib"] {
            let bad_dylint_lib = format!(
                "{}dylint_library=\"{bad_lib}\"\n",
                document.replace("clippy::bool_comparison", "positive_bound")
            );
            fs::write(root.join(".rti-equivalents.toml"), &bad_dylint_lib)?;
            let bad_lib_checkout = Checkout::capture(root, &root.join("target"), &[])?;
            ensure(
                matches!(
                    changed_at(&bad_lib_checkout, None, Some(&bad_dylint_lib), live),
                    Err(super::super::EquivalentError::InvalidDylintLibrary)
                ),
                format!("bad dylint_library `{bad_lib}` must fail replay validation"),
            )?;
        }
        let valid_dylint_lib = format!(
            "{}dylint_library='rule.dylib'\n",
            document.replace("clippy::bool_comparison", "positive_bound")
        );
        fs::write(root.join(".rti-equivalents.toml"), &valid_dylint_lib)?;
        let valid_dylint_checkout = Checkout::capture(root, &root.join("target"), &[])?;
        let valid_dylint_cases =
            changed_at(&valid_dylint_checkout, None, Some(&valid_dylint_lib), live)?;
        ensure(
            matches!(valid_dylint_cases.as_slice(), [case] if case.expects_lint),
            "valid dylint_library path must pass replay validation",
        )?;
        // Fixing or deleting a historical rule with a malformed lint name must still succeed.
        fs::write(root.join(".rti-equivalents.toml"), &document)?;
        let fixed_checkout = Checkout::capture(root, &root.join("target"), &[])?;
        let corrected = changed_at(
            &fixed_checkout,
            Some(&bad_clippy_lint),
            Some(&document),
            live,
        )?;
        ensure(
            matches!(corrected.as_slice(), [case] if case.expects_lint),
            "correcting an invalid historical lint name must produce a replay case",
        )?;
        fs::remove_file(root.join(".rti-equivalents.toml"))?;
        let removed_checkout = Checkout::capture(root, &root.join("target"), &[])?;
        let removed = changed_at(&removed_checkout, Some(&bad_clippy_lint), None, live)?;
        ensure(
            matches!(removed.as_slice(), [case] if !case.expects_lint),
            "removing an invalid historical lint name must produce a non-lint replay case",
        )?;
        Ok(())
    }
}

mod equivalent_error {
    use super::super::test_support::{TestResult, Trial, ensure};
    use super::super::{EquivalentError, LintSegmentError};
    use crate::format_error_chain;
    use crate::mutation::MutantId;
    use core::error::Error as _;
    use std::{fs, io};

    #[test]
    #[expect(clippy::expect_used, reason = "literal fixture mutant ID is valid")]
    fn formats_variants_and_transparent_sources() {
        let id = MutantId::try_new(String::from("M1")).expect("valid fixture mutant ID");
        let err = EquivalentError::AppliedSourceDiffers { id };
        assert_eq!(
            err.to_string(),
            "applied source differs from the reviewed mutation M1"
        );
        let io_err = EquivalentError::from(io::Error::new(io::ErrorKind::NotFound, "missing file"));
        assert_eq!(format_error_chain(&io_err), "missing file");
    }

    #[test]
    fn preserves_lint_segment_validation_sources_on_baseline() -> TestResult {
        let trial = Trial::new()?;
        let config_path = trial.root().join(".rti-equivalents.toml");
        let original = fs::read_to_string(&config_path)?;

        let empty_lint = original.replace("clippy::bool_comparison", "clippy::");
        fs::write(&config_path, empty_lint)?;
        let Err(empty_err) = trial.baseline() else {
            return Err("empty clippy lint segment must fail".into());
        };
        ensure(
            matches!(
                &empty_err,
                EquivalentError::InvalidPolicyLintName {
                    source: LintSegmentError::Empty,
                }
            ),
            format!("unexpected error for empty lint: {empty_err:?}"),
        )?;
        ensure(empty_err.source().is_some(), "missing source on empty lint")?;
        let empty_chain = format_error_chain(&empty_err);
        ensure(
            empty_chain == "invalid policy lint name: string must not be empty",
            format!("unexpected chain: {empty_chain}"),
        )?;
        ensure(
            empty_chain.matches("string must not be empty").count() == 1,
            format!("duplicated cause: {empty_chain}"),
        )?;

        let invalid_lint = original.replace("clippy::bool_comparison", "clippy::bad-name");
        fs::write(&config_path, invalid_lint)?;
        let Err(invalid_err) = trial.baseline() else {
            return Err("invalid clippy lint character must fail".into());
        };
        ensure(
            matches!(
                &invalid_err,
                EquivalentError::InvalidPolicyLintName {
                    source: LintSegmentError::InvalidChar {
                        byte_offset: 3,
                        ch: '-',
                    },
                }
            ),
            format!("unexpected error for invalid char: {invalid_err:?}"),
        )?;
        ensure(
            invalid_err.source().is_some(),
            "missing source on invalid char",
        )?;
        let invalid_chain = format_error_chain(&invalid_err);
        ensure(
            invalid_chain == "invalid policy lint name: invalid character '-' at byte offset 3",
            format!("unexpected chain: {invalid_chain}"),
        )?;
        ensure(
            invalid_chain
                .matches("invalid character '-' at byte offset 3")
                .count()
                == 1,
            format!("duplicated cause: {invalid_chain}"),
        )?;
        Ok(())
    }
}
