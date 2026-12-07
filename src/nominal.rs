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
use crate::artifacts::cargo_target;
use crate::checkout::{Checkout, GitBlobId, GitTreeId, git_command};
use crate::foundation::verifier_enabled;
use alloc::collections::{BTreeMap, BTreeSet};
use anyhow::{Context as _, Result, bail, ensure};
use core::str;
use proc_macro2::{TokenStream, TokenTree};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

/// A Git object containing the actual compiler's expanded source for each observed target.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    /// The exact input tree under checkout supervision, before the change.
    tree: GitTreeId,
    /// Identity of the producing executable and the configured compiler/tools.
    configuration: BTreeMap<String, String>,
    /// Active package, feature resolution and target membership reported at capture.
    project: GitBlobId,
    /// The Git blobs containing compiler stdout for each required target.
    expansions: BTreeMap<String, GitBlobId>,
}

/// Require a completed external operation and retain its diagnostic on failure.
fn success(output: Output, phase: &str) -> Result<Vec<u8>> {
    ensure!(
        output.status.success(),
        "{phase} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

/// Read or write one content-addressed object in the checkout's Git database.
fn git(root: &Path, arguments: &[&str]) -> Result<Vec<u8>> {
    success(
        git_command(root).args(arguments).output()?,
        "Git parent evidence",
    )
}

/// Store exact bytes without adding an entry to the project index or working tree.
fn store(root: &Path, contents: &[u8]) -> Result<GitBlobId> {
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
fn object(root: &Path, identity: &GitBlobId) -> Result<Vec<u8>> {
    git(root, &["cat-file", "blob", identity.as_inner()])
}

/// Compute a single local fingerprint of all inherited compiler inputs without writing their values to disk.
fn ambient_inputs(root: &Path) -> Result<Vec<u8>> {
    use std::process::Stdio;

    let sorted: BTreeMap<_, _> = env::vars_os()
        .filter(|entry| entry.0 != "RTI_PARENT_EVIDENCE")
        .collect();
    let mut child = git_command(root)
        .args(["hash-object", "--stdin", "--no-filters"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("missing Git digest input")?;
    for (key, value) in sorted {
        input.write_all(key.as_encoded_bytes())?;
        input.write_all(&[0])?;
        input.write_all(value.as_encoded_bytes())?;
        input.write_all(&[0])?;
    }
    drop(input);
    success(
        child.wait_with_output()?,
        "fingerprint active compiler inputs",
    )
}

/// Keep the combined environment fingerprint local to the physical Git worktree that captured the receipt.
fn local_binding(root: &Path, receipt: &GitBlobId) -> Result<PathBuf> {
    let directory = git(root, &["rev-parse", "--absolute-git-dir"])?;
    Ok(Path::new(str::from_utf8(&directory)?.trim_end())
        .join("rti-parent-environments")
        .join(receipt.as_inner()))
}

/// Collect identifiers recursively; literal strings and comment text do not name Rust types.
fn identifiers(source: &str) -> Result<BTreeSet<String>> {
    let mut pending = vec![
        source
            .parse::<TokenStream>()
            .map_err(|err| anyhow::anyhow!("invalid Rust tokens in parent evidence: {err}"))?,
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
                    ensure!(
                        name.is_ascii(),
                        "Unicode name resolution needs normalized parent evidence"
                    );
                    names.insert(name.to_owned());
                }
                TokenTree::Literal(_) | TokenTree::Punct(_) => {}
            }
        }
    }
    Ok(names)
}

/// A previous source spelling prevents accepting that name as fresh.
fn check_names(names: &BTreeSet<String>, source: &str) -> Result<()> {
    let previous = identifiers(source)?;
    if let Some(name) = names.intersection(&previous).next() {
        anyhow::bail!("existing source or macro expansion contains introduced name {name}");
    }
    Ok(())
}

/// Enumerate the entire captured tree, including unchanged modules and test code.
fn source_inventory(root: &Path, tree: &GitTreeId, names: &BTreeSet<String>) -> Result<bool> {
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
            .context("malformed Git inventory record")?;
        let folded = path.to_ascii_lowercase();
        let spelling = folded.as_str();
        simple &= path.is_ascii();
        let fields: Vec<_> = info.split_whitespace().collect();
        let ["100644" | "100755", "blob", raw_identity] = *fields.as_slice() else {
            anyhow::bail!("unsupported Git input in prior source: {path}");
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
fn tree_id(root: &Path, treeish: &str) -> Result<GitTreeId> {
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
fn observed(checkout: &Checkout, command: &mut Command, phase: &str) -> Result<Vec<u8>> {
    command.current_dir(checkout.root());
    success(
        checkout.run(command, &[]).map_err(anyhow::Error::msg)?,
        phase,
    )
}

/// Identify a binary or configuration file by its actual bytes.
fn file_identity(root: &Path, path: &Path) -> Result<String> {
    Ok(str::from_utf8(&success(
        git_command(root)
            .args(["hash-object", "--no-filters", "--"])
            .arg(path)
            .output()?,
        "hash parent compiler inputs",
    )?)?
    .trim_end()
    .to_owned())
}

/// Resolve the same first executable on PATH that a supervised child will launch.
fn launcher(root: &Path, name: &str) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let directories = env::var_os("PATH").context("PATH is missing")?;
    for directory in env::split_paths(&directories) {
        let path = root.join(directory).join(name);
        if fs::metadata(&path)
            .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
        {
            return Ok(path);
        }
    }
    anyhow::bail!("cannot locate executable {name} on PATH");
}

/// Locate the verifier installation selected by the supervised compiler.
fn verus_bundle(root: &Path) -> Result<PathBuf> {
    Ok(launcher(root, "verus")?
        .canonicalize()?
        .parent()
        .context("Verus has no installation directory")?
        .to_path_buf())
}

/// Identify Cargo configuration inputs and fail when a custom driver or include cannot be inspected.
fn cargo_configuration(root: &Path) -> Result<BTreeMap<String, String>> {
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
                if let Some(build) = config.get("build").and_then(toml::Value::as_table) {
                    ensure!(
                        ["rustc", "rustc-wrapper", "rustc-workspace-wrapper"]
                            .into_iter()
                            .all(|key| !build.contains_key(key)),
                        "configured custom compilers are unsupported for parent evidence"
                    );
                }
                ensure!(
                    !config.contains_key("include"),
                    "included external Cargo configuration is unsupported for parent evidence"
                );
                identity.insert(
                    format!("config {}", path.display()),
                    file_identity(root, &path)?,
                );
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
fn configuration(checkout: &Checkout, verified: bool) -> Result<BTreeMap<String, String>> {
    let root = checkout.root();
    for key in [
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ] {
        ensure!(
            env::var_os(key).is_none_or(|value| value.is_empty()),
            "explicit compiler override {key} is unsupported for parent evidence"
        );
    }
    let mut identity = BTreeMap::new();
    for tool in ["cargo", "rustc"] {
        identity.insert(
            format!("{tool} launcher"),
            file_identity(root, &launcher(root, tool)?)?,
        );
        let path = observed(
            checkout,
            Command::new("rustup").args(["which", tool]),
            "find configured compiler",
        )?;
        identity.insert(
            tool.to_owned(),
            file_identity(root, Path::new(str::from_utf8(&path)?.trim_end()))?,
        );
    }
    let compiler = observed(
        checkout,
        Command::new("rustc").arg("-vV"),
        "read compiler version",
    )?;
    identity.insert("rustc-version".into(), String::from_utf8(compiler)?);
    identity.insert(
        "producer".into(),
        file_identity(root, &env::current_exe()?)?,
    );
    if env::vars_os().any(|entry| entry.0.to_str().is_some_and(custom_compiler_input)) {
        identity.insert("custom compilation environment".into(), "configured".into());
    }
    identity.extend(cargo_configuration(root)?);
    if verified {
        let bundle = verus_bundle(root)?;
        ensure!(
            file_identity(root, &launcher(root, "cargo-verus")?)?
                == file_identity(root, &bundle.join("cargo-verus"))?,
            "cargo-verus and verus use different installations"
        );
        for filename in [
            "verus",
            "rust_verify",
            "cargo-verus",
            "libvstd.rlib",
            "version.json",
            "vstd.vir",
        ] {
            identity.insert(
                format!("verus {filename}"),
                file_identity(root, &bundle.join(filename))?,
            );
        }
        for file in fs::read_dir(&bundle)? {
            let path = file?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with("libverus_") {
                identity.insert(name.to_owned(), file_identity(root, &path)?);
            }
        }
        let solver = env::var_os("VERUS_Z3_PATH")
            .map_or_else(|| bundle.join("z3"), |configured| root.join(configured));
        identity.insert("verus solver".into(), file_identity(root, &solver)?);
    }
    Ok(identity)
}

/// Run the real Cargo-selected rustc with the verifier's ghost-enabled prelude when printing an expansion.
///
/// # Errors
///
/// Returns an error if the tool cannot be launched or Cargo didn't name a Verus prelude.
#[inline]
pub fn expand_verus<Args>(bundle: &Path, args: Args) -> Result<ExitCode>
where
    Args: IntoIterator<Item = OsString>,
{
    use std::os::unix::process::CommandExt as _;
    let mut rustc = args.into_iter();
    let program = rustc.next().context("Cargo omitted rustc")?;
    let mut flags: Vec<_> = rustc.collect();
    if flags.iter().any(|arg| arg == "-Zunpretty=expanded") {
        let replacement = bundle.join("libvstd.rlib");
        ensure!(replacement.is_file(), "missing verified vstd");
        let mut found = false;
        let mut previous_extern = false;
        for flag in &mut flags {
            if previous_extern && flag.to_str().is_some_and(|arg| arg.starts_with("vstd=")) {
                ensure!(!found, "Cargo supplied ambiguous vstd externs");
                *flag = OsString::from(format!("vstd={}", replacement.display()));
                found = true;
            }
            previous_extern = flag == "--extern";
        }
        ensure!(
            found,
            "Cargo did not select vstd for the verified expansion"
        );
        flags.push("-L".into());
        flags.push(format!("dependency={}", bundle.display()).into());
    }
    Err(Command::new(program).args(flags).exec().into())
}

/// Run a Rust compilation that prints the program after macro expansion.
fn expansion(checkout: &Checkout, package: &str, target: &Path, phase: &str) -> Result<GitBlobId> {
    use crate::checkout::validate_rustc_inputs;
    let mut command = Command::new("cargo");
    command.args([
        "rustc",
        "--locked",
        "--offline",
        "-p",
        package,
        if phase == "tests" { "--tests" } else { "--lib" },
        "--",
        "-Zunpretty=expanded",
    ]);
    command
        .env("RUSTC_BOOTSTRAP", "1")
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_BUILD_BUILD_DIR", target);
    if phase == "verus" {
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
    validate_rustc_inputs(checkout.root(), checkout.tree(), &dependency, &dependency)
        .map_err(anyhow::Error::msg)?;
    ensure!(!bytes.is_empty(), "Cargo omitted the {phase} expansion");
    identifiers(str::from_utf8(&bytes)?)?;
    store(checkout.root(), &bytes)
}

/// Match a Cargo input to the actual bytes of the corresponding file in the captured Git tree.
fn captured_input(checkout: &Checkout, path: &Path) -> Result<()> {
    let root = checkout.root();
    let file = path.canonicalize()?;
    let relative = file
        .strip_prefix(root)
        .context("parent expansion depends on mutable paths outside the captured checkout")?;
    ensure!(
        root.join(relative) == path,
        "parent Cargo input uses an indirect path"
    );
    let name = relative
        .to_str()
        .context("unsupported parent Cargo input path")?;
    let previous = git(
        root,
        &["cat-file", "blob", &format!("{}:{name}", checkout.tree())],
    )?;
    ensure!(
        previous == fs::read(path)?,
        "Cargo input {name} differs from the captured checkout"
    );
    Ok(())
}

/// Check that the actual test compiler read only files from the capture and used its own local artifacts.
fn compiler_inputs(checkout: &Checkout, project: &Value, name: &str, target: &Path) -> Result<()> {
    use crate::artifacts::validate_cached_targets;
    use crate::checkout::validate_test_inputs;

    for package in project
        .get("packages")
        .and_then(Value::as_array)
        .context("missing Cargo packages")?
    {
        match package.get("source") {
            Some(&Value::Null) => {
                let manifest = package
                    .get("manifest_path")
                    .and_then(Value::as_str)
                    .context("missing local dependency path")?;
                captured_input(checkout, Path::new(manifest))?;
            }
            Some(&Value::String(_)) => {}
            _ => bail!("invalid Cargo package source"),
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
    validate_cached_targets(checkout.root(), &records).map_err(anyhow::Error::msg)?;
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
        .context("compiler omitted the parent test artifact")?;
    ensure!(
        executables.next().is_none(),
        "ambiguous parent compiler inputs"
    );
    validate_test_inputs(checkout.root(), checkout.tree(), Path::new(executable))
        .map_err(anyhow::Error::msg)
}

/// Resolve the precise default library and reject target configurations this capture cannot cover.
fn library_package(project: &Value) -> Result<&Value> {
    let members = project
        .get("workspace_members")
        .and_then(Value::as_array)
        .context("missing workspace members")?;
    let member = members
        .first()
        .filter(|_| members.len() == 1)
        .context("parent evidence currently requires one workspace package")?;
    let package = project
        .get("packages")
        .and_then(Value::as_array)
        .and_then(|packages| {
            packages
                .iter()
                .find(|candidate| candidate.get("id") == Some(member))
        })
        .context("missing parent package")?;
    let targets = package
        .get("targets")
        .and_then(Value::as_array)
        .context("missing parent targets")?;
    ensure!(
        targets.len() == 1
            && targets
                .first()
                .and_then(|target| target.get("test"))
                .and_then(Value::as_bool)
                == Some(true)
            && targets.first().and_then(|target| target.get("kind"))
                == Some(&serde_json::json!(["lib"])),
        "parent evidence currently requires a library-only package"
    );
    Ok(package)
}

/// Capture typed compiler evidence in the Git object database while running in the parent checkout.
///
/// # Errors
///
/// Returns an error for a dirty checkout, an unsupported target graph, or an incomplete compilation.
#[inline]
pub fn capture(directory: &Path) -> Result<GitBlobId> {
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
            .context("missing Cargo target directory")?,
    );
    let checkout = Checkout::capture(&root, configured, &[]).map_err(anyhow::Error::msg)?;
    let head = tree_id(&root, "HEAD")?;
    ensure!(
        &head == checkout.tree(),
        "capture-parent requires the checked-out HEAD source tree"
    );
    let raw = observed(
        &checkout,
        Command::new("cargo").args(["metadata", "--locked", "--offline", "--format-version", "1"]),
        "resolve parent Cargo project",
    )?;
    let project: Value = serde_json::from_slice(&raw)?;
    check_workspace(&root, &project)?;
    let package = library_package(&project)?;
    let name = package
        .get("name")
        .and_then(Value::as_str)
        .context("missing package name")?;
    let verified = verifier_enabled(package).map_err(anyhow::Error::msg)?;
    ensure!(
        project.get("target_directory") == initial.get("target_directory"),
        "Cargo target directory changed while starting parent capture"
    );
    let (_, target) = cargo_target(&root, configured).map_err(anyhow::Error::msg)?;
    let original_configuration = configuration(&checkout, verified)?;
    compiler_inputs(&checkout, &project, name, &target)?;
    let mut expansions = BTreeMap::new();
    for phase in ["library", "tests"] {
        expansions.insert(
            phase.to_owned(),
            expansion(&checkout, name, &target, phase)?,
        );
    }
    if verified {
        observed(
            &checkout,
            Command::new("cargo")
                .args(["verus", "build", "--locked", "--offline", "-p", name])
                .env("CARGO_TARGET_DIR", &target)
                .env("CARGO_BUILD_BUILD_DIR", &target),
            "verify the actual parent package",
        )?;
        expansions.insert(
            "verus".to_owned(),
            expansion(&checkout, name, &target, "verus")?,
        );
    }
    ensure!(
        original_configuration == configuration(&checkout, verified)?,
        "compiler or configuration changed during parent capture"
    );
    let receipt = Receipt {
        tree: head,
        configuration: original_configuration,
        project: store(&root, &raw)?,
        expansions,
    };
    checkout.finish().map_err(anyhow::Error::msg)?;
    let id = store(&root, &serde_json::to_vec(&receipt)?)?;
    let binding = local_binding(&root, &id)?;
    let binding_directory = binding
        .parent()
        .context("missing private parent-capture directory")?;
    fs::create_dir_all(binding_directory)?;
    let mut stored = tempfile::NamedTempFile::new_in(binding_directory)?;
    stored.write_all(&ambient_inputs(&root)?)?;
    stored.persist(binding)?;
    Ok(id)
}

/// Require a Cargo workspace rooted at the checkout that identifies its inputs.
fn check_workspace(root: &Path, project: &Value) -> Result<()> {
    let workspace = project
        .get("workspace_root")
        .and_then(Value::as_str)
        .context("missing Cargo workspace root")?;
    ensure!(
        Path::new(workspace).canonicalize()? == root,
        "Cargo workspace is outside the checkout root"
    );
    Ok(())
}

/// Qualify new names against a closed previous input graph or the caller's explicit parent evidence.
pub(crate) fn qualify(
    checkout: &Checkout,
    before_treeish: &str,
    names: &BTreeSet<String>,
    project: &Value,
) -> Result<Option<String>> {
    check_workspace(checkout.root(), project)?;
    let evidence = env::var_os("RTI_PARENT_EVIDENCE")
        .map(|value| {
            value.into_string().map_err(|_invalid_value| {
                anyhow::anyhow!("RTI_PARENT_EVIDENCE must be valid Unicode")
            })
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
) -> Result<Option<String>> {
    if names.is_empty() {
        return Ok(None);
    }
    ensure!(
        names.iter().all(|name| name.is_ascii()),
        "Unicode name resolution needs normalized parent evidence"
    );
    let root = checkout.root();
    let before = tree_id(root, before_treeish)?;
    if evidence.is_none()
        && source_inventory(root, &before, names)?
        && configuration(checkout, false)?
            .keys()
            .all(|key| !key.starts_with("config ") && key != "custom compilation environment")
    {
        return Ok(Some(format!(
            "qualified fresh names {names:?} in closed Rust sources at {before}"
        )));
    }
    let id = GitBlobId::try_new(
        evidence
            .with_context(|| {
                format!(
                    "new names {names:?} require explicit parent compiler evidence; run rti --capture-parent at {before_treeish} and pass RTI_PARENT_EVIDENCE"
                )
            })?
            .to_owned(),
    )?;
    let receipt: Receipt = serde_json::from_slice(&object(root, &id)?)?;
    ensure!(
        receipt.tree == before,
        "parent evidence refers to a different source tree"
    );
    let metadata: Value = serde_json::from_slice(&object(root, &receipt.project)?)?;
    let package = library_package(&metadata)?;
    let verified = verifier_enabled(package).map_err(anyhow::Error::msg)?;
    let mut expected = BTreeSet::from(["library", "tests"]);
    if verified {
        expected.insert("verus");
    }
    ensure!(
        expected == receipt.expansions.keys().map(String::as_str).collect(),
        "incomplete parent compiler evidence"
    );
    ensure!(
        configuration(checkout, verified)? == receipt.configuration,
        "parent evidence compiler or configuration changed"
    );
    let expected_inputs = fs::read(local_binding(root, &id)?)
        .context("missing local environment binding for this parent capture")?;
    ensure!(
        expected_inputs == ambient_inputs(root)?,
        "parent compiler environment changed; repeat capture and verification under the same environment"
    );
    for (phase, identity) in receipt.expansions {
        let bytes = object(root, &identity)?;
        ensure!(!bytes.is_empty(), "missing parent {phase} expansion");
        check_names(names, str::from_utf8(&bytes)?)
            .with_context(|| format!("checking {names:?} against the parent {phase} expansion"))?;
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
