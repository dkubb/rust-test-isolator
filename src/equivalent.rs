//! Match a reviewed equivalence claim to a named lint on its original and mutated source.

#![cfg_attr(
    test,
    expect(
        clippy::self_named_module_files,
        reason = "the adapter and its scoped test modules share their owning name"
    )
)]
#![expect(
    clippy::question_mark_used,
    reason = "propagate IO, parser and diagnostic errors to the command boundary"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "keep each external protocol and its implementation together"
)]
#![expect(
    clippy::single_call_fn,
    reason = "separate Cargo execution, configuration, and attribution"
)]

use crate::checkout::GitBlobId;
use crate::mutation::{Challenge, MutantId};
use crate::workspace::{SourcePath, TargetKind};
use anyhow::{Context as _, Result, bail, ensure};
use core::str;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use vs::primitive::AsciiLowercase;
use vs::{And, AsciiDigit, CharEither, EachChar, NonEmpty, StringError, char_literal};

/// Snake-case lint identifier grammar (`[a-z0-9_]+`).
type LintSegmentRule =
    And<NonEmpty, EachChar<CharEither<AsciiLowercase, CharEither<AsciiDigit, char_literal!('_')>>>>;

vs::refinement! {
    /// Non-empty snake-case lint name segment accepted for Clippy or Dylint policy rules.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    LintSegment: String, LintSegmentRule;
    impl Display;

    /// Rejection when a lint name segment is empty or contains a character outside `[a-z0-9_]`.
    #[derive(Clone, Copy)]
    error StringError => LintSegmentError {
        /// Lint name is empty.
        StringError::Empty => Empty: "policy lint name must not be empty",
        /// Lint name contains an unsupported character.
        StringError::BadChar { offset } => BadChar {
            /// UTF-8 byte offset of the offending character.
            offset: usize,
        }: "policy lint name contains unsupported character at byte offset {offset}",
        unreachable StringError::ByteLenOutOfRange { .. }
            | StringError::CharCountOutOfRange { .. }
            | StringError::BadFirstChar
            | StringError::BadHexLength { .. },
    }
}

/// Repository policy entries accepted by the project reviewers.
const CONFIG: &str = ".rti-equivalents.toml";
/// Successful Cargo or Dylint process exit.
const SUCCESS: i32 = 0;
/// Cargo's exit code for a rejected Clippy build.
const CLIPPY_ERROR: i32 = 101;
/// Dylint's exit code for a rejected lint build.
const DYLINT_ERROR: i32 = 1;

/// Reviewed entries scoped to individual runner candidates.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policies {
    /// Approved equivalent substitutions.
    equivalent: Vec<Rule>,
}

/// A policy for one exact substitution against one exact source blob.
#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Rule {
    /// Runner candidate identifier.
    id: MutantId,
    /// Workspace-relative source path.
    file: SourcePath,
    /// Unfiltered Git blob ID of the entire original file.
    source_blob: GitBlobId,
    /// Byte offset of the original fragment.
    start: usize,
    /// Original fragment at the specified offset.
    original: String,
    /// Bytes substituted for the original fragment.
    replacement: String,
    /// Reviewed argument that all valid inputs have equivalent behavior.
    justification: String,
    /// Exact rustc JSON diagnostic code.
    lint: String,
    /// Compiled library for a Dylint rule. Clippy rules have no library.
    dylint_library: Option<PathBuf>,
}

/// Identify the literal bytes using the repository’s Git object format.
fn blob(root: &Path, path: &Path) -> Result<GitBlobId> {
    use crate::checkout::git_command;

    let result = git_command(root)
        .args(["hash-object", "--no-filters", "--"])
        .arg(path)
        .output()?;
    ensure!(
        result.status.success(),
        "cannot identify {}",
        path.display()
    );
    Ok(GitBlobId::try_new(
        String::from_utf8(result.stdout)?.trim_end().to_owned(),
    )?)
}

/// Check the original fragment and the entire file's reviewed Git identity in the live checkout.
fn matches_original(
    root: &Path,
    candidate: &super::mutation::Candidate,
    expected: &GitBlobId,
) -> Result<bool> {
    let bytes = fs::read(root.join(&candidate.file))?;
    Ok(
        bytes.get(candidate.start..candidate.end) == Some(candidate.original.as_bytes())
            && &blob(root, candidate.file.as_path())? == expected,
    )
}

/// Undo the claimed substitution in memory and compare the reconstructed file to the reviewed blob.
fn matches_applied(root: &Path, output: &Path, rule: &Rule) -> Result<bool> {
    use crate::checkout::git_command;
    use std::io::{Seek as _, Write as _};

    let bytes = fs::read(root.join(&rule.file))?;
    let Some((prefix, edited)) = bytes.split_at_checked(rule.start) else {
        return Ok(false);
    };
    let Some(suffix) = edited.strip_prefix(rule.replacement.as_bytes()) else {
        return Ok(false);
    };
    let mut original = tempfile::tempfile_in(output)?;
    original.write_all(prefix)?;
    original.write_all(rule.original.as_bytes())?;
    original.write_all(suffix)?;
    original.rewind()?;
    let result = git_command(root)
        .args(["hash-object", "--stdin"])
        .stdin(original)
        .output()?;
    ensure!(
        result.status.success(),
        "cannot identify reconstructed original"
    );
    Ok(
        GitBlobId::try_new(String::from_utf8(result.stdout)?.trim_end().to_owned())?
            == rule.source_blob,
    )
}

/// Resolve the runner candidate to at most one applicable reviewed claim.
fn policy(root: &Path, item: &Challenge) -> Result<Option<Rule>> {
    if !root.join(CONFIG).try_exists()? {
        return Ok(None);
    }
    let config: Policies = toml::from_str(&fs::read_to_string(root.join(CONFIG))?)?;
    let candidate = &item.candidate;
    let mut matching = config
        .equivalent
        .into_iter()
        .filter(|rule| rule.id == candidate.id);
    let Some(rule) = matching.next() else {
        return Ok(None);
    };
    ensure!(
        matching.next().is_none(),
        "ambiguous equivalence claim for {}",
        candidate.id
    );
    candidate.validate().map_err(anyhow::Error::msg)?;
    ensure!(
        rule.file == candidate.file
            && rule.start == candidate.start
            && rule.original == candidate.original
            && rule.replacement == candidate.replacement
            && !rule.justification.trim().is_empty(),
        "stale or unjustified equivalence claim for {}",
        candidate.id
    );
    Ok(Some(rule))
}

/// Configuration used both to run Cargo and to attest the policy baseline.
struct Invocation {
    /// Arguments accepted by Cargo and the lint driver.
    arguments: Vec<String>,
    /// Effective compiler flags supplied through Dylint's separate driver environment.
    dylint_flags: Option<String>,
}

/// Build the same Cargo command for the original and mutated target.
fn invocation(rule: &Rule, item: &Challenge) -> Result<Invocation> {
    let (mut args, name) = if let Some(lib) = rule.dylint_library.as_ref() {
        (
            vec![
                "dylint",
                "--lib-path",
                lib.to_str().context("invalid Dylint library path")?,
                "--",
            ],
            rule.lint.as_str(),
        )
    } else {
        (
            vec!["clippy"],
            rule.lint
                .strip_prefix("clippy::")
                .context("expected a named Clippy lint")?,
        )
    };
    let _segment = LintSegment::try_new(name.to_owned()).context("invalid policy lint name")?;
    args.extend([
        "--locked",
        "--message-format=json",
        "-p",
        &item.candidate.package,
    ]);
    match item.target_kind {
        TargetKind::Lib
        | TargetKind::ProcMacro
        | TargetKind::Rlib
        | TargetKind::Staticlib
        | TargetKind::Cdylib
        | TargetKind::Dylib => args.push("--lib"),
        TargetKind::Bin => args.extend(["--bin", &item.target_name]),
    }
    let dylint_flags = if rule.dylint_library.is_some() {
        use std::env;

        let configured = env::var_os("DYLINT_RUSTFLAGS").unwrap_or_default();
        let flags = configured
            .to_str()
            .context("DYLINT_RUSTFLAGS must be UTF-8")?;
        Some(format!("{flags} -D {name} {DIAGNOSTIC_PATHS}"))
    } else {
        args.extend(["--", "-D", &rule.lint, DIAGNOSTIC_PATHS]);
        None
    };
    Ok(Invocation {
        arguments: args.into_iter().map(str::to_owned).collect(),
        dylint_flags,
    })
}

/// Bind the policy contents, invocation and custom lint binary to the original.
#[expect(
    clippy::indexing_slicing,
    reason = "JSON field lookup returns null for absent fields"
)]
fn configuration(root: &Path, rule: &Rule, command: &Invocation) -> Result<Value> {
    let mut evidence = json!({
        "policy_blob": blob(root, Path::new(CONFIG))?,
        "dylint_library_blob": rule.dylint_library.as_ref().map(|path| blob(root, path)).transpose()?,
        "cargo_arguments": command.arguments
    });
    if let Some(flags) = command.dylint_flags.as_deref() {
        evidence["dylint_rustflags"] = json!(flags);
    }
    Ok(evidence)
}

/// Keep paths used for diagnostic attribution independent of build path remapping.
const DIAGNOSTIC_PATHS: &str = "--remap-path-scope=macro,debuginfo,coverage,object";

/// A completed lint build with a structured Cargo event stream.
struct Run {
    /// Exit status from Cargo or Dylint.
    code: i32,
    /// Structured messages emitted by Cargo.
    records: Vec<Value>,
}

/// Retain raw output and require a completed Cargo invocation.
fn run(root: &Path, cargo: &Path, dir: &Path, stem: &str, invocation: &Invocation) -> Result<Run> {
    let mut command = Command::new(cargo);
    if let Some(flags) = invocation.dylint_flags.as_deref() {
        command.env("DYLINT_RUSTFLAGS", flags);
    }
    let output = command
        .current_dir(root)
        .args(&invocation.arguments)
        .output()?;
    fs::write(dir.join(format!("{stem}.stdout")), &output.stdout)?;
    fs::write(dir.join(format!("{stem}.stderr")), &output.stderr)?;
    let code = output.status.code().context("lint command interrupted")?;
    let records = str::from_utf8(&output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    let mut finished = records
        .iter()
        .filter(|record| record["reason"] == "build-finished");
    ensure!(
        finished
            .next()
            .and_then(|record| record["success"].as_bool())
            == Some(code == SUCCESS)
            && finished.next().is_none(),
        "lint command emitted an incomplete Cargo result (exit {code})"
    );
    Ok(Run { code, records })
}

/// Match Cargo’s emitted target to the selected target.
#[expect(
    clippy::indexing_slicing,
    reason = "JSON field lookup returns null for absent fields"
)]
fn selected_target(record: &Value, item: &Challenge) -> bool {
    record["target"]["name"] == item.target_name
        && record["target"]["kind"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == item.target_kind.as_str()))
}

/// Identify top-level compiler errors for attribution.
#[expect(
    clippy::indexing_slicing,
    reason = "JSON field lookup returns null for absent fields"
)]
fn diagnostic(record: &Value) -> bool {
    record["reason"] == "compiler-message" && record["message"]["level"] == "error"
}

/// Establish the approved tool, package and configuration on the original source.
///
/// # Errors
/// Returns an error if the policy or original lint build cannot be validated.
#[inline]
#[expect(
    clippy::indexing_slicing,
    reason = "JSON field lookup returns null for absent fields"
)]
pub fn baseline(root: &Path, cargo: &Path, output: &Path, item: &Challenge) -> Result<()> {
    let Some(rule) = policy(root, item)? else {
        return Ok(());
    };
    ensure!(
        matches_original(root, &item.candidate, &rule.source_blob)?,
        "equivalence claim belongs to different source for {}",
        rule.id
    );
    let args = invocation(&rule, item)?;
    let config = configuration(root, &rule, &args)?;
    let stem = format!("{}.policy-original", rule.id);
    let checked = run(root, cargo, output, &stem, &args)?;
    ensure!(
        checked.code == SUCCESS
            && !checked.records.iter().any(|record| diagnostic(record)
                || (record["reason"] == "compiler-message"
                    && record["message"]["code"]["code"] == rule.lint)),
        "original lint policy failed for {}",
        rule.id
    );
    let mut packages = Vec::new();
    for record in checked
        .records
        .iter()
        .filter(|record| record["reason"] == "compiler-artifact" && selected_target(record, item))
    {
        let path = record["manifest_path"]
            .as_str()
            .context("missing Cargo manifest path")?;
        let manifest = fs::read_to_string(path)?.parse::<toml::Table>()?;
        if manifest
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(toml::Value::as_str)
            == Some(&item.candidate.package)
        {
            packages.push(
                record["package_id"]
                    .as_str()
                    .context("missing Cargo package ID")?,
            );
        }
    }
    packages.sort_unstable();
    packages.dedup();
    let &[package] = packages.as_slice() else {
        bail!("ambiguous or absent package in original lint build")
    };
    fs::write(
        output.join(format!("{stem}.json")),
        serde_json::to_vec(&json!({"package_id":package, "configuration":config}))?,
    )?;
    Ok(())
}

/// Check the primary diagnostic span against the changed bytes in the selected file.
fn covers_edit(root: &Path, span: &Value, item: &Challenge, manifest: &Path) -> bool {
    let candidate = &item.candidate;
    let Some(path) = span["file_name"].as_str() else {
        return false;
    };
    let Ok(file) = root.join(&candidate.file).canonicalize() else {
        return false;
    };
    // Cargo reports workspace-relative paths, including macro definitions in other packages.
    let reported = root.join(path);
    let location = if matches!(reported.try_exists(), Ok(false)) {
        manifest.join(path)
    } else {
        reported
    };
    let same_file = location.canonicalize().is_ok_and(|actual| actual == file);
    let Some((lo, hi)) = span["byte_start"].as_u64().zip(span["byte_end"].as_u64()) else {
        return false;
    };
    // A runner may replace an entire expression. Attribute the lint to the bytes that differ.
    let original = candidate.original.as_bytes();
    let replacement = candidate.replacement.as_bytes();
    let prefix = original
        .iter()
        .zip(replacement)
        .take_while(|&(left, right)| left == right)
        .count();
    let suffix = original
        .iter()
        .skip(prefix)
        .rev()
        .zip(replacement.iter().skip(prefix).rev())
        .take_while(|&(left, right)| left == right)
        .count();
    // A suffix deletion can leave only the prefix for the compiler to diagnose.
    // Policy validation guarantees that original and replacement differ.
    let first_changed = if prefix == replacement.len() {
        0
    } else {
        prefix
    };
    let Some(start) = candidate
        .start
        .checked_add(first_changed)
        .and_then(|offset| u64::try_from(offset).ok())
    else {
        return false;
    };
    let Some(end) = replacement
        .len()
        .checked_sub(suffix)
        .and_then(|length| candidate.start.checked_add(length))
        .and_then(|offset| u64::try_from(offset).ok())
    else {
        return false;
    };
    // Expansion metadata can already contain paths remapped when a dependency was compiled.
    span["is_primary"] == true
        && span.get("expansion").is_some_and(Value::is_null)
        && same_file
        && crate::diagnostic_overlaps(lo, hi, start, end)
}

/// Return evidence only when this exact mutant triggers the approved diagnostic on the edited bytes.
///
/// # Errors
/// Returns an error if the claimed policy, diagnostics or original evidence cannot be attributed.
#[inline]
#[expect(
    clippy::indexing_slicing,
    reason = "JSON field lookup returns null for absent fields"
)]
pub fn check(root: &Path, cargo: &Path, output: &Path, item: &Challenge) -> Result<Option<Value>> {
    let id = &item.candidate.id;
    let baseline_path = output.join(format!("{id}.policy-original.json"));
    let Some(rule) = policy(root, item)? else {
        ensure!(
            !baseline_path.try_exists()?,
            "equivalence claim disappeared for {id}"
        );
        return Ok(None);
    };
    let baseline: Value = serde_json::from_slice(&fs::read(baseline_path)?)?;
    let args = invocation(&rule, item)?;
    ensure!(
        baseline["configuration"] == configuration(root, &rule, &args)?,
        "policy configuration changed for {id}"
    );
    ensure!(
        matches_applied(root, output, &rule)?,
        "applied source differs from the reviewed mutation {id}"
    );
    let stem = format!("{id}.policy-mutant");
    let checked = run(root, cargo, output, &stem, &args)?;
    let errors: Vec<_> = checked
        .records
        .iter()
        .filter(|record| diagnostic(record))
        .collect();
    if checked.code == SUCCESS {
        ensure!(
            errors.is_empty(),
            "lint returned success with compiler errors"
        );
        return Ok(None);
    }
    ensure!(
        checked.code
            == if rule.dylint_library.is_some() {
                DYLINT_ERROR
            } else {
                CLIPPY_ERROR
            },
        "unexpected lint exit {}",
        checked.code
    );
    ensure!(
        !errors.is_empty(),
        "lint tool failed without a compiler error"
    );
    for record in &errors {
        let manifest = record["manifest_path"]
            .as_str()
            .and_then(|path| Path::new(path).parent())
            .context("invalid lint manifest")?;
        ensure!(
            record["package_id"] == baseline["package_id"]
                && selected_target(record, item)
                && record["message"]["code"]["code"] == rule.lint
                && record["message"]["spans"]
                    .as_array()
                    .is_some_and(|spans| spans
                        .iter()
                        .any(|span| covers_edit(root, span, item, manifest))),
            "unrelated compiler diagnostic while checking {id}"
        );
    }
    Ok(Some(
        json!({"id":id,"lint":rule.lint,"justification":rule.justification, "source_blob":rule.source_blob,
        "baseline":baseline, "diagnostics":errors, "exit":checked.code}),
    ))
}

/// A mutation that must be reassessed because its policy was added, updated or removed.
#[derive(Debug)]
#[non_exhaustive]
pub struct PolicyCase {
    /// Exact substitution from the working inventory.
    pub candidate: super::mutation::Candidate,
    /// An added or updated claim must actually produce evidence from its named lint.
    pub expects_lint: bool,
}

/// Join every changed or removed claim to a uniquely identified live substitution.
///
/// # Errors
/// Returns an error if the requested policy differs from working source or a claim cannot be matched.
#[inline]
pub fn changed(
    root: &Path,
    before: Option<&str>,
    after: Option<&str>,
    working: Option<&str>,
    inventory: &[super::mutation::Candidate],
) -> Result<Vec<PolicyCase>> {
    replay(before, after, working, inventory, |candidate, expected| {
        matches_original(root, candidate, expected)
    })
}

/// Reassess policy claims against the exact unfiltered source captured for the foreground run.
///
/// # Errors
/// Fails if a reviewed substitution or its source no longer matches the captured checkout.
#[inline]
pub fn changed_at(
    checkout: &super::checkout::Checkout,
    before: Option<&str>,
    after: Option<&str>,
    inventory: &[super::mutation::Candidate],
) -> Result<Vec<PolicyCase>> {
    let policy = checkout
        .working_file(Path::new(CONFIG))
        .map_err(anyhow::Error::msg)?;
    let working = policy.as_deref().map(str::from_utf8).transpose()?;
    replay(before, after, working, inventory, |candidate, expected| {
        let source = checkout
            .working_blob(candidate.file.as_path())
            .map_err(anyhow::Error::msg)?;
        Ok(source.is_some_and(|(id, bytes)| {
            &id == expected
                && bytes.get(candidate.start..candidate.end) == Some(candidate.original.as_bytes())
        }))
    })
}

/// Join both ends of every changed claim using the caller's source of Git identities.
fn replay(
    before: Option<&str>,
    after: Option<&str>,
    working: Option<&str>,
    inventory: &[super::mutation::Candidate],
    matches_source: impl Fn(&super::mutation::Candidate, &GitBlobId) -> Result<bool>,
) -> Result<Vec<PolicyCase>> {
    extern crate alloc;
    use super::mutation::Candidate;
    use alloc::collections::BTreeMap;

    /// Reject duplicate identifiers before comparing the two sets of reviewed claims.
    fn entries(text: Option<&str>) -> Result<BTreeMap<MutantId, Rule>> {
        let mut rules = BTreeMap::new();
        if let Some(document) = text {
            for rule in toml::from_str::<Policies>(document)?.equivalent {
                let id = rule.id.clone();
                ensure!(
                    rules.insert(id, rule).is_none(),
                    "duplicate equivalence policy ID"
                );
            }
        }
        Ok(rules)
    }

    /// A stale or reused ID must never silently retarget an old review decision.
    fn bind(
        rule: &Rule,
        inventory: &[Candidate],
        matches_source: &impl Fn(&Candidate, &GitBlobId) -> Result<bool>,
    ) -> Result<Candidate> {
        let mut matches = inventory.iter().filter(|entry| entry.id == rule.id);
        let entry = matches.next().with_context(|| {
            format!(
                "reviewed mutant {} is absent from the working inventory",
                rule.id
            )
        })?;
        ensure!(
            matches.next().is_none(),
            "ambiguous reviewed mutant {}",
            rule.id
        );
        entry.validate().map_err(anyhow::Error::msg)?;
        ensure!(
            entry.file == rule.file
                && entry.start == rule.start
                && entry.original == rule.original
                && entry.replacement == rule.replacement,
            "reviewed substitution no longer matches {}",
            rule.id
        );
        ensure!(
            matches_source(entry, &rule.source_blob)?,
            "stale source blob for reviewed mutant {}",
            rule.id
        );
        ensure!(
            !rule.justification.trim().is_empty(),
            "missing equivalence justification for {}",
            rule.id
        );
        Ok(entry.clone())
    }

    ensure!(
        after == working,
        "working equivalence policy differs from the requested change"
    );
    let mut old = entries(before)?;
    let mut cases = Vec::new();
    for (id, rule) in entries(after)? {
        if let Some(prior) = old.remove(&id) {
            if prior == rule {
                continue;
            }
            // A changed rationale/tool must still address the exact substitution reviewed previously.
            bind(&prior, inventory, &matches_source)?;
        }
        cases.push(PolicyCase {
            candidate: bind(&rule, inventory, &matches_source)?,
            expects_lint: true,
        });
    }
    for rule in old.into_values() {
        cases.push(PolicyCase {
            candidate: bind(&rule, inventory, &matches_source)?,
            expects_lint: false,
        });
    }
    ensure!(!cases.is_empty(), "no changed equivalence claims to replay");
    Ok(cases)
}

#[cfg(test)]
mod proptests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
