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

extern crate alloc;

use crate::checkout::{CheckoutError, GitBlobId, GitBlobIdError};
use crate::execution::{SubprocessError, output_checked};
use crate::mutation::{CandidateError, Challenge, MutantId, build_substitution};
use crate::workspace::{SourcePath, TargetKind};
use crate::{NonBlankText, SourceSubstitution};
use alloc::collections::BTreeMap;
use alloc::string::FromUtf8Error;
use core::str::{self, Utf8Error};
use core::sync::atomic::AtomicBool;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use toml::de::Error as TomlDeError;

/// Failure validating, baselining, checking, or replaying equivalence policy claims.
#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::module_name_repetitions,
    reason = "EquivalentError is the public module error type"
)]
pub enum EquivalentError {
    /// More than one policy entry matched the same mutant ID.
    #[error("ambiguous equivalence claim for {id}")]
    AmbiguousClaim {
        /// Conflicting mutant identifier.
        id: MutantId,
    },
    /// Original lint build emitted zero or multiple matching package IDs.
    #[error("ambiguous or absent package in original lint build")]
    AmbiguousOrAbsentPackage,
    /// More than one live inventory candidate matched a reviewed policy ID.
    #[error("ambiguous reviewed mutant {id}")]
    AmbiguousReviewedMutant {
        /// Conflicting mutant identifier.
        id: MutantId,
    },
    /// Live working file did not match the reviewed substitution applied to `source_blob`.
    #[error("applied source differs from the reviewed mutation {id}")]
    AppliedSourceDiffers {
        /// Mutant identifier whose applied source disagreed with the policy.
        id: MutantId,
    },
    /// Candidate validation failed.
    #[error(transparent)]
    Candidate(#[from] CandidateError),
    /// Checkout snapshot or Git blob query failed.
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    /// Policy claim existed at baseline time but disappeared before checking the mutant.
    #[error("equivalence claim disappeared for {id}")]
    ClaimDisappeared {
        /// Mutant identifier whose claim disappeared.
        id: MutantId,
    },
    /// Policy claim's `source_blob` or original bytes disagreed with the live file.
    #[error("equivalence claim belongs to different source for {id}")]
    ClaimSourceMismatch {
        /// Mutant identifier whose claim did not match the original source.
        id: MutantId,
    },
    /// Policy document defined duplicate entries for the same mutant ID.
    #[error("duplicate equivalence policy ID")]
    DuplicatePolicyId,
    /// `DYLINT_RUSTFLAGS` environment variable contained non-UTF-8 bytes.
    #[error("DYLINT_RUSTFLAGS must be UTF-8")]
    DylintRustflagsNotUtf8,
    /// Clippy rule omitted the required `clippy::` prefix.
    #[error("expected a named Clippy lint")]
    ExpectedClippyLint,
    /// UTF-8 decoding failed for an owned command output buffer.
    #[error(transparent)]
    FromUtf8(#[from] FromUtf8Error),
    /// Git blob OID failed domain validation.
    #[error(transparent)]
    GitBlobId(#[from] GitBlobIdError),
    /// `git hash-object` failed for a repository file.
    #[error("cannot identify {}", path.display())]
    GitHashFailed {
        /// Path passed to `git hash-object`.
        path: PathBuf,
    },
    /// `git hash-object --stdin` failed on the reconstructed original bytes.
    #[error("cannot identify reconstructed original")]
    GitHashReconstructedFailed,
    /// Cargo or Dylint omitted or contradicted its `build-finished` JSON record.
    #[error("lint command emitted an incomplete Cargo result (exit {code})")]
    IncompleteCargoResult {
        /// Observed process exit status code.
        code: i32,
    },
    /// Policy Dylint rule specified an empty, whitespace-only, or NUL-containing library path.
    #[error("invalid Dylint library path")]
    InvalidDylintLibrary,
    /// Diagnostic JSON record lacked a usable `manifest_path` directory.
    #[error("invalid lint manifest")]
    InvalidLintManifest,
    /// Policy lint name segment failed domain validation.
    #[error("invalid policy lint name")]
    InvalidPolicyLintName {
        /// Underlying lint segment validation error.
        #[source]
        source: LintSegmentError,
    },
    /// Filesystem or process I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// JSON serialization or deserialization failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Lint subprocess terminated by signal without an exit code.
    #[error("lint command interrupted")]
    LintCommandInterrupted,
    /// Lint subprocess exited non-zero without emitting any compiler error diagnostic.
    #[error("lint tool failed without a compiler error")]
    LintFailedWithoutError,
    /// Lint subprocess exited 0 while still emitting compiler error diagnostics.
    #[error("lint returned success with compiler errors")]
    LintSucceededWithErrors,
    /// Cargo compiler-artifact record lacked a `manifest_path` string.
    #[error("missing Cargo manifest path")]
    MissingCargoManifestPath,
    /// Cargo compiler-artifact record lacked a `package_id` string.
    #[error("missing Cargo package ID")]
    MissingCargoPackageId,
    /// Reviewed equivalence rule had an empty or whitespace-only justification.
    #[error("missing equivalence justification for {id}")]
    MissingJustification {
        /// Mutant identifier lacking a justification.
        id: MutantId,
    },
    /// Before and after policy documents had no differing claims to replay.
    #[error("no changed equivalence claims to replay")]
    NoChangedClaims,
    /// Original unmutated lint build failed or triggered the reviewed lint.
    #[error("original lint policy failed for {id}")]
    OriginalLintFailed {
        /// Mutant identifier whose original baseline lint failed.
        id: MutantId,
    },
    /// Policy file, Dylint library, or lint arguments changed between baseline and check.
    #[error("policy configuration changed for {id}")]
    PolicyConfigurationChanged {
        /// Mutant identifier whose policy configuration drifted.
        id: MutantId,
    },
    /// Reviewed mutant ID was not present in the current working inventory.
    #[error("reviewed mutant {id} is absent from the working inventory")]
    ReviewedMutantAbsent {
        /// Missing mutant identifier.
        id: MutantId,
    },
    /// Live inventory candidate differed from the reviewed substitution fields.
    #[error("reviewed substitution no longer matches {id}")]
    ReviewedSubstitutionMismatch {
        /// Mutant identifier whose substitution drifted.
        id: MutantId,
    },
    /// Computing the end byte offset (`start + original.len()`) overflowed `usize`.
    #[error("byte span overflow at {start} + {len} for {id}")]
    SpanOverflow {
        /// Mutant identifier whose byte span overflowed.
        id: MutantId,
        /// Byte length of the advertised original fragment.
        len: usize,
        /// Inclusive start byte offset advertised in policy.
        start: usize,
    },
    /// Policy entry's file or substitution no longer matched the live candidate.
    #[error("stale equivalence claim for {id}")]
    StaleClaim {
        /// Mutant identifier with a stale claim.
        id: MutantId,
    },
    /// Live file bytes or Git blob OID disagreed with the policy's `source_blob`.
    #[error("stale source blob for reviewed mutant {id}")]
    StaleSourceBlob {
        /// Mutant identifier with a stale source blob.
        id: MutantId,
    },
    /// Parsing `.rti-equivalents.toml` or `Cargo.toml` failed.
    #[error(transparent)]
    Toml(#[from] TomlDeError),
    /// Lint subprocess exited with an unexpected status code.
    #[error("unexpected lint exit {code}")]
    UnexpectedLintExit {
        /// Observed non-zero exit code.
        code: i32,
    },
    /// Compiler diagnostic while checking the mutant did not match the reviewed target, lint, or span.
    #[error("unrelated compiler diagnostic while checking {id}")]
    UnrelatedDiagnostic {
        /// Mutant identifier whose lint check produced an unrelated diagnostic.
        id: MutantId,
    },
    /// UTF-8 decoding failed for a borrowed byte slice.
    #[error(transparent)]
    Utf8(#[from] Utf8Error),
    /// Working checkout's `.rti-equivalents.toml` differed from the requested `after` document.
    #[error("working equivalence policy differs from the requested change")]
    WorkingPolicyDiffers,
}

/// Non-empty snake-case lint name segment accepted for Clippy or Dylint policy rules.
#[verin::domain(non_empty, each_char(ascii_lowercase | ascii_digit | '_'))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LintSegment(String);

/// Repository policy entries accepted by the project reviewers.
const CONFIG: &str = ".rti-equivalents.toml";
/// Successful Cargo or Dylint process exit.
const SUCCESS: i32 = 0;
/// Cargo's exit code for a rejected Clippy build.
const CLIPPY_ERROR: i32 = 101;
/// Dylint's exit code for a rejected lint build.
const DYLINT_ERROR: i32 = 1;

/// Raw TOML policy table parsed before domain validation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicies {
    /// Approved equivalent substitutions as written in `.rti-equivalents.toml`.
    equivalent: Vec<RawRule>,
}

/// Raw TOML policy entry parsed before lint validation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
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
    dylint_library: Option<String>,
}

impl RawRule {
    /// Whether this historical raw rule matches every field of a validated active `Rule`.
    fn matches_rule(&self, rule: &Rule) -> bool {
        self.id == rule.id
            && self.file == rule.file
            && self.source_blob == rule.source_blob
            && self.start == *rule.substitution.span().start()
            && self.original == *rule.substitution.original()
            && self.replacement == *rule.substitution.replacement()
            && self.justification == *rule.justification.as_inner()
            && self.lint == rule.lint.code()
            && self.dylint_library.as_deref() == rule.lint.dylint_library()
    }
}

/// Validated Clippy or Dylint lint target for one equivalence policy rule.
#[derive(Eq, PartialEq)]
enum PolicyLint {
    /// Named Clippy lint (`clippy::<segment>`).
    Clippy(LintSegment),
    /// Named Dylint lint backed by a compiled lint library path.
    Dylint(String, LintSegment),
}

impl PolicyLint {
    /// Validate a policy rule's raw lint code and optional Dylint library path.
    fn parse(lint: String, dylint_library: Option<String>) -> Result<Self, EquivalentError> {
        if let Some(library) = dylint_library {
            if library.trim().is_empty() || library.contains('\0') {
                return Err(EquivalentError::InvalidDylintLibrary);
            }
            let segment = LintSegment::try_new(lint)
                .map_err(|source| EquivalentError::InvalidPolicyLintName { source })?;
            Ok(Self::Dylint(library, segment))
        } else {
            let raw_segment = lint
                .strip_prefix("clippy::")
                .ok_or(EquivalentError::ExpectedClippyLint)?;
            let segment = LintSegment::try_new(raw_segment.to_owned())
                .map_err(|source| EquivalentError::InvalidPolicyLintName { source })?;
            Ok(Self::Clippy(segment))
        }
    }

    /// Exact rustc JSON diagnostic code emitted by this lint.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow enum fields cleanly without ref patterns"
    )]
    fn code(&self) -> String {
        match self {
            Self::Clippy(segment) => format!("clippy::{}", segment.as_inner()),
            Self::Dylint(_, segment) => segment.as_inner().to_owned(),
        }
    }

    /// Compiled library path when backed by Dylint.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow enum fields cleanly without ref patterns"
    )]
    const fn dylint_library(&self) -> Option<&str> {
        match self {
            Self::Clippy(_) => None,
            Self::Dylint(library, _) => Some(library.as_str()),
        }
    }

    /// Expected non-zero process exit code when this lint rejects a mutant.
    const fn expected_exit_code(&self) -> i32 {
        match *self {
            Self::Clippy(_) => CLIPPY_ERROR,
            Self::Dylint(_, _) => DYLINT_ERROR,
        }
    }
}

/// A validated policy for one exact substitution against one exact source blob.
#[derive(Eq, PartialEq)]
struct Rule {
    /// Runner candidate identifier.
    id: MutantId,
    /// Workspace-relative source path.
    file: SourcePath,
    /// Unfiltered Git blob ID of the entire original file.
    source_blob: GitBlobId,
    /// Validated non-empty, non-trivial substitution at the policy's edit span.
    substitution: SourceSubstitution,
    /// Reviewed non-blank argument that all valid inputs have equivalent behavior.
    justification: NonBlankText,
    /// Validated Clippy or Dylint lint specification.
    lint: PolicyLint,
}

impl TryFrom<RawRule> for Rule {
    type Error = EquivalentError;

    fn try_from(raw: RawRule) -> Result<Self, Self::Error> {
        let lint = PolicyLint::parse(raw.lint, raw.dylint_library)?;
        let justification = NonBlankText::try_new(raw.justification)
            .map_err(|_err| EquivalentError::MissingJustification { id: raw.id.clone() })?;
        let Some(end) = raw.start.checked_add(raw.original.len()) else {
            return Err(EquivalentError::SpanOverflow {
                id: raw.id,
                len: raw.original.len(),
                start: raw.start,
            });
        };
        let substitution =
            build_substitution(&raw.id, raw.start, end, raw.original, raw.replacement)?;
        Ok(Self {
            id: raw.id,
            file: raw.file,
            source_blob: raw.source_blob,
            substitution,
            justification,
            lint,
        })
    }
}

/// Parse and validate every policy rule in a `.rti-equivalents.toml` document.
fn parse_policies(document: &str) -> Result<Vec<Rule>, EquivalentError> {
    let raw: RawPolicies = toml::from_str(document)?;
    raw.equivalent.into_iter().map(Rule::try_from).collect()
}

/// Run one equivalence-policy subprocess, forwarding outer interrupts when supplied or inheriting
/// the caller's process group when invoked from standalone public APIs.
fn run_equivalent_command(
    command: &mut Command,
    interrupted: Option<&AtomicBool>,
) -> Result<Output, EquivalentError> {
    let Some(flag) = interrupted else {
        return Ok(command.output()?);
    };
    output_checked(command, flag).map_err(|err| match err {
        SubprocessError::Interrupted => EquivalentError::Checkout(CheckoutError::Interrupted),
        SubprocessError::Io(io_err) => EquivalentError::Io(io_err),
    })
}

/// Identify the literal bytes using the repository’s Git object format.
fn blob(root: &Path, path: &Path) -> Result<GitBlobId, EquivalentError> {
    use crate::checkout::git_command;

    let result = git_command(root)
        .args(["hash-object", "--no-filters", "--"])
        .arg(path)
        .output()?;
    if !result.status.success() {
        return Err(EquivalentError::GitHashFailed {
            path: path.to_path_buf(),
        });
    }
    Ok(GitBlobId::try_new(
        String::from_utf8(result.stdout)?.trim_end().to_owned(),
    )?)
}

/// Check the original fragment and the entire file's reviewed Git identity in the live checkout.
fn matches_original(
    root: &Path,
    candidate: &super::mutation::Candidate,
    expected: &GitBlobId,
) -> Result<bool, EquivalentError> {
    let bytes = fs::read(root.join(&candidate.file))?;
    Ok(bytes.get(candidate.substitution.span().range())
        == Some(candidate.substitution.original().as_bytes())
        && &blob(root, candidate.file.as_path())? == expected)
}

/// Undo the claimed substitution in memory and compare the reconstructed file to the reviewed blob.
fn matches_applied(root: &Path, output: &Path, rule: &Rule) -> Result<bool, EquivalentError> {
    use crate::checkout::git_command;
    use std::io::{Seek as _, Write as _};

    let bytes = fs::read(root.join(&rule.file))?;
    let Some((prefix, edited)) = bytes.split_at_checked(*rule.substitution.span().start()) else {
        return Ok(false);
    };
    let Some(suffix) = edited.strip_prefix(rule.substitution.replacement().as_bytes()) else {
        return Ok(false);
    };
    let mut original = tempfile::tempfile_in(output)?;
    original.write_all(prefix)?;
    original.write_all(rule.substitution.original().as_bytes())?;
    original.write_all(suffix)?;
    original.rewind()?;
    let result = git_command(root)
        .args(["hash-object", "--stdin"])
        .stdin(original)
        .output()?;
    if !result.status.success() {
        return Err(EquivalentError::GitHashReconstructedFailed);
    }
    Ok(
        GitBlobId::try_new(String::from_utf8(result.stdout)?.trim_end().to_owned())?
            == rule.source_blob,
    )
}

/// Resolve the runner candidate to at most one applicable reviewed claim.
fn policy(root: &Path, item: &Challenge) -> Result<Option<Rule>, EquivalentError> {
    if !root.join(CONFIG).try_exists()? {
        return Ok(None);
    }
    let rules = parse_policies(&fs::read_to_string(root.join(CONFIG))?)?;
    let candidate = &item.candidate;
    let mut matching = rules.into_iter().filter(|rule| rule.id == candidate.id);
    let Some(rule) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        return Err(EquivalentError::AmbiguousClaim {
            id: candidate.id.clone(),
        });
    }
    if !(rule.file == candidate.file && rule.substitution == *candidate.substitution) {
        return Err(EquivalentError::StaleClaim {
            id: candidate.id.clone(),
        });
    }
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
#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow PolicyLint fields cleanly without ref patterns"
)]
fn invocation(rule: &Rule, item: &Challenge) -> Result<Invocation, EquivalentError> {
    let mut args = match &rule.lint {
        PolicyLint::Dylint(library, _) => vec![
            String::from("dylint"),
            String::from("--lib-path"),
            library.clone(),
            String::from("--"),
        ],
        PolicyLint::Clippy(_) => vec![String::from("clippy")],
    };
    args.extend([
        String::from("--locked"),
        String::from("--message-format=json"),
        String::from("-p"),
        item.candidate.package.as_inner().to_owned(),
    ]);
    match item.target_kind {
        TargetKind::Lib
        | TargetKind::ProcMacro
        | TargetKind::Rlib
        | TargetKind::Staticlib
        | TargetKind::Cdylib
        | TargetKind::Dylib => args.push(String::from("--lib")),
        TargetKind::Bin => args.extend([
            String::from("--bin"),
            item.target_name.as_inner().to_owned(),
        ]),
    }
    let dylint_flags = match &rule.lint {
        PolicyLint::Dylint(_, segment) => {
            use std::env;

            let configured = env::var_os("DYLINT_RUSTFLAGS").unwrap_or_default();
            let flags = configured
                .to_str()
                .ok_or(EquivalentError::DylintRustflagsNotUtf8)?;
            Some(format!(
                "{flags} -D {} {DIAGNOSTIC_PATHS}",
                segment.as_inner()
            ))
        }
        PolicyLint::Clippy(_) => {
            args.extend([
                String::from("--"),
                String::from("-D"),
                rule.lint.code(),
                String::from(DIAGNOSTIC_PATHS),
            ]);
            None
        }
    };
    Ok(Invocation {
        arguments: args,
        dylint_flags,
    })
}

/// Bind the policy contents, invocation and custom lint binary to the original.
#[expect(
    clippy::indexing_slicing,
    reason = "JSON field lookup returns null for absent fields"
)]
fn configuration(root: &Path, rule: &Rule, command: &Invocation) -> Result<Value, EquivalentError> {
    let mut evidence = json!({
        "policy_blob": blob(root, Path::new(CONFIG))?,
        "dylint_library_blob": rule
            .lint
            .dylint_library()
            .map(|path| blob(root, Path::new(path)))
            .transpose()?,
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

/// Retain raw output and require a completed Cargo invocation, optionally forwarding outer interrupts.
fn run_with_interrupt(
    root: &Path,
    cargo: &Path,
    dir: &Path,
    stem: &str,
    invocation: &Invocation,
    interrupted: Option<&AtomicBool>,
) -> Result<Run, EquivalentError> {
    let mut command = Command::new(cargo);
    if let Some(flags) = invocation.dylint_flags.as_deref() {
        command.env("DYLINT_RUSTFLAGS", flags);
    }
    command.current_dir(root).args(&invocation.arguments);
    let output = run_equivalent_command(&mut command, interrupted)?;
    fs::write(dir.join(format!("{stem}.stdout")), &output.stdout)?;
    fs::write(dir.join(format!("{stem}.stderr")), &output.stderr)?;
    let code = output
        .status
        .code()
        .ok_or(EquivalentError::LintCommandInterrupted)?;
    let records = str::from_utf8(&output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    let mut finished = records
        .iter()
        .filter(|record| record["reason"] == "build-finished");
    if !(finished
        .next()
        .and_then(|record| record["success"].as_bool())
        == Some(code == SUCCESS)
        && finished.next().is_none())
    {
        return Err(EquivalentError::IncompleteCargoResult { code });
    }
    Ok(Run { code, records })
}

/// Match Cargo’s emitted target to the selected target.
#[expect(
    clippy::indexing_slicing,
    reason = "JSON field lookup returns null for absent fields"
)]
fn selected_target(record: &Value, item: &Challenge) -> bool {
    record["target"]["name"] == item.target_name.as_inner().as_str()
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

/// Establish the approved tool, package and configuration on the original source, optionally
/// forwarding outer interrupts from the execution boundary.
#[expect(
    clippy::indexing_slicing,
    reason = "JSON field lookup returns null for absent fields"
)]
fn baseline_impl(
    root: &Path,
    cargo: &Path,
    output: &Path,
    item: &Challenge,
    interrupted: Option<&AtomicBool>,
) -> Result<(), EquivalentError> {
    let Some(rule) = policy(root, item)? else {
        return Ok(());
    };
    if !matches_original(root, &item.candidate, &rule.source_blob)? {
        return Err(EquivalentError::ClaimSourceMismatch { id: rule.id });
    }
    let args = invocation(&rule, item)?;
    let config = configuration(root, &rule, &args)?;
    let stem = format!("{}.policy-original", rule.id);
    let checked = run_with_interrupt(root, cargo, output, &stem, &args, interrupted)?;
    let lint_code = rule.lint.code();
    if checked.code != SUCCESS
        || checked.records.iter().any(|record| {
            diagnostic(record)
                || (record["reason"] == "compiler-message"
                    && record["message"]["code"]["code"] == lint_code)
        })
    {
        return Err(EquivalentError::OriginalLintFailed { id: rule.id });
    }
    let mut packages = Vec::new();
    for record in checked
        .records
        .iter()
        .filter(|record| record["reason"] == "compiler-artifact" && selected_target(record, item))
    {
        let path = record["manifest_path"]
            .as_str()
            .ok_or(EquivalentError::MissingCargoManifestPath)?;
        let manifest = fs::read_to_string(path)?.parse::<toml::Table>()?;
        if manifest
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(toml::Value::as_str)
            == Some(item.candidate.package.as_inner().as_str())
        {
            packages.push(
                record["package_id"]
                    .as_str()
                    .ok_or(EquivalentError::MissingCargoPackageId)?,
            );
        }
    }
    packages.sort_unstable();
    packages.dedup();
    let &[package] = packages.as_slice() else {
        return Err(EquivalentError::AmbiguousOrAbsentPackage);
    };
    fs::write(
        output.join(format!("{stem}.json")),
        serde_json::to_vec(&json!({"package_id":package, "configuration":config}))?,
    )?;
    Ok(())
}

/// Establish the approved tool, package and configuration on the original source using an
/// explicit outer-interruption latch supplied by the execution boundary.
///
/// # Errors
///
/// Returns [`EquivalentError`] if the policy or original lint build cannot be validated or was interrupted.
pub(crate) fn baseline_with_interrupt(
    root: &Path,
    cargo: &Path,
    output: &Path,
    item: &Challenge,
    interrupted: &AtomicBool,
) -> Result<(), EquivalentError> {
    baseline_impl(root, cargo, output, item, Some(interrupted))
}

/// Establish the approved tool, package and configuration on the original source.
///
/// # Errors
///
/// Returns [`EquivalentError`] if the policy or original lint build cannot be validated.
#[inline]
pub fn baseline(
    root: &Path,
    cargo: &Path,
    output: &Path,
    item: &Challenge,
) -> Result<(), EquivalentError> {
    baseline_impl(root, cargo, output, item, None)
}

/// Check the primary diagnostic span against the changed bytes in the selected file.
fn covers_edit(root: &Path, span: &Value, item: &Challenge, manifest: &Path) -> bool {
    use crate::diagnostic_span::diagnostic_overlaps;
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
    let Some(diagnostic) = span["byte_start"]
        .as_u64()
        .zip(span["byte_end"].as_u64())
        .and_then(|(lo, hi)| crate::DiagnosticSpan::try_new(lo, hi).ok())
    else {
        return false;
    };
    // A runner may replace an entire expression. Attribute the lint to the bytes that differ.
    let substitution = &candidate.substitution;
    let edit_start = *substitution.span().start();
    let original = substitution.original().as_bytes();
    let replacement = substitution.replacement().as_bytes();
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
    let Some(start) = edit_start
        .checked_add(first_changed)
        .and_then(|offset| u64::try_from(offset).ok())
    else {
        return false;
    };
    let Some(end) = replacement
        .len()
        .checked_sub(suffix)
        .and_then(|length| edit_start.checked_add(length))
        .and_then(|offset| u64::try_from(offset).ok())
    else {
        return false;
    };
    let Ok(edit) = crate::EditRange::try_new(start, end) else {
        return false;
    };
    // Expansion metadata can already contain paths remapped when a dependency was compiled.
    span["is_primary"] == true
        && span.get("expansion").is_some_and(Value::is_null)
        && same_file
        && diagnostic_overlaps(diagnostic, edit)
}

/// Return evidence only when this exact mutant triggers the approved diagnostic on the edited
/// bytes, optionally forwarding outer interrupts from the execution boundary.
#[expect(
    clippy::indexing_slicing,
    reason = "JSON field lookup returns null for absent fields"
)]
fn check_impl(
    root: &Path,
    cargo: &Path,
    output: &Path,
    item: &Challenge,
    interrupted: Option<&AtomicBool>,
) -> Result<Option<Value>, EquivalentError> {
    let id = &item.candidate.id;
    let baseline_path = output.join(format!("{id}.policy-original.json"));
    let Some(rule) = policy(root, item)? else {
        if baseline_path.try_exists()? {
            return Err(EquivalentError::ClaimDisappeared { id: id.clone() });
        }
        return Ok(None);
    };
    let baseline: Value = serde_json::from_slice(&fs::read(baseline_path)?)?;
    let args = invocation(&rule, item)?;
    if baseline["configuration"] != configuration(root, &rule, &args)? {
        return Err(EquivalentError::PolicyConfigurationChanged { id: id.clone() });
    }
    if !matches_applied(root, output, &rule)? {
        return Err(EquivalentError::AppliedSourceDiffers { id: id.clone() });
    }
    let stem = format!("{id}.policy-mutant");
    let checked = run_with_interrupt(root, cargo, output, &stem, &args, interrupted)?;
    let errors: Vec<_> = checked
        .records
        .iter()
        .filter(|record| diagnostic(record))
        .collect();
    if checked.code == SUCCESS {
        if !errors.is_empty() {
            return Err(EquivalentError::LintSucceededWithErrors);
        }
        return Ok(None);
    }
    let expected_code = rule.lint.expected_exit_code();
    if checked.code != expected_code {
        return Err(EquivalentError::UnexpectedLintExit { code: checked.code });
    }
    if errors.is_empty() {
        return Err(EquivalentError::LintFailedWithoutError);
    }
    let lint_code = rule.lint.code();
    for record in &errors {
        let manifest = record["manifest_path"]
            .as_str()
            .and_then(|path| Path::new(path).parent())
            .ok_or(EquivalentError::InvalidLintManifest)?;
        if !(record["package_id"] == baseline["package_id"]
            && selected_target(record, item)
            && record["message"]["code"]["code"] == lint_code
            && record["message"]["spans"].as_array().is_some_and(|spans| {
                spans
                    .iter()
                    .any(|span| covers_edit(root, span, item, manifest))
            }))
        {
            return Err(EquivalentError::UnrelatedDiagnostic { id: id.clone() });
        }
    }
    Ok(Some(
        json!({"id":id,"lint":lint_code,"justification":rule.justification, "source_blob":rule.source_blob,
        "baseline":baseline, "diagnostics":errors, "exit":checked.code}),
    ))
}

/// Return evidence only when this exact mutant triggers the approved diagnostic on the edited
/// bytes, using an explicit outer-interruption latch supplied by the execution boundary.
///
/// # Errors
///
/// Returns [`EquivalentError`] if the claimed policy, diagnostics, or original evidence cannot be attributed or was interrupted.
pub(crate) fn check_with_interrupt(
    root: &Path,
    cargo: &Path,
    output: &Path,
    item: &Challenge,
    interrupted: &AtomicBool,
) -> Result<Option<Value>, EquivalentError> {
    check_impl(root, cargo, output, item, Some(interrupted))
}

/// Return evidence only when this exact mutant triggers the approved diagnostic on the edited bytes.
///
/// # Errors
///
/// Returns [`EquivalentError`] if the claimed policy, diagnostics, or original evidence cannot be attributed.
#[inline]
pub fn check(
    root: &Path,
    cargo: &Path,
    output: &Path,
    item: &Challenge,
) -> Result<Option<Value>, EquivalentError> {
    check_impl(root, cargo, output, item, None)
}

/// A mutation that must be reassessed because its policy was added, updated or removed.
#[derive(Debug)]
pub struct PolicyCase {
    /// Exact substitution from the working inventory.
    pub candidate: super::mutation::Candidate,
    /// An added or updated claim must actually produce evidence from its named lint.
    pub expects_lint: bool,
}

/// Join every changed or removed claim to a uniquely identified live substitution.
///
/// # Errors
///
/// Returns [`EquivalentError`] if the requested policy differs from working source or a claim cannot be matched.
#[inline]
pub fn changed(
    root: &Path,
    before: Option<&str>,
    after: Option<&str>,
    working: Option<&str>,
    inventory: &[super::mutation::Candidate],
) -> Result<Vec<PolicyCase>, EquivalentError> {
    replay(before, after, working, inventory, |candidate, expected| {
        matches_original(root, candidate, expected)
    })
}

/// Reassess policy claims against the exact unfiltered source captured for the foreground run.
///
/// # Errors
///
/// Returns [`EquivalentError`] if a reviewed substitution or its source no longer matches the captured checkout.
#[inline]
pub fn changed_at(
    checkout: &super::checkout::Checkout,
    before: Option<&str>,
    after: Option<&str>,
    inventory: &[super::mutation::Candidate],
) -> Result<Vec<PolicyCase>, EquivalentError> {
    let policy = checkout.working_file(Path::new(CONFIG))?;
    let working = policy.as_deref().map(str::from_utf8).transpose()?;
    replay(before, after, working, inventory, |candidate, expected| {
        let source = checkout.working_blob(candidate.file.as_path())?;
        Ok(source.is_some_and(|(id, bytes)| {
            &id == expected
                && bytes.get(candidate.substitution.span().range())
                    == Some(candidate.substitution.original().as_bytes())
        }))
    })
}

/// Parse historical `before` entries without rejecting malformed lints or blank justifications
/// that are being fixed or removed. Historical substitutions are still checked directly against
/// the live candidate's valid substitution during replay binding.
fn raw_policy_entries(text: Option<&str>) -> Result<BTreeMap<MutantId, RawRule>, EquivalentError> {
    let mut rules = BTreeMap::new();
    if let Some(document) = text {
        for rule in toml::from_str::<RawPolicies>(document)?.equivalent {
            let id = rule.id.clone();
            if rules.insert(id, rule).is_some() {
                return Err(EquivalentError::DuplicatePolicyId);
            }
        }
    }
    Ok(rules)
}

/// Parse and strictly validate active `after` entries, rejecting duplicate IDs and malformed lint rules.
fn active_policy_entries(text: Option<&str>) -> Result<BTreeMap<MutantId, Rule>, EquivalentError> {
    let mut rules = BTreeMap::new();
    if let Some(document) = text {
        for rule in parse_policies(document)? {
            let id = rule.id.clone();
            if rules.insert(id, rule).is_some() {
                return Err(EquivalentError::DuplicatePolicyId);
            }
        }
    }
    Ok(rules)
}

/// Look up the unique live candidate matching a reviewed mutant identifier.
fn find_reviewed_candidate<'inventory>(
    id: &MutantId,
    inventory: &'inventory [super::mutation::Candidate],
) -> Result<&'inventory super::mutation::Candidate, EquivalentError> {
    let mut matches = inventory.iter().filter(|entry| &entry.id == id);
    let entry = matches
        .next()
        .ok_or_else(|| EquivalentError::ReviewedMutantAbsent { id: id.clone() })?;
    if matches.next().is_some() {
        return Err(EquivalentError::AmbiguousReviewedMutant { id: id.clone() });
    }
    Ok(entry)
}

/// Bind a validated active policy rule to its unique live candidate and verify its source blob.
fn bind_active_rule(
    rule: &Rule,
    inventory: &[super::mutation::Candidate],
    matches_source: &impl Fn(&super::mutation::Candidate, &GitBlobId) -> Result<bool, EquivalentError>,
) -> Result<super::mutation::Candidate, EquivalentError> {
    let entry = find_reviewed_candidate(&rule.id, inventory)?;
    if !(entry.file == rule.file && *entry.substitution == rule.substitution) {
        return Err(EquivalentError::ReviewedSubstitutionMismatch {
            id: rule.id.clone(),
        });
    }
    if !matches_source(entry, &rule.source_blob)? {
        return Err(EquivalentError::StaleSourceBlob {
            id: rule.id.clone(),
        });
    }
    Ok(entry.clone())
}

/// Bind a historical `before` rule to its unique live candidate without rejecting malformed lints
/// or blank justifications that are being fixed or removed. Substitutions must still match the
/// live candidate's validated substitution verbatim.
fn bind_historical_rule(
    prior: &RawRule,
    inventory: &[super::mutation::Candidate],
    matches_source: &impl Fn(&super::mutation::Candidate, &GitBlobId) -> Result<bool, EquivalentError>,
) -> Result<super::mutation::Candidate, EquivalentError> {
    let entry = find_reviewed_candidate(&prior.id, inventory)?;
    let substitution = &entry.substitution;
    if !(entry.file == prior.file
        && *substitution.span().start() == prior.start
        && *substitution.original() == prior.original
        && *substitution.replacement() == prior.replacement)
    {
        return Err(EquivalentError::ReviewedSubstitutionMismatch {
            id: prior.id.clone(),
        });
    }
    if !matches_source(entry, &prior.source_blob)? {
        return Err(EquivalentError::StaleSourceBlob {
            id: prior.id.clone(),
        });
    }
    Ok(entry.clone())
}

/// Join both ends of every changed claim using the caller's source of Git identities.
fn replay(
    before: Option<&str>,
    after: Option<&str>,
    working: Option<&str>,
    inventory: &[super::mutation::Candidate],
    matches_source: impl Fn(&super::mutation::Candidate, &GitBlobId) -> Result<bool, EquivalentError>,
) -> Result<Vec<PolicyCase>, EquivalentError> {
    if after != working {
        return Err(EquivalentError::WorkingPolicyDiffers);
    }
    let mut old = raw_policy_entries(before)?;
    let mut cases = Vec::new();
    for (id, rule) in active_policy_entries(after)? {
        if let Some(prior) = old.remove(&id) {
            if prior.matches_rule(&rule) {
                continue;
            }
            // A changed rationale/tool must still address the exact substitution reviewed previously.
            bind_historical_rule(&prior, inventory, &matches_source)?;
        }
        cases.push(PolicyCase {
            candidate: bind_active_rule(&rule, inventory, &matches_source)?,
            expects_lint: true,
        });
    }
    for prior in old.into_values() {
        cases.push(PolicyCase {
            candidate: bind_historical_rule(&prior, inventory, &matches_source)?,
            expects_lint: false,
        });
    }
    if cases.is_empty() {
        return Err(EquivalentError::NoChangedClaims);
    }
    Ok(cases)
}

#[cfg(test)]
mod proptests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
