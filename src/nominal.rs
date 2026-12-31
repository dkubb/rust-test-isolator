//! Evidence that a newly introduced type name could not replace a reference in the previous compilation.
#![cfg_attr(
    test,
    expect(
        clippy::self_named_module_files,
        reason = "keep the receipt adapter at its established source path"
    )
)]
#![expect(
    clippy::question_mark_used,
    reason = "a missing compiler, Git object, or source invalidates the receipt"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each operation has one owner in the receipt adapter"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "present capture, qualification, and their compiler and Git inputs together"
)]

extern crate alloc;
use crate::NonBlankText;
use crate::artifacts::{ArtifactsError, cargo_target};
use crate::checkout::{
    Checkout, CheckoutError, GitBlobId, GitBlobIdError, GitTreeId, GitTreeIdError, git_command,
};
use crate::foundation::{FoundationError, verifier_enabled};
use crate::workspace::{WorkspaceError, graph::workspace_member_packages};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::FromUtf8Error;
use core::fmt;
use core::str::{self, Utf8Error};
use proc_macro2::{TokenStream, TokenTree};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf, StripPrefixError};
use std::process::{Command, ExitCode, Output};
use toml::de::Error as TomlDeError;
use verin::Predicate;

/// Compiler expansion phase recorded in a parent evidence receipt.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ExpansionPhase {
    /// Ordinary library target expansion.
    #[verin(wire = "library")]
    Library,
    /// Test target expansion.
    #[verin(wire = "tests")]
    Tests,
    /// Verus-verified library expansion.
    #[verin(wire = "verus")]
    Verus,
}

/// Required Cargo metadata field inspected during parent capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CargoField {
    /// Top-level `packages` array in `cargo metadata`.
    Packages,
    /// Local path dependency `manifest_path` string.
    LocalDependencyPath,
    /// Package `targets` array.
    ParentTargets,
    /// Top-level `target_directory` string.
    TargetDirectory,
    /// Package `name` string.
    PackageName,
    /// Top-level `workspace_root` string.
    WorkspaceRoot,
}

impl CargoField {
    /// Human-readable field label for diagnostics.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Packages => "Cargo packages",
            Self::LocalDependencyPath => "local dependency path",
            Self::ParentTargets => "parent targets",
            Self::TargetDirectory => "Cargo target directory",
            Self::PackageName => "package name",
            Self::WorkspaceRoot => "Cargo workspace root",
        }
    }
}

impl fmt::Display for CargoField {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Failure capturing or verifying parent compiler evidence for newly introduced nominal types.
#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::module_name_repetitions,
    reason = "NominalError is the public module error type"
)]
pub enum NominalError {
    /// Cargo emitted more than one test artifact executable while checking parent compiler inputs.
    #[error("ambiguous parent compiler inputs")]
    AmbiguousCompilerInputs,
    /// Cargo passed more than one `--extern vstd=...` argument to the Verus expansion proxy.
    #[error("Cargo supplied ambiguous vstd externs")]
    AmbiguousVstdExterns,
    /// Cargo target or cached artifact validation failed.
    #[error(transparent)]
    Artifacts(#[from] ArtifactsError),
    /// Discovered Cargo configuration path rendered as blank text.
    #[error("Cargo configuration path is blank")]
    BlankCargoConfigPath,
    /// Captured Cargo input file bytes differed from the captured checkout tree.
    #[error("Cargo input {name} differs from the captured checkout")]
    CargoInputDiffers {
        /// Repository-relative input path.
        name: String,
    },
    /// Parent Cargo input resolved through a symlink or indirect path.
    #[error("parent Cargo input uses an indirect path")]
    CargoInputIndirectPath,
    /// Parent expansion depended on a file outside the captured checkout root.
    #[error("parent expansion depends on mutable paths outside the captured checkout")]
    CargoInputOutsideCheckout {
        /// Underlying prefix-strip error.
        #[source]
        source: StripPrefixError,
    },
    /// Parent Cargo input path was not valid UTF-8.
    #[error("unsupported parent Cargo input path")]
    CargoInputUnsupportedPath,
    /// Cargo expansion produced empty stdout for a required target phase.
    #[error("Cargo omitted the {phase} expansion")]
    CargoOmittedExpansion {
        /// Expansion phase (`library`, `tests`, or `verus`).
        phase: ExpansionPhase,
    },
    /// `RUSTC_WRAPPER` invocation omitted the compiler executable argument.
    #[error("Cargo omitted rustc")]
    CargoOmittedRustc,
    /// `cargo test --no-run` omitted the compiled test executable artifact.
    #[error("compiler omitted the parent test artifact")]
    CargoOmittedTestArtifact,
    /// Cargo target directory changed between initial metadata discovery and capture.
    #[error("Cargo target directory changed while starting parent capture")]
    CargoTargetChanged,
    /// Checkout supervision or Git snapshot operation failed.
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    /// Working tree had uncommitted modifications during `--capture-parent`.
    #[error("capture-parent requires the checked-out HEAD source tree")]
    CheckoutNotHead,
    /// External Git, Cargo, rustup, or rustc command exited with a non-zero status.
    #[error("{phase} failed: {stderr}")]
    CommandFailed {
        /// Human-readable operation phase name.
        phase: &'static str,
        /// Captured standard error text.
        stderr: String,
    },
    /// Compiler binaries or configuration changed during `--capture-parent`.
    #[error("compiler or configuration changed during parent capture")]
    CompilerChangedDuringCapture,
    /// Active compiler binaries or configuration differed from the captured receipt.
    #[error("parent evidence compiler or configuration changed")]
    CompilerConfigChanged,
    /// Local compiler environment fingerprint differed from the one recorded during capture.
    #[error(
        "parent compiler environment changed; repeat capture and verification under the same environment"
    )]
    CompilerEnvironmentChanged,
    /// Unsupported explicit compiler environment override was set.
    #[error("explicit compiler override {key} is unsupported for parent evidence")]
    CompilerOverrideUnsupported {
        /// Environment variable name.
        key: &'static str,
    },
    /// Cargo configuration defined a custom rustc or wrapper override.
    #[error("configured custom compilers are unsupported for parent evidence")]
    CustomCargoCompilerUnsupported,
    /// Supplied parent receipt referred to a different Git tree than `before_treeish`.
    #[error("parent evidence refers to a different source tree")]
    DifferentSourceTree,
    /// `rustc -vV` returned empty or whitespace-only output.
    #[error("rustc -vV returned empty output")]
    EmptyRustcVersion,
    /// Required tool executable could not be found on `PATH`.
    #[error("cannot locate executable {name} on PATH")]
    ExecutableNotFound {
        /// Executable basename.
        name: String,
    },
    /// Checking introduced names against one expanded parent target failed.
    #[error("checking {names:?} against the parent {phase} expansion")]
    ExpansionCheckFailed {
        /// Newly introduced nominal identifiers.
        names: BTreeSet<String>,
        /// Target expansion phase.
        phase: ExpansionPhase,
        /// Underlying name-collision or tokenization error.
        #[source]
        source: Box<Self>,
    },
    /// Foundation verifier metadata check failed.
    #[error(transparent)]
    Foundation(#[from] FoundationError),
    /// UTF-8 decoding failed for an owned command output buffer.
    #[error(transparent)]
    FromUtf8(#[from] FromUtf8Error),
    /// Git blob OID failed domain validation.
    #[error(transparent)]
    GitBlobId(#[from] GitBlobIdError),
    /// Git tree OID failed domain validation.
    #[error(transparent)]
    GitTreeId(#[from] GitTreeIdError),
    /// Cargo configuration used an unsupported `include` directive.
    #[error("included external Cargo configuration is unsupported for parent evidence")]
    IncludedCargoConfigUnsupported,
    /// Parent receipt omitted one or more required expansion phases.
    #[error("incomplete parent compiler evidence")]
    IncompleteEvidence,
    /// An introduced nominal name already appeared in the prior source or macro expansion.
    #[error("existing source or macro expansion contains introduced name {name}")]
    IntroducedNameAlreadyExists {
        /// Colliding identifier name.
        name: String,
    },
    /// Cargo metadata package `source` field had an unexpected JSON type.
    #[error("invalid Cargo package source")]
    InvalidCargoPackageSource,
    /// `RTI_PARENT_EVIDENCE` environment variable contained non-UTF-8 bytes.
    #[error("RTI_PARENT_EVIDENCE must be valid Unicode")]
    InvalidEvidenceEncoding,
    /// Tokenizing Rust source or expanded output failed.
    #[error("invalid Rust tokens in parent evidence: {detail}")]
    InvalidRustTokens {
        /// Underlying `proc_macro2` lexer error message.
        detail: String,
    },
    /// Verus bundle library entry had an invalid `libverus_*` filename.
    #[error("invalid Verus library filename {name}")]
    InvalidVerusLibName {
        /// Rejected filename.
        name: String,
    },
    /// Filesystem or process I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// JSON serialization or deserialization failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Package had non-library targets, disabled tests, or required features.
    #[error("parent evidence currently requires a library-only package")]
    LibraryOnlyPackageRequired,
    /// `git ls-tree -z` record lacked its tab delimiter.
    #[error("malformed Git inventory record")]
    MalformedGitInventoryRecord,
    /// Required Cargo metadata field was absent or had the wrong JSON type.
    #[error("missing {field}")]
    MissingCargoField {
        /// Missing metadata field.
        field: CargoField,
    },
    /// Spawned `git hash-object --stdin` process lacked a stdin pipe.
    #[error("missing Git digest input")]
    MissingGitDigestInput,
    /// Local worktree environment fingerprint file for the receipt could not be read.
    #[error("missing local environment binding for this parent capture")]
    MissingLocalEnvironmentBinding {
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Stored parent expansion blob was empty.
    #[error("missing parent {phase} expansion")]
    MissingParentExpansion {
        /// Expansion phase.
        phase: ExpansionPhase,
    },
    /// `PATH` environment variable was unset.
    #[error("PATH is missing")]
    MissingPathEnv,
    /// Verus installation directory lacked `libvstd.rlib`.
    #[error("missing verified vstd")]
    MissingVerifiedVstd,
    /// Canonicalized `verus` binary path had no parent directory.
    #[error("Verus has no installation directory")]
    MissingVerusInstallDir,
    /// Cargo did not pass `--extern vstd=...` for the verified expansion.
    #[error("Cargo did not select vstd for the verified expansion")]
    MissingVstdSelection,
    /// Newly introduced names could not be closed statically and require `RTI_PARENT_EVIDENCE`.
    #[error(
        "new names {names:?} require explicit parent compiler evidence; run rti --capture-parent at {before_treeish} and pass RTI_PARENT_EVIDENCE"
    )]
    ParentEvidenceRequired {
        /// Left-endpoint Git revision for `--capture-parent`.
        before_treeish: String,
        /// Newly introduced nominal identifiers.
        names: BTreeSet<String>,
    },
    /// Persisting the local environment fingerprint temporary file failed.
    #[error("failed to persist temporary file")]
    PersistTemporaryFile {
        /// Underlying filesystem error.
        #[source]
        source: io::Error,
    },
    /// Parent capture currently requires a single-package workspace.
    #[error("parent evidence currently requires one workspace package")]
    SingleWorkspacePackageRequired,
    /// Parsing a `Cargo.toml` or `.cargo/config.toml` file failed.
    #[error(transparent)]
    Toml(#[from] TomlDeError),
    /// Non-ASCII identifiers require Unicode NFC normalization not yet implemented.
    #[error("Unicode name resolution needs normalized parent evidence")]
    UnicodeNormalizationRequired,
    /// Prior Git tree contained a symlink, submodule, or unsupported object entry.
    #[error("unsupported Git input in prior source: {path}")]
    UnsupportedGitInput {
        /// Repository-relative path.
        path: String,
    },
    /// UTF-8 decoding failed for a borrowed byte slice.
    #[error(transparent)]
    Utf8(#[from] Utf8Error),
    /// `cargo-verus` on `PATH` did not match the installation directory of `verus`.
    #[error("cargo-verus and verus use different installations")]
    VerusInstallMismatch,
    /// Workspace package resolution failed.
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    /// Cargo `workspace_root` resolved outside the captured checkout directory.
    #[error("Cargo workspace is outside the checkout root")]
    WorkspaceOutsideCheckout,
}

/// Explicit schema discriminator for persisted parent evidence receipts.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum ReceiptFormatVersion {
    /// Structured [`CompilerConfiguration`] receipt schema.
    #[verin(wire = "v2")]
    V2,
}

/// Rejection returned when a Verus support library filename does not match a flat `libverus_*` entry.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, thiserror::Error)]
#[error("Verus support library filename must start with `libverus_` and contain no path separator")]
struct BadVerusLibName;

/// Pure runtime predicate enforcing a flat `libverus_*` filename with non-empty suffix.
#[derive(Clone, Copy, Debug)]
struct ValidVerusLibName;

#[expect(
    clippy::missing_trait_methods,
    reason = "verin::Predicate supplies default internal helper methods"
)]
impl Predicate<str> for ValidVerusLibName {
    type Error = BadVerusLibName;

    fn check(value: &str) -> Result<(), Self::Error> {
        if value.starts_with("libverus_")
            && value.len() > "libverus_".len()
            && !value.contains('/')
            && !value.contains('\\')
            && !value.contains('\0')
        {
            Ok(())
        } else {
            Err(BadVerusLibName)
        }
    }
}

/// Validated filename of a `libverus_*` support library in a Verus bundle.
#[verin::domain(predicate(ValidVerusLibName), error_copy)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct VerusLibName(String);

/// Content hashes of the core compiler, launcher, and RTI producer binaries.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolBlobs {
    /// Resolved `cargo` binary from `rustup which cargo`.
    cargo: GitBlobId,
    /// First `cargo` executable on `PATH`.
    cargo_launcher: GitBlobId,
    /// Current `rti` executable producing the receipt.
    producer: GitBlobId,
    /// Resolved `rustc` binary from `rustup which rustc`.
    rustc: GitBlobId,
    /// First `rustc` executable on `PATH`.
    rustc_launcher: GitBlobId,
}

/// Content hashes of the Verus verifier toolchain, support libraries, and Z3 solver.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerusConfiguration {
    /// `cargo-verus` binary in the Verus bundle.
    cargo_verus: GitBlobId,
    /// Support libraries named `libverus_*` in the Verus bundle.
    libs: BTreeMap<VerusLibName, GitBlobId>,
    /// `libvstd.rlib` in the Verus bundle.
    libvstd: GitBlobId,
    /// `rust_verify` binary in the Verus bundle.
    rust_verify: GitBlobId,
    /// Active Z3 solver binary (`VERUS_Z3_PATH` or bundle `z3`).
    solver: GitBlobId,
    /// `version.json` metadata in the Verus bundle.
    version_json: GitBlobId,
    /// `verus` binary in the Verus bundle.
    verus: GitBlobId,
    /// `vstd.vir` verified standard library IR in the Verus bundle.
    vstd_vir: GitBlobId,
}

/// Structured identity of the compiler binaries, Cargo configuration, environment flags,
/// and optional Verus toolchain observed during parent capture or qualification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompilerConfiguration {
    /// Discovered `.cargo/config` and `.cargo/config.toml` files mapped to their Git blob hashes.
    cargo_configs: BTreeMap<NonBlankText, GitBlobId>,
    /// Whether any compiler-affecting environment override (`RUSTFLAGS`, `CARGO_PROFILE_*`, etc.) was set.
    custom_env: bool,
    /// Output of `rustc -vV`.
    rustc_version: NonBlankText,
    /// Core compiler, launcher, and RTI producer binary blob hashes.
    tool_blobs: ToolBlobs,
    /// Verus toolchain hashes when the package enables Verus verification.
    verus: Option<VerusConfiguration>,
}

::vstd::prelude::verus! {
    /// Security-relevant configuration summary proved against the closed-source gate
    /// and the verified-receipt consistency check.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct ConfigurationGate {
        /// Whether any `.cargo/config` or `.cargo/config.toml` file was discovered.
        has_cargo_configs: bool,
        /// Whether any compiler-affecting environment variable was set.
        has_custom_env: bool,
        /// Whether Verus toolchain artifacts were recorded.
        has_verus: bool,
    }

    impl ConfigurationGate {
        /// Static source-only qualification is permitted if and only if no Cargo config files,
        /// no custom compiler environment variables, and no Verus configuration are active.
        const fn allows_closed_source_qualification(self) -> (allowed: bool)
            ensures
                allowed == (!self.has_cargo_configs && !self.has_custom_env && !self.has_verus),
        {
            !self.has_cargo_configs && !self.has_custom_env && !self.has_verus
        }

        /// A parent receipt's configuration matches the package's verification requirement
        /// if and only if `has_verus == verified`.
        const fn matches_verification_mode(self, verified: bool) -> (valid: bool)
            ensures
                valid == (self.has_verus == verified),
        {
            self.has_verus == verified
        }
    }

    /// Observed expansion-phase presence summary for a parent receipt.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct ExpansionPresence {
        /// Whether the library expansion blob is present.
        has_library: bool,
        /// Whether the test expansion blob is present.
        has_tests: bool,
        /// Whether the Verus expansion blob is present.
        has_verus: bool,
    }

    impl ExpansionPresence {
        /// Verify that a receipt's observed expansion phases match the exact required phase set.
        const fn is_complete(self, verified: bool) -> (complete: bool)
            ensures
                complete == (self.has_library && self.has_tests && (self.has_verus == verified)),
        {
            self.has_library && self.has_tests && (self.has_verus == verified)
        }
    }
}

impl CompilerConfiguration {
    /// Project the security-relevant gate predicates for Verus-verified checks.
    fn gate(&self) -> ConfigurationGate {
        ConfigurationGate {
            has_cargo_configs: !self.cargo_configs.is_empty(),
            has_custom_env: self.custom_env,
            has_verus: self.verus.is_some(),
        }
    }

    /// Whether this configuration permits static closed-source qualification without a parent receipt.
    fn allows_closed_source_qualification(&self) -> bool {
        self.gate().allows_closed_source_qualification()
    }

    /// Whether this configuration's Verus section agrees with the package's verification mode.
    fn matches_verification_mode(&self, verified: bool) -> bool {
        self.gate().matches_verification_mode(verified)
    }
}

/// A Git object containing the actual compiler's expanded source for each observed target.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    /// Explicit schema discriminator rejecting legacy untyped configuration receipts.
    format_version: ReceiptFormatVersion,
    /// The exact input tree under checkout supervision, before the change.
    tree: GitTreeId,
    /// Structured identity of the producing executable and configured compiler/tools.
    configuration: CompilerConfiguration,
    /// Active package, feature resolution and target membership reported at capture.
    project: GitBlobId,
    /// The Git blobs containing compiler stdout for each required target.
    expansions: BTreeMap<ExpansionPhase, GitBlobId>,
}

/// Require a completed external operation and retain its diagnostic on failure.
fn success(output: Output, phase: &'static str) -> Result<Vec<u8>, NominalError> {
    if !output.status.success() {
        return Err(NominalError::CommandFailed {
            phase,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(output.stdout)
}

/// Read or write one content-addressed object in the checkout's Git database.
fn git(root: &Path, arguments: &[&str]) -> Result<Vec<u8>, NominalError> {
    success(
        git_command(root).args(arguments).output()?,
        "Git parent evidence",
    )
}

/// Store exact bytes without adding an entry to the project index or working tree.
fn store(root: &Path, contents: &[u8]) -> Result<GitBlobId, NominalError> {
    let mut temp = tempfile::NamedTempFile::new()?;
    temp.write_all(contents)?;
    let raw = success(
        git_command(root)
            .args(["hash-object", "-w", "--no-filters", "--"])
            .arg(temp.path())
            .output()?,
        "store parent evidence",
    )?;
    Ok(GitBlobId::try_new(
        str::from_utf8(&raw)?.trim_end().to_owned(),
    )?)
}

/// Read a referenced blob by full hexadecimal object identity.
fn object(root: &Path, identity: &GitBlobId) -> Result<Vec<u8>, NominalError> {
    git(root, &["cat-file", "blob", identity.as_inner()])
}

/// Stream sorted environment entries into a spawned digest command on a scoped writer thread while
/// draining stdout and stderr concurrently so large diagnostics never deadlock on OS pipe buffers.
fn ambient_inputs_with_command(
    command: &mut Command,
    entries: BTreeMap<OsString, OsString>,
) -> Result<Vec<u8>, NominalError> {
    use std::process::Stdio;
    use std::thread;

    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let Some(mut input) = child.stdin.take() else {
        let _killed = child.kill();
        let _reaped = child.wait();
        return Err(NominalError::MissingGitDigestInput);
    };
    let (write_result, output_result) = thread::scope(|scope| {
        let writer = scope.spawn(move || -> io::Result<()> {
            for (key, value) in entries {
                input.write_all(key.as_encoded_bytes())?;
                input.write_all(&[0])?;
                input.write_all(value.as_encoded_bytes())?;
                input.write_all(&[0])?;
            }
            drop(input);
            Ok(())
        });
        let collected = child.wait_with_output();
        let written = writer
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("git digest writer thread panicked")));
        (written, collected)
    });
    let output = output_result?;
    let digest = success(output, "fingerprint active compiler inputs")?;
    write_result?;
    Ok(digest)
}

/// Hash sorted environment entries via `git hash-object --stdin`, always reaping `git` before returning errors.
fn ambient_inputs_from_entries(
    root: &Path,
    entries: BTreeMap<OsString, OsString>,
) -> Result<Vec<u8>, NominalError> {
    let mut command = git_command(root);
    command.args(["hash-object", "--stdin", "--no-filters"]);
    ambient_inputs_with_command(&mut command, entries)
}

/// Compute a single local fingerprint of all inherited compiler inputs without writing their values to disk.
fn ambient_inputs(root: &Path) -> Result<Vec<u8>, NominalError> {
    let sorted: BTreeMap<_, _> = env::vars_os()
        .filter(|entry| entry.0 != "RTI_PARENT_EVIDENCE")
        .collect();
    ambient_inputs_from_entries(root, sorted)
}

/// Keep the combined environment fingerprint local to the physical Git worktree that captured the receipt.
fn local_binding(root: &Path, receipt: &GitBlobId) -> Result<(PathBuf, PathBuf), NominalError> {
    let git_dir = git(root, &["rev-parse", "--absolute-git-dir"])?;
    let directory = Path::new(str::from_utf8(&git_dir)?.trim_end()).join("rti-parent-environments");
    let path = directory.join(receipt.as_inner());
    Ok((directory, path))
}

/// Collect identifiers recursively; literal strings and comment text do not name Rust types.
fn identifiers(source: &str) -> Result<BTreeSet<String>, NominalError> {
    let mut pending =
        vec![
            source
                .parse::<TokenStream>()
                .map_err(|error| NominalError::InvalidRustTokens {
                    detail: error.to_string(),
                })?,
        ];
    let mut names = BTreeSet::new();
    while let Some(stream) = pending.pop() {
        for token in stream {
            match token {
                TokenTree::Group(group) => pending.push(group.stream()),
                TokenTree::Ident(identifier) => {
                    let raw = identifier.to_string();
                    let name = raw.strip_prefix("r#").unwrap_or(&raw);
                    // ASCII names are already NFC. Decline other identifier spellings until
                    // normalization is available for both raw and compiler-emitted identifiers.
                    if !name.is_ascii() {
                        return Err(NominalError::UnicodeNormalizationRequired);
                    }
                    names.insert(name.to_owned());
                }
                TokenTree::Literal(_) | TokenTree::Punct(_) => {}
            }
        }
    }
    Ok(names)
}

/// A previous source spelling prevents accepting that name as fresh.
fn check_names(names: &BTreeSet<String>, source: &str) -> Result<(), NominalError> {
    let previous = identifiers(source)?;
    if let Some(name) = names.intersection(&previous).next() {
        return Err(NominalError::IntroducedNameAlreadyExists { name: name.clone() });
    }
    Ok(())
}

/// Enumerate the entire captured tree, including unchanged modules and test code.
fn source_inventory(
    root: &Path,
    tree: &GitTreeId,
    names: &BTreeSet<String>,
) -> Result<bool, NominalError> {
    let records = git(root, &["ls-tree", "-r", "-z", tree.as_inner()])?;
    let mut simple = true;
    let mut root_manifest = false;
    let mut library = false;
    for row in records
        .split(|&byte| byte == 0)
        .filter(|item| !item.is_empty())
    {
        let (info, path) = str::from_utf8(row)?
            .split_once('\t')
            .ok_or(NominalError::MalformedGitInventoryRecord)?;
        let folded = path.to_ascii_lowercase();
        let spelling = folded.as_str();
        simple &= path.is_ascii();
        let fields: Vec<_> = info.split_whitespace().collect();
        let ["100644" | "100755", "blob", raw_identity] = *fields.as_slice() else {
            return Err(NominalError::UnsupportedGitInput {
                path: path.to_owned(),
            });
        };
        let identity = GitBlobId::try_new(raw_identity.to_owned())?;
        if spelling == "cargo.toml" || spelling.ends_with("/cargo.toml") {
            root_manifest |= path == "Cargo.toml";
            let bytes = object(root, &identity)?;
            let cargo: toml::Table = toml::from_str(str::from_utf8(&bytes)?)?;
            simple &= path == "Cargo.toml"
                && cargo
                    .keys()
                    .all(|key| matches!(key.as_str(), "package" | "lints"))
                && cargo
                    .get("package")
                    .and_then(toml::Value::as_table)
                    .is_some_and(|package| {
                        package.keys().all(|key| {
                            matches!(
                                key.as_str(),
                                "name"
                                    | "version"
                                    | "edition"
                                    | "publish"
                                    | "description"
                                    | "license"
                                    | "authors"
                                    | "rust-version"
                            )
                        })
                    });
        }
        simple &= !spelling.starts_with(".cargo/")
            && !spelling.starts_with("src/bin/")
            && !spelling.starts_with("tests/")
            && !spelling.starts_with("examples/")
            && !spelling.starts_with("benches/")
            && !matches!(spelling, "src/main.rs" | "build.rs");
        if Path::new(spelling)
            .extension()
            .is_some_and(|ext| ext == "rs")
        {
            library |= path == "src/lib.rs";
            let bytes = object(root, &identity)?;
            let text = str::from_utf8(&bytes)?;
            check_names(names, text)?;
            simple &= !text.contains(['#', '!']);
        }
    }
    Ok(simple && root_manifest && library)
}

/// Identify the source tree referenced by a Git tree or commit object.
fn tree_id(root: &Path, treeish: &str) -> Result<GitTreeId, NominalError> {
    Ok(GitTreeId::try_new(
        str::from_utf8(&git(
            root,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{treeish}^{{tree}}"),
            ],
        )?)?
        .trim_end()
        .to_owned(),
    )?)
}

/// Observe the configured executable through the same running checkout.
fn observed(
    checkout: &Checkout,
    command: &mut Command,
    phase: &'static str,
) -> Result<Vec<u8>, NominalError> {
    command.current_dir(checkout.root());
    success(checkout.run(command, &[])?, phase)
}

/// Identify a binary or configuration file by its actual bytes as a canonical Git blob ID.
fn file_identity(root: &Path, path: &Path) -> Result<GitBlobId, NominalError> {
    Ok(GitBlobId::try_new(
        str::from_utf8(&success(
            git_command(root)
                .args(["hash-object", "--no-filters", "--"])
                .arg(path)
                .output()?,
            "hash parent compiler inputs",
        )?)?
        .trim_end()
        .to_owned(),
    )?)
}

/// Resolve the same first executable on PATH that a supervised child will launch.
fn launcher(root: &Path, name: &str) -> Result<PathBuf, NominalError> {
    use std::os::unix::fs::PermissionsExt as _;
    let directories = env::var_os("PATH").ok_or(NominalError::MissingPathEnv)?;
    for directory in env::split_paths(&directories) {
        let path = root.join(directory).join(name);
        if fs::metadata(&path)
            .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
        {
            return Ok(path);
        }
    }
    Err(NominalError::ExecutableNotFound {
        name: name.to_owned(),
    })
}

/// Locate the verifier installation selected by the supervised compiler.
fn verus_bundle(root: &Path) -> Result<PathBuf, NominalError> {
    Ok(launcher(root, "verus")?
        .canonicalize()?
        .parent()
        .ok_or(NominalError::MissingVerusInstallDir)?
        .to_path_buf())
}

/// Identify Cargo configuration inputs and fail when a custom driver or include cannot be inspected.
fn cargo_configuration(root: &Path) -> Result<BTreeMap<NonBlankText, GitBlobId>, NominalError> {
    let mut identity = BTreeMap::new();
    let mut directories: Vec<_> = root.ancestors().map(|path| path.join(".cargo")).collect();
    if let Some(home) = env::var_os("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(|path| root.join(path))
        .or_else(|| env::var_os("HOME").map(|path| PathBuf::from(path).join(".cargo")))
    {
        directories.push(home);
    }
    for directory in directories {
        for file in ["config", "config.toml"] {
            let path = directory.join(file);
            if path.try_exists()? {
                let config: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
                if let Some(build) = config.get("build").and_then(toml::Value::as_table)
                    && ["rustc", "rustc-wrapper", "rustc-workspace-wrapper"]
                        .into_iter()
                        .any(|key| build.contains_key(key))
                {
                    return Err(NominalError::CustomCargoCompilerUnsupported);
                }
                if config.contains_key("include") {
                    return Err(NominalError::IncludedCargoConfigUnsupported);
                }
                let key = NonBlankText::try_new(path.display().to_string())
                    .map_err(|_blank| NominalError::BlankCargoConfigPath)?;
                identity.insert(key, file_identity(root, &path)?);
            }
        }
    }
    Ok(identity)
}

/// Environment keys which can change compilation beyond the source-only Rust grammar.
fn custom_compiler_input(name: &str) -> bool {
    if matches!(
        name,
        "CARGO_TARGET_DIR" | "CARGO_BUILD_BUILD_DIR" | "CARGO_BUILD_JOBS"
    ) {
        return false;
    }
    matches!(name, "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS")
        || [
            "RUSTC",
            "CARGO_PROFILE_",
            "CARGO_UNSTABLE_",
            "CARGO_PATCH_",
            "CARGO_TARGET_",
            "CARGO_BUILD_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Bind compiler binaries, target flags and Cargo configuration without publishing their values.
fn configuration(
    checkout: &Checkout,
    verified: bool,
) -> Result<CompilerConfiguration, NominalError> {
    let root = checkout.root();
    for key in [
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ] {
        if env::var_os(key).is_some_and(|value| !value.is_empty()) {
            return Err(NominalError::CompilerOverrideUnsupported { key });
        }
    }
    let cargo_launcher = file_identity(root, &launcher(root, "cargo")?)?;
    let cargo_path = observed(
        checkout,
        Command::new("rustup").args(["which", "cargo"]),
        "find configured compiler",
    )?;
    let cargo = file_identity(root, Path::new(str::from_utf8(&cargo_path)?.trim_end()))?;
    let rustc_launcher = file_identity(root, &launcher(root, "rustc")?)?;
    let rustc_path = observed(
        checkout,
        Command::new("rustup").args(["which", "rustc"]),
        "find configured compiler",
    )?;
    let rustc = file_identity(root, Path::new(str::from_utf8(&rustc_path)?.trim_end()))?;
    let compiler = observed(
        checkout,
        Command::new("rustc").arg("-vV"),
        "read compiler version",
    )?;
    let rustc_version = NonBlankText::try_new(String::from_utf8(compiler)?)
        .map_err(|_blank| NominalError::EmptyRustcVersion)?;
    let producer = file_identity(root, &env::current_exe()?)?;
    let custom_env =
        env::vars_os().any(|entry| entry.0.to_str().is_some_and(custom_compiler_input));
    let cargo_configs = cargo_configuration(root)?;
    let verus = if verified {
        let bundle = verus_bundle(root)?;
        let cargo_verus = file_identity(root, &bundle.join("cargo-verus"))?;
        if file_identity(root, &launcher(root, "cargo-verus")?)? != cargo_verus {
            return Err(NominalError::VerusInstallMismatch);
        }
        let mut libs = BTreeMap::new();
        for file in fs::read_dir(&bundle)? {
            let path = file?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with("libverus_") {
                let lib_name = VerusLibName::try_new(name.to_owned()).map_err(|_invalid| {
                    NominalError::InvalidVerusLibName {
                        name: name.to_owned(),
                    }
                })?;
                libs.insert(lib_name, file_identity(root, &path)?);
            }
        }
        let solver_path = env::var_os("VERUS_Z3_PATH")
            .map_or_else(|| bundle.join("z3"), |configured| root.join(configured));
        Some(VerusConfiguration {
            cargo_verus,
            libs,
            libvstd: file_identity(root, &bundle.join("libvstd.rlib"))?,
            rust_verify: file_identity(root, &bundle.join("rust_verify"))?,
            solver: file_identity(root, &solver_path)?,
            version_json: file_identity(root, &bundle.join("version.json"))?,
            verus: file_identity(root, &bundle.join("verus"))?,
            vstd_vir: file_identity(root, &bundle.join("vstd.vir"))?,
        })
    } else {
        None
    };
    Ok(CompilerConfiguration {
        cargo_configs,
        custom_env,
        rustc_version,
        tool_blobs: ToolBlobs {
            cargo,
            cargo_launcher,
            producer,
            rustc,
            rustc_launcher,
        },
        verus,
    })
}

/// Run the real Cargo-selected rustc with the verifier's ghost-enabled prelude when printing an expansion.
///
/// # Errors
///
/// Returns [`NominalError`] if the tool cannot be launched or Cargo didn't name a Verus prelude.
#[inline]
pub fn expand_verus<Args>(bundle: &Path, args: Args) -> Result<ExitCode, NominalError>
where
    Args: IntoIterator<Item = OsString>,
{
    use std::os::unix::process::CommandExt as _;
    let mut rustc = args.into_iter();
    let program = rustc.next().ok_or(NominalError::CargoOmittedRustc)?;
    let mut flags: Vec<_> = rustc.collect();
    if flags.iter().any(|arg| arg == "-Zunpretty=expanded") {
        let replacement = bundle.join("libvstd.rlib");
        if !replacement.is_file() {
            return Err(NominalError::MissingVerifiedVstd);
        }
        let mut found = false;
        let mut previous_extern = false;
        for flag in &mut flags {
            if previous_extern && flag.to_str().is_some_and(|arg| arg.starts_with("vstd=")) {
                if found {
                    return Err(NominalError::AmbiguousVstdExterns);
                }
                *flag = OsString::from(format!("vstd={}", replacement.display()));
                found = true;
            }
            previous_extern = flag == "--extern";
        }
        if !found {
            return Err(NominalError::MissingVstdSelection);
        }
        flags.push("-L".into());
        flags.push(format!("dependency={}", bundle.display()).into());
    }
    Err(NominalError::Io(Command::new(program).args(flags).exec()))
}

/// Run a Rust compilation that prints the program after macro expansion.
fn expansion(
    checkout: &Checkout,
    package: &str,
    target: &Path,
    phase: ExpansionPhase,
) -> Result<GitBlobId, NominalError> {
    use crate::checkout::validate_rustc_inputs;
    let mut command = Command::new("cargo");
    command.args([
        "rustc",
        "--locked",
        "--offline",
        "-p",
        package,
        if phase == ExpansionPhase::Tests {
            "--tests"
        } else {
            "--lib"
        },
        "--",
        "-Zunpretty=expanded",
    ]);
    command
        .env("RUSTC_BOOTSTRAP", "1")
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_BUILD_BUILD_DIR", target);
    if phase == ExpansionPhase::Verus {
        let bundle = verus_bundle(checkout.root())?;
        command
            .env("RUSTC_WRAPPER", env::current_exe()?)
            .env("RTI_NOMINAL_VERUS_EXPANSION", bundle);
        command.args([
            "--cfg",
            "verus_keep_ghost",
            "--cfg",
            "verus_keep_ghost_body",
            "--check-cfg",
            "cfg(verus_keep_ghost,verus_keep_ghost_body,verus_verify_core,verus_no_vstd)",
            "-Zcrate-attr=feature(register_tool)",
            "-Zcrate-attr=register_tool(verus,verifier)",
            "-Aunused_parens",
        ]);
    }
    let scratch = tempfile::tempdir()?;
    let dependency = scratch.path().canonicalize()?.join("expanded.d");
    command.arg(format!("--emit=dep-info={}", dependency.display()));
    let bytes = observed(checkout, &mut command, "expand the parent target")?;
    validate_rustc_inputs(checkout.root(), checkout.tree(), &dependency, &dependency)?;
    if bytes.is_empty() {
        return Err(NominalError::CargoOmittedExpansion { phase });
    }
    identifiers(str::from_utf8(&bytes)?)?;
    store(checkout.root(), &bytes)
}

/// Match a Cargo input to the actual bytes of the corresponding file in the captured Git tree.
fn captured_input(checkout: &Checkout, path: &Path) -> Result<(), NominalError> {
    let root = checkout.root();
    let file = path.canonicalize()?;
    let relative = file
        .strip_prefix(root)
        .map_err(|source| NominalError::CargoInputOutsideCheckout { source })?;
    if root.join(relative) != path {
        return Err(NominalError::CargoInputIndirectPath);
    }
    let name = relative
        .to_str()
        .ok_or(NominalError::CargoInputUnsupportedPath)?;
    let previous = git(
        root,
        &["cat-file", "blob", &format!("{}:{name}", checkout.tree())],
    )?;
    if previous != fs::read(path)? {
        return Err(NominalError::CargoInputDiffers {
            name: name.to_owned(),
        });
    }
    Ok(())
}

/// Check that the actual test compiler read only files from the capture and used its own local artifacts.
fn compiler_inputs(
    checkout: &Checkout,
    project: &Value,
    name: &str,
    target: &Path,
) -> Result<(), NominalError> {
    use crate::artifacts::validate_cached_targets;
    use crate::checkout::validate_test_inputs;

    for package in project.get("packages").and_then(Value::as_array).ok_or(
        NominalError::MissingCargoField {
            field: CargoField::Packages,
        },
    )? {
        match package.get("source") {
            Some(&Value::Null) => {
                let manifest = package.get("manifest_path").and_then(Value::as_str).ok_or(
                    NominalError::MissingCargoField {
                        field: CargoField::LocalDependencyPath,
                    },
                )?;
                captured_input(checkout, Path::new(manifest))?;
            }
            Some(&Value::String(_)) => {}
            _ => return Err(NominalError::InvalidCargoPackageSource),
        }
    }
    captured_input(checkout, &checkout.root().join("Cargo.lock"))?;
    let raw = observed(
        checkout,
        Command::new("cargo")
            .args([
                "test",
                "--locked",
                "--offline",
                "--lib",
                "--no-run",
                "--message-format=json",
                "-p",
                name,
            ])
            .env("CARGO_TARGET_DIR", target)
            .env("CARGO_BUILD_BUILD_DIR", target),
        "compile parent test inputs",
    )?;
    let records: Vec<Value> = serde_json::Deserializer::from_slice(&raw)
        .into_iter()
        .collect::<Result<_, _>>()?;
    validate_cached_targets(checkout.root(), &records)?;
    let mut executables = records.iter().filter_map(|row| {
        if row.get("reason")?.as_str()? != "compiler-artifact" {
            return None;
        }
        row.pointer("/profile/test")?
            .as_bool()?
            .then(|| row.get("executable")?.as_str())
            .flatten()
    });
    let executable = executables
        .next()
        .ok_or(NominalError::CargoOmittedTestArtifact)?;
    if executables.next().is_some() {
        return Err(NominalError::AmbiguousCompilerInputs);
    }
    Ok(validate_test_inputs(
        checkout.root(),
        checkout.tree(),
        Path::new(executable),
    )?)
}

/// Resolve the precise default library and reject target configurations this capture cannot cover.
fn library_package(project: &Value) -> Result<&Value, NominalError> {
    let members = workspace_member_packages(project)?;
    let package = members
        .first()
        .copied()
        .filter(|_| members.len() == 1)
        .ok_or(NominalError::SingleWorkspacePackageRequired)?;
    let targets = package.get("targets").and_then(Value::as_array).ok_or(
        NominalError::MissingCargoField {
            field: CargoField::ParentTargets,
        },
    )?;
    let target = targets
        .first()
        .filter(|_| targets.len() == 1)
        .ok_or(NominalError::LibraryOnlyPackageRequired)?;
    let no_required_features = target
        .get("required-features")
        .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty));
    if !(no_required_features
        && target.get("test").and_then(Value::as_bool) == Some(true)
        && target.get("kind") == Some(&serde_json::json!(["lib"])))
    {
        return Err(NominalError::LibraryOnlyPackageRequired);
    }
    Ok(package)
}

/// Capture typed compiler evidence in the Git object database while running in the parent checkout.
///
/// # Errors
///
/// Returns [`NominalError`] for a dirty checkout, an unsupported target graph, or an incomplete compilation.
#[inline]
pub fn capture(directory: &Path) -> Result<GitBlobId, NominalError> {
    let root = directory.canonicalize()?;
    let discovery = success(
        Command::new("cargo")
            .current_dir(&root)
            .args([
                "metadata",
                "--locked",
                "--offline",
                "--no-deps",
                "--format-version",
                "1",
            ])
            .output()?,
        "locate parent Cargo target",
    )?;
    let initial: Value = serde_json::from_slice(&discovery)?;
    let configured = Path::new(
        initial
            .get("target_directory")
            .and_then(Value::as_str)
            .ok_or(NominalError::MissingCargoField {
                field: CargoField::TargetDirectory,
            })?,
    );
    let checkout = Checkout::capture(&root, configured, &[])?;
    let head = tree_id(&root, "HEAD")?;
    if &head != checkout.tree() {
        return Err(NominalError::CheckoutNotHead);
    }
    let raw = observed(
        &checkout,
        Command::new("cargo").args(["metadata", "--locked", "--offline", "--format-version", "1"]),
        "resolve parent Cargo project",
    )?;
    let project: Value = serde_json::from_slice(&raw)?;
    check_workspace(&root, &project)?;
    let package = library_package(&project)?;
    let name =
        package
            .get("name")
            .and_then(Value::as_str)
            .ok_or(NominalError::MissingCargoField {
                field: CargoField::PackageName,
            })?;
    let verified = verifier_enabled(package)?;
    if project.get("target_directory") != initial.get("target_directory") {
        return Err(NominalError::CargoTargetChanged);
    }
    let target_dirs = cargo_target(&root, configured)?;
    let target = target_dirs.effective();
    let original_configuration = configuration(&checkout, verified)?;
    compiler_inputs(&checkout, &project, name, target)?;
    let mut expansions = BTreeMap::new();
    for phase in [ExpansionPhase::Library, ExpansionPhase::Tests] {
        expansions.insert(phase, expansion(&checkout, name, target, phase)?);
    }
    if verified {
        observed(
            &checkout,
            Command::new("cargo")
                .args(["verus", "build", "--locked", "--offline", "-p", name])
                .env("CARGO_TARGET_DIR", target)
                .env("CARGO_BUILD_BUILD_DIR", target),
            "verify the actual parent package",
        )?;
        expansions.insert(
            ExpansionPhase::Verus,
            expansion(&checkout, name, target, ExpansionPhase::Verus)?,
        );
    }
    if original_configuration != configuration(&checkout, verified)? {
        return Err(NominalError::CompilerChangedDuringCapture);
    }
    let receipt = Receipt {
        format_version: ReceiptFormatVersion::V2,
        tree: head,
        configuration: original_configuration,
        project: store(&root, &raw)?,
        expansions,
    };
    checkout.finish()?;
    let id = store(&root, &serde_json::to_vec(&receipt)?)?;
    let (binding_directory, binding) = local_binding(&root, &id)?;
    fs::create_dir_all(&binding_directory)?;
    let mut stored = tempfile::NamedTempFile::new_in(&binding_directory)?;
    stored.write_all(&ambient_inputs(&root)?)?;
    stored
        .persist(binding)
        .map_err(|error| NominalError::PersistTemporaryFile {
            source: error.error,
        })?;
    Ok(id)
}

/// Require a Cargo workspace rooted at the checkout that identifies its inputs.
fn check_workspace(root: &Path, project: &Value) -> Result<(), NominalError> {
    let workspace = project
        .get("workspace_root")
        .and_then(Value::as_str)
        .ok_or(NominalError::MissingCargoField {
            field: CargoField::WorkspaceRoot,
        })?;
    if Path::new(workspace).canonicalize()? != root {
        return Err(NominalError::WorkspaceOutsideCheckout);
    }
    Ok(())
}

/// Qualify new names against a closed previous input graph or the caller's explicit parent evidence.
pub(crate) fn qualify(
    checkout: &Checkout,
    before_treeish: &str,
    names: &BTreeSet<String>,
    project: &Value,
) -> Result<Option<String>, NominalError> {
    check_workspace(checkout.root(), project)?;
    let evidence = env::var_os("RTI_PARENT_EVIDENCE")
        .map(|value| {
            value
                .into_string()
                .map_err(|_invalid_value| NominalError::InvalidEvidenceEncoding)
        })
        .transpose()?;
    enforced(checkout, before_treeish, names, evidence.as_deref())
}

/// Bind the explicitly selected receipt to the source tree and observed compiler inputs.
fn enforced(
    checkout: &Checkout,
    before_treeish: &str,
    names: &BTreeSet<String>,
    evidence: Option<&str>,
) -> Result<Option<String>, NominalError> {
    if names.is_empty() {
        return Ok(None);
    }
    if !names.iter().all(|name| name.is_ascii()) {
        return Err(NominalError::UnicodeNormalizationRequired);
    }
    let root = checkout.root();
    let before = tree_id(root, before_treeish)?;
    if evidence.is_none()
        && source_inventory(root, &before, names)?
        && configuration(checkout, false)?.allows_closed_source_qualification()
    {
        return Ok(Some(format!(
            "qualified fresh names {names:?} in closed Rust sources at {before}"
        )));
    }
    let id = GitBlobId::try_new(
        evidence
            .ok_or_else(|| NominalError::ParentEvidenceRequired {
                before_treeish: before_treeish.to_owned(),
                names: names.clone(),
            })?
            .to_owned(),
    )?;
    let receipt: Receipt = serde_json::from_slice(&object(root, &id)?)?;
    if receipt.tree != before {
        return Err(NominalError::DifferentSourceTree);
    }
    let metadata: Value = serde_json::from_slice(&object(root, &receipt.project)?)?;
    let package = library_package(&metadata)?;
    let verified = verifier_enabled(package)?;
    let phases = ExpansionPresence {
        has_library: receipt.expansions.contains_key(&ExpansionPhase::Library),
        has_tests: receipt.expansions.contains_key(&ExpansionPhase::Tests),
        has_verus: receipt.expansions.contains_key(&ExpansionPhase::Verus),
    };
    if !phases.is_complete(verified) {
        return Err(NominalError::IncompleteEvidence);
    }
    if !receipt.configuration.matches_verification_mode(verified)
        || configuration(checkout, verified)? != receipt.configuration
    {
        return Err(NominalError::CompilerConfigChanged);
    }
    let (_, binding) = local_binding(root, &id)?;
    let expected_inputs = fs::read(binding)
        .map_err(|source| NominalError::MissingLocalEnvironmentBinding { source })?;
    if expected_inputs != ambient_inputs(root)? {
        return Err(NominalError::CompilerEnvironmentChanged);
    }
    for (phase, identity) in receipt.expansions {
        let bytes = object(root, &identity)?;
        if bytes.is_empty() {
            return Err(NominalError::MissingParentExpansion { phase });
        }
        check_names(names, str::from_utf8(&bytes)?).map_err(|source| {
            NominalError::ExpansionCheckFailed {
                names: names.clone(),
                phase,
                source: Box::new(source),
            }
        })?;
    }
    Ok(Some(format!(
        "qualified fresh names {names:?} against parent compiler receipt {id}"
    )))
}

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod proptests;
