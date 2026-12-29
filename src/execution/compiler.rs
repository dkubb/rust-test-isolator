//! Attribute compiler type errors to the precise expression introduced by a mutation.

use super::harness::PackageId;
use super::{Challenge, ExecutionError};
use serde_json::{Value, json};
use std::path::Path;

/// Rust compiler error codes that represent direct structural type/operator rejection of a mutant.
pub(super) const TYPE_REJECTION_CODES: &[&str] = &[
    "E0308", "E0277", "E0599", "E0061", "E0369", "E0600", "E0433",
];

/// Exact uncoded rustc diagnostic emitted when Rust 2024 rejects `||` inside a let-chain.
const LET_CHAIN_OR_MESSAGE: &str = "`||` operators are not supported in let chain conditions";

/// Check whether raw compiler stderr reports any supported structural rejection error.
pub(super) fn has_type_rejection_line(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        if let Some((code, _)) = line
            .strip_prefix("error[")
            .and_then(|rest| rest.split_once("]:"))
        {
            return TYPE_REJECTION_CODES.contains(&code) || code == "E0080";
        }
        line.strip_prefix("error: ").is_some_and(|message| {
            message.starts_with("cannot find macro ") || message == LET_CHAIN_OR_MESSAGE
        })
    })
}

/// Prefer a real workspace-relative path over a package-relative fallback.
fn diagnostic_file(root: &Path, package: &Path, selected: &Path, spelling: &str) -> bool {
    let reported = root.join(spelling);
    if reported == selected {
        return true;
    }
    let candidate = if matches!(reported.try_exists(), Ok(false)) {
        package.join(spelling)
    } else {
        reported
    };
    candidate == selected
        || candidate
            .canonicalize()
            .is_ok_and(|resolved| resolved == selected)
}

/// Whether a compiler error code or uncoded syntax message is directly attributable on a primary span.
fn is_direct_rejection_message(code: Option<&str>, description: &str) -> bool {
    code.is_some_and(|error| TYPE_REJECTION_CODES.contains(&error))
        || (code.is_none()
            && (description.starts_with("cannot find macro ")
                || description == LET_CHAIN_OR_MESSAGE))
}

/// Collect type errors only when every compiler error points at the inserted expression.
pub(super) fn type_rejection(
    root: &Path,
    item: &Challenge,
    records: &[Value],
    selected_package: impl FnOnce() -> Result<PackageId, ExecutionError>,
) -> Result<Option<Value>, ExecutionError> {
    use crate::diagnostic_span::diagnostic_overlaps;
    let candidate = &item.candidate;
    let file = root.join(&candidate.file);
    let start = *candidate.substitution.span().start();
    let end = start
        .checked_add(candidate.substitution.replacement().len())
        .ok_or(ExecutionError::MutationEndOverflow)?;
    let edit_range = u64::try_from(start)
        .ok()
        .zip(u64::try_from(end).ok())
        .and_then(|(lo, hi)| crate::EditRange::try_new(lo, hi).ok());
    let mut evidence = Vec::new();
    let mut owner = None;
    for record in records {
        let Some(reason) = record.get("reason").and_then(Value::as_str) else {
            return Ok(None);
        };
        if reason != "compiler-message" {
            continue;
        }
        let Some(message) = record.get("message") else {
            return Ok(None);
        };
        match message.get("level").and_then(Value::as_str) {
            Some("error") => {}
            Some("warning" | "note" | "help" | "failure-note") => continue,
            _ => return Ok(None),
        }
        let Some(package_id) = record.get("package_id").and_then(Value::as_str) else {
            return Ok(None);
        };
        let Some(description) = message.get("message").and_then(Value::as_str) else {
            return Ok(None);
        };
        let code = message.pointer("/code/code").and_then(Value::as_str);
        let manifest_dir = record
            .get("manifest_path")
            .and_then(Value::as_str)
            .map(Path::new)
            .and_then(Path::parent);
        let Some(package) = manifest_dir.and_then(|directory| {
            if file.starts_with(directory) {
                return Some(directory.to_owned());
            }
            directory
                .canonicalize()
                .ok()
                .filter(|resolved| file.starts_with(resolved))
        }) else {
            return Ok(None);
        };
        let same_target = record.pointer("/target/name").and_then(Value::as_str)
            == Some(item.target_name.as_inner().as_str())
            && record
                .pointer("/target/kind")
                .and_then(Value::as_array)
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == item.target_kind.as_str()));
        let direct_span_rejection = is_direct_rejection_message(code, description)
            && message
                .get("spans")
                .and_then(Value::as_array)
                .is_some_and(|spans| {
                    spans.iter().any(|span| {
                        let site_matches = span
                            .get("file_name")
                            .and_then(Value::as_str)
                            .is_some_and(|path| diagnostic_file(root, &package, &file, path));
                        let overlaps = edit_range.is_some_and(|edit| {
                            span.get("byte_start")
                                .and_then(Value::as_u64)
                                .zip(span.get("byte_end").and_then(Value::as_u64))
                                .and_then(|(lo, hi)| crate::DiagnosticSpan::try_new(lo, hi).ok())
                                .is_some_and(|diagnostic| diagnostic_overlaps(diagnostic, edit))
                        });
                        span.get("is_primary").and_then(Value::as_bool) == Some(true)
                            && span.get("expansion").is_some_and(Value::is_null)
                            && site_matches
                            && overlaps
                    })
                });
        let const_eval_rejection = code == Some("E0080");
        let attributable = same_target && (direct_span_rejection || const_eval_rejection);
        if !attributable {
            return Ok(None);
        }
        if owner
            .replace(package_id)
            .is_some_and(|previous| previous != package_id)
        {
            return Ok(None);
        }
        evidence.push(json!({"code":code,"message":description,"spans":message.get("spans"),"package":package_id}));
    }
    let Some(diagnostic_owner) = owner else {
        return Ok(None);
    };
    Ok((diagnostic_owner == selected_package()?.as_inner()).then(|| json!(evidence)))
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "failed fixture setup or execution must fail this test"
    )]
    //! Exercise the boundary between compiler diagnostics and mutation verdicts.
    use super::{PackageId, Path, Value, json, type_rejection};
    use crate::execution::{Candidate, Challenge};
    use crate::mutation::{MutantId, MutationCampaign};
    use crate::workspace::{PackageName, SourcePath, TargetKind, TargetName};
    use crate::{EditSpan, SourceSubstitution};
    use core::slice;
    use std::sync::Arc;
    use std::{fs, io};

    /// Only well-formed error records can support structural rejection.
    #[expect(
        clippy::single_call_fn,
        reason = "keep malformed diagnostics separate from span cases"
    )]
    #[expect(clippy::expect_used, reason = "the fixture has a package ID")]
    fn rejects_malformed_records(root: &Path, item: &Challenge, record: &Value) {
        let package =
            || Ok(PackageId::try_new("member".to_owned()).expect("valid fixture package ID"));
        for malformed in [
            json!({}),
            json!({"reason":false}),
            json!({"reason":"compiler-message"}),
            json!({"reason":"compiler-message","message":{"level":false}}),
            json!({"reason":"compiler-message","message":{"level":"error: internal compiler error"}}),
        ] {
            assert!(matches!(
                type_rejection(root, item, &[record.clone(), malformed], package),
                Ok(None)
            ));
        }
        let mut missing_description = record.clone();
        *missing_description
            .pointer_mut("/message/message")
            .expect("fixture description") = Value::Null;
        assert!(matches!(
            type_rejection(root, item, &[record.clone(), missing_description], package),
            Ok(None)
        ));
        let mut missing_owner = record.clone();
        *missing_owner
            .get_mut("package_id")
            .expect("fixture package") = Value::Null;
        let result = type_rejection(root, item, &[missing_owner], || {
            Err(super::ExecutionError::Io(io::Error::other(
                "invalid diagnostic reached package selection",
            )))
        });
        assert!(matches!(result, Ok(None)));
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "the diagnostic fixture contains a primary span at index zero"
    )]
    fn expansion_markers(record: &Value, rejected: impl Fn(&[Value]) -> bool) {
        let mut expansion = record.clone();
        expansion["message"]["spans"][0]["expansion"] =
            json!({"macro_decl_name":"foreign!","span":{"file_name":"member/src/lib.rs"}});
        assert!(!rejected(&[expansion]));
        let mut missing_expansion = record.clone();
        missing_expansion["message"]["spans"][0]
            .as_object_mut()
            .expect("diagnostic span")
            .remove("expansion");
        assert!(!rejected(&[missing_expansion]));
    }

    /// A workspace source takes precedence over a same-named package-relative path.
    #[expect(
        clippy::indexing_slicing,
        reason = "the workspace fixture contains a primary span at index zero"
    )]
    fn workspace_path(item: &Challenge, record: &Value) {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().expect("workspace");
        let physical_workspace = directory.path().canonicalize().expect("physical workspace");
        let workspace = physical_workspace.as_path();
        let root_source = workspace.join("src/lib.rs");
        let member = workspace.join("member");
        fs::create_dir_all(workspace.join("src")).expect("root sources");
        fs::create_dir_all(member.join("src")).expect("member sources");
        fs::write(member.join("src/lib.rs"), "member").expect("selected source");
        let mut collision = record.clone();
        collision["manifest_path"] = json!(member.join("Cargo.toml"));
        let from_workspace = |sample: &Value| {
            type_rejection(workspace, item, slice::from_ref(sample), || {
                Ok(PackageId::try_new("member".to_owned()).expect("valid fixture package ID"))
            })
            .expect("workspace diagnostic")
            .is_some()
        };
        assert!(from_workspace(&collision));
        fs::write(root_source, "root").expect("workspace source at the same relative path");
        assert!(!from_workspace(&collision));
        collision["message"]["spans"][0]["file_name"] = json!("member/src/lib.rs");
        assert!(from_workspace(&collision));
        let alias = workspace.join("package-alias");
        symlink(&member, &alias).expect("package alias");
        collision["manifest_path"] = json!(alias.join("Cargo.toml"));
        collision["message"]["spans"][0]["file_name"] = json!(alias.join("src/lib.rs"));
        assert!(from_workspace(&collision));
        collision["message"]["spans"][0]["file_name"] = json!(workspace.join("src/lib.rs"));
        assert!(!from_workspace(&collision));
    }

    /// Check each diagnostic dimension across both forms of workspace-relative filenames.
    #[expect(
        clippy::indexing_slicing,
        clippy::too_many_lines,
        reason = "the diagnostic fixtures contain a primary span at index zero and exercise all diagnostic dimensions together"
    )]
    pub(super) fn check(start: u16, length: u8) {
        let root = Path::new("/fixture");
        let end = start
            .checked_add(u16::from(length))
            .expect("bounded fixture");
        let start_offset = usize::from(start);
        let original_end = start_offset
            .checked_add("prior".len())
            .expect("bounded original fixture");
        let item = Challenge {
            candidate: Candidate {
                id: MutantId::try_new("mutation".to_owned()).expect("valid fixture mutant ID"),
                campaign: MutationCampaign::Rust,
                package: PackageName::try_new("member".to_owned()).expect("fixture package"),
                file: SourcePath::try_new("member/src/lib.rs".to_owned()).expect("fixture path"),
                function: Some("choose".into()),
                substitution: Arc::new(
                    SourceSubstitution::try_new(
                        EditSpan::try_new(start_offset, original_end).expect("fixture span"),
                        "prior".into(),
                        "x".repeat(usize::from(length)),
                    )
                    .expect("fixture substitution"),
                ),
            },
            external_property_prefixes: Vec::new(),
            external_property_target: None,
            external_unit_prefixes: Vec::new(),
            external_unit_target: None,
            target_kind: TargetKind::Lib,
            target_name: TargetName::try_new("member".to_owned()).expect("fixture target"),
            unit_prefixes: Vec::new(),
            property_prefixes: Vec::new(),
            verus_verified: false,
        };
        let record = json!({"reason":"compiler-message","manifest_path":"/fixture/member/Cargo.toml",
            "package_id":"member","target":{"name":"member","kind":["lib"]},"message":{"level":"error","code":{"code":"E0308"},"message":"type mismatch",
            "spans":[{"expansion":null,"is_primary":true,"file_name":"src/lib.rs","byte_start":start,"byte_end":end}]}});
        let rejected = |rows: &[Value]| {
            type_rejection(root, &item, rows, || {
                Ok(PackageId::try_new("member".to_owned()).expect("valid fixture package ID"))
            })
            .expect("well-formed challenge")
            .is_some()
        };
        assert!(!rejected(&[]));
        rejects_malformed_records(root, &item, &record);
        let left = start.checked_sub(1).expect("nonzero fixture");
        let right = end.checked_add(1).expect("bounded fixture");
        for file in [
            "src/lib.rs",
            "member/src/lib.rs",
            "/fixture/member/src/lib.rs",
            "src/other.rs",
        ] {
            for lo in [left, start, end, right] {
                for hi in [left, start, end, right] {
                    let mut sample = record.clone();
                    let span = &mut sample["message"]["spans"][0];
                    span["byte_start"] = json!(lo);
                    span["byte_end"] = json!(hi);
                    span["file_name"] = json!(file);
                    let overlaps = if length == 0 {
                        (lo..hi).contains(&start)
                    } else {
                        (start..end).any(|byte| (lo..hi).contains(&byte))
                    };
                    assert_eq!(
                        rejected(&[sample]),
                        overlaps && file != "src/other.rs",
                        "{file} {lo}..{hi}"
                    );
                }
            }
        }
        if length == 0 {
            return;
        }
        for (pointer, value) in [
            ("/reason", "compiler-artifact"),
            ("/manifest_path", "/elsewhere/Cargo.toml"),
            ("/target/name", "wrong"),
            ("/package_id", "dependency"),
            ("/message/level", "warning"),
            ("/message/code/code", "E0001"),
        ] {
            let mut wrong = record.clone();
            *wrong.pointer_mut(pointer).expect("fixture field exists") = json!(value);
            assert!(!rejected(&[wrong.clone()]));
            assert_eq!(
                rejected(&[record.clone(), wrong]),
                matches!(pointer, "/reason" | "/message/level")
            );
        }
        workspace_path(&item, &record);
        let mut multiple = record.clone();
        multiple["target"]["kind"] = json!(["cdylib", "lib"]);
        assert!(rejected(&[multiple]));
        for different in [json!(["bin"]), json!([]), Value::Null] {
            let mut other_target = record.clone();
            other_target["target"]["kind"] = different;
            assert!(!rejected(&[other_target.clone()]));
            assert!(!rejected(&[record.clone(), other_target]));
        }
        expansion_markers(&record, rejected);
        let mut secondary = record.clone();
        secondary["message"]["spans"][0]["is_primary"] = json!(false);
        assert!(!rejected(&[secondary]));
        for code in super::TYPE_REJECTION_CODES {
            let mut variant = record.clone();
            variant["message"]["code"]["code"] = json!(code);
            assert!(rejected(&[variant.clone()]), "{code}");
            assert!(rejected(&[record.clone(), variant]), "{code}");
        }
        let mut let_chain = record;
        let_chain["message"]["code"] = Value::Null;
        let_chain["message"]["message"] =
            json!("`||` operators are not supported in let chain conditions");
        assert!(rejected(&[let_chain.clone()]));
        let_chain["message"]["spans"][0]["file_name"] = json!("src/other.rs");
        assert!(!rejected(&[let_chain]));
    }

    /// Exercise `has_type_rejection_line` across all supported codes and rejected shapes.
    pub(super) fn rejection_lines(detail: &str) {
        use super::{TYPE_REJECTION_CODES, has_type_rejection_line};

        for code in TYPE_REJECTION_CODES {
            assert!(
                has_type_rejection_line(&format!("note: preamble\nerror[{code}]: {detail}\n")),
                "{code}"
            );
            assert!(!has_type_rejection_line(&format!(
                "warning[{code}]: {detail}"
            )));
            assert!(!has_type_rejection_line(&format!("error[{code}] {detail}")));
        }
        assert!(has_type_rejection_line(&format!("error[E0080]: {detail}")));
        assert!(has_type_rejection_line(
            "error: cannot find macro `missing` in this scope"
        ));
        assert!(has_type_rejection_line(
            "error: `||` operators are not supported in let chain conditions"
        ));
        assert!(!has_type_rejection_line(&format!("error[E0001]: {detail}")));
        assert!(!has_type_rejection_line(detail));
    }
}

#[cfg(test)]
mod tests {
    //! Fixed type-attribution counterexamples.
    mod has_type_rejection_line {
        //! Supported compiler error codes match only exact `error[CODE]:` lines.
        #[test]
        fn matches_only_supported_error_codes() {
            super::super::test_support::rejection_lines("mismatched types");
        }
    }

    mod type_rejection {
        //! Adjacent and overlapping intervals.
        #[test]
        fn fixed_witnesses() {
            for length in [0, 1, 7] {
                super::super::test_support::check(9, length);
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    #![expect(
        clippy::unseparated_literal_suffix,
        reason = "the generated ranges specify input widths"
    )]
    //! Type-attribution properties over varying positions and widths.
    mod has_type_rejection_line {
        //! Line matching stays exact across arbitrary diagnostic messages.
        proptest::proptest! {
            #![proptest_config(super::super::super::test_support::cases(8))]
            #[test]
            fn arbitrary_detail(detail in "[a-z0-9 _:-]{0,32}") {
                super::super::test_support::rejection_lines(&detail);
            }
        }
    }

    mod type_rejection {
        //! Position independence for each diagnostic class.
        proptest::proptest! {
            #![proptest_config(super::super::super::test_support::cases(8))]
            #[test]
            fn translation_and_width(start in 1u16..5000, length in 0u8..32) {
                for width in [0,1,length] { super::super::test_support::check(start,width); }
            }
        }
    }
}
