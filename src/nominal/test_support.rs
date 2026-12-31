//! Exercise parent evidence against a real disposable Git checkout and Cargo library.
#![expect(clippy::expect_used, reason = "a malformed fixture must fail its test")]

use super::BTreeSet;
use super::{
    Checkout, CheckoutError, GitTreeId, NominalError, Receipt, capture, enforced, expand_verus,
    git, object, store,
};
use crate::checkout::GitBlobId;
use core::iter;
use proptest::test_runner::{Config, FileFailurePersistence};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Reuse the project's declared destination for replayable failing seeds.
pub(super) fn cases() -> Config {
    Config {
        cases: 2,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
            "proptest-regressions/lib.txt",
        ))),
        ..Config::default()
    }
}

/// Write and commit a small compilable library whose source uses the requested identifier.
fn previous(root: &Path, name: &str, word: &str) -> String {
    fs::create_dir_all(root.join("src")).expect("src");
    fs::create_dir_all(root.join(".cargo")).expect("project settings");
    fs::write(root.join(".cargo/config.toml"), "[net]\noffline=true\n")
        .expect("pinned Cargo configuration");
    fs::write(root.join(".gitignore"), "/target/\n").expect("target ignore");
    fs::write(
        root.join("Cargo.toml"),
        format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n"),
    )
    .expect("manifest");
    let source = format!(
        "#[must_use]\npub fn width() -> usize {{ core::mem::size_of::<{word}>() }}\n#[cfg(test)]\n#[test]\nfn harness_only_witness() {{}}\n"
    );
    fs::write(root.join("src/lib.rs"), &source).expect("write library");
    assert!(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .status()
            .expect("Cargo")
            .success()
    );
    git(root, &["init", "-q"]).expect("init");
    git(root, &["add", "-A"]).expect("index");
    git(
        root,
        &[
            "-c",
            "user.name=RTI",
            "-c",
            "user.email=rti@invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "parent",
        ],
    )
    .expect("parent");
    source
}

/// Inspect the actual configuration blobs and distinguish the two compiled targets.
fn contents(root: &Path, receipt: &Receipt) {
    use crate::NonBlankText;
    use std::env;

    assert_eq!(receipt.format_version, super::ReceiptFormatVersion::V2);
    let config_path = root.join(".cargo/config.toml");
    let config_key = NonBlankText::try_new(config_path.display().to_string()).expect("config key");
    let expected_config = git(
        root,
        &[
            "hash-object",
            "--no-filters",
            config_path.to_str().expect("path"),
        ],
    )
    .expect("Git hash");
    assert_eq!(
        receipt
            .configuration
            .cargo_configs
            .get(&config_key)
            .expect("cargo config binding")
            .as_inner(),
        str::from_utf8(&expected_config)
            .expect("hash bytes")
            .trim_end()
    );
    let exe_path = env::current_exe().expect("test binary");
    let expected_producer = git(
        root,
        &[
            "hash-object",
            "--no-filters",
            exe_path.to_str().expect("path"),
        ],
    )
    .expect("Git hash");
    assert_eq!(
        receipt.configuration.tool_blobs.producer.as_inner(),
        str::from_utf8(&expected_producer)
            .expect("hash bytes")
            .trim_end()
    );
    for blob in [
        &receipt.configuration.tool_blobs.rustc,
        &receipt.configuration.tool_blobs.cargo,
        &receipt.configuration.tool_blobs.rustc_launcher,
        &receipt.configuration.tool_blobs.cargo_launcher,
    ] {
        assert!(
            blob.as_inner().len() >= 40
                && blob.as_inner().bytes().all(|byte| byte.is_ascii_hexdigit()),
            "{blob}"
        );
    }
    assert!(
        receipt
            .configuration
            .rustc_version
            .as_inner()
            .contains("rustc ")
    );
    assert_eq!(receipt.configuration.verus, None);
    for (phase, identity) in &receipt.expansions {
        let bytes = git(root, &["cat-file", "blob", identity.as_inner()]).expect("expansion");
        let text = str::from_utf8(&bytes).expect("Rust source");
        assert_eq!(
            text.contains("harness_only_witness"),
            *phase == super::ExpansionPhase::Tests
        );
    }
    for name in [
        "RUSTFLAGS",
        "RUSTC",
        "RUSTC_BOOTSTRAP",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_PROFILE_RELEASE_DEBUG",
        "CARGO_UNSTABLE_BUILD_STD",
        "CARGO_PATCH_DEP",
        "CARGO_TARGET_X_RUSTFLAGS",
        "CARGO_BUILD_TARGET",
    ] {
        assert!(super::custom_compiler_input(name), "{name}");
    }
    for name in [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
        "CARGO_BUILD_JOBS",
        "CARGO_NET_OFFLINE",
        "EXAMPLE",
        "RUSTUP_TOOLCHAIN",
        "MY_RUSTFLAGS",
    ] {
        assert!(!super::custom_compiler_input(name), "{name}");
    }
}

/// Assert `ParentEvidenceRequired` carries the expected fields and actionable `--capture-parent` guidance.
fn assert_parent_evidence_required(
    err: NominalError,
    expected_treeish: &str,
    expected_names: &BTreeSet<String>,
) {
    let rendered = err.to_string();
    assert!(
        rendered.contains(&format!("run rti --capture-parent at {expected_treeish}")),
        "{rendered}"
    );
    assert!(matches!(
        err,
        NominalError::ParentEvidenceRequired { before_treeish, names }
            if before_treeish == expected_treeish && &names == expected_names
    ));
}

/// Assert mutated tree, compiler-config, and expansion-set receipts fail with specific variants.
fn assert_mutated_receipts(
    root: &Path,
    checkout: &Checkout,
    names: &BTreeSet<String>,
    receipt: &mut Receipt,
) {
    use core::mem::replace;

    let wrong = GitTreeId::try_new("0".repeat(checkout.tree().as_inner().len()))
        .expect("valid tree spelling");
    let initial = replace(&mut receipt.tree, wrong);
    let invalid =
        store(root, &serde_json::to_vec(&receipt).expect("encoding")).expect("wrong receipt");
    assert!(matches!(
        enforced(checkout, "HEAD", names, Some(invalid.as_inner())).expect_err("incorrect tree"),
        NominalError::DifferentSourceTree
    ));
    receipt.tree = initial;

    let mut mutated_config = receipt.clone();
    let original_producer = mutated_config.configuration.tool_blobs.producer.as_inner();
    let flipped_prefix = if original_producer.starts_with('a') {
        'b'
    } else {
        'a'
    };
    let distinct_producer = format!(
        "{flipped_prefix}{}",
        original_producer.get(1..).expect("40-hex blob suffix")
    );
    mutated_config.configuration.tool_blobs.producer =
        GitBlobId::try_new(distinct_producer).expect("valid distinct blob");
    let changed_cfg = store(
        root,
        &serde_json::to_vec(&mutated_config).expect("encoding mutated config"),
    )
    .expect("mutated config receipt");
    assert!(matches!(
        enforced(checkout, "HEAD", names, Some(changed_cfg.as_inner()))
            .expect_err("mutated producer blob rejected"),
        NominalError::CompilerConfigChanged
    ));

    let empty_blob = store(root, b"").expect("empty blob");
    let mut empty_expansion = receipt.clone();
    empty_expansion
        .expansions
        .insert(super::ExpansionPhase::Library, empty_blob);
    let empty_receipt = store(
        root,
        &serde_json::to_vec(&empty_expansion).expect("encoding empty expansion"),
    )
    .expect("empty expansion receipt");
    let (binding_dir, binding_path) =
        super::local_binding(root, &empty_receipt).expect("empty expansion binding");
    fs::create_dir_all(&binding_dir).expect("empty expansion binding dir");
    fs::write(
        &binding_path,
        super::ambient_inputs(root).expect("ambient inputs"),
    )
    .expect("write empty expansion binding");
    assert!(matches!(
        enforced(checkout, "HEAD", names, Some(empty_receipt.as_inner()))
            .expect_err("empty expansion blob rejected"),
        NominalError::MissingParentExpansion {
            phase: super::ExpansionPhase::Library,
        }
    ));

    receipt.expansions.remove(&super::ExpansionPhase::Tests);
    let missing =
        store(root, &serde_json::to_vec(&receipt).expect("encoding")).expect("incomplete receipt");
    assert!(matches!(
        enforced(checkout, "HEAD", names, Some(missing.as_inner()))
            .expect_err("incomplete targets"),
        NominalError::IncompleteEvidence
    ));
}

/// Create the exact previous candidate tree without depending on system Git author settings.
pub(super) fn receipt(name: &str, word: &str) {
    let temp = tempfile::tempdir().expect("fixture");
    let root = temp.path().canonicalize().expect("physical root");
    let source = previous(&root, name, word);
    let id = capture(&root).expect("capture actual parent");
    let value = object(&root, &id).expect("receipt object");
    let mut receipt: Receipt = serde_json::from_slice(&value).expect("receipt");
    let checkout = Checkout::capture(&root, &root.join("target"), &[]).expect("checkout");
    assert_eq!(&receipt.tree, checkout.tree());
    contents(&root, &receipt);
    assert_eq!(
        receipt.expansions.keys().copied().collect::<Vec<_>>(),
        [super::ExpansionPhase::Library, super::ExpansionPhase::Tests]
    );
    let names = BTreeSet::from([String::from("NovelCandidate")]);
    let outside = serde_json::json!({"workspace_root": root.parent().expect("ancestor")});
    let outside_error = super::qualify(&checkout, "HEAD", &names, &outside)
        .expect_err("an external workspace cannot qualify the checkout");
    assert!(matches!(
        outside_error,
        NominalError::WorkspaceOutsideCheckout
    ));
    let supplied = |evidence| enforced(&checkout, "HEAD", &names, evidence);
    assert!(
        supplied(Some(id.as_inner()))
            .expect("fresh name")
            .expect("supplied check")
            .contains(id.as_inner().as_str())
    );
    assert_parent_evidence_required(
        supplied(None).expect_err("opaque source needs its parent compiler"),
        "HEAD",
        &names,
    );
    assert!(matches!(
        enforced(&checkout, "HEAD", &BTreeSet::from([word.to_owned()]), Some(id.as_inner()))
            .expect_err("already present name"),
        NominalError::ExpansionCheckFailed { phase, source: inner, names: req }
            if matches!(phase, super::ExpansionPhase::Library | super::ExpansionPhase::Tests)
                && req.contains(word)
                && matches!(
                    &*inner,
                    NominalError::IntroducedNameAlreadyExists { name: hit } if hit == word
                )
    ));
    assert_eq!(
        enforced(&checkout, "HEAD", &BTreeSet::new(), None).expect("no new names"),
        None
    );
    let (_, binding) = super::local_binding(&root, &id).expect("private environment marker");
    let fingerprint = fs::read(&binding).expect("capture stored one opaque binding");
    fs::write(&binding, b"other environment").expect("replace input fingerprint");
    assert!(matches!(
        supplied(Some(id.as_inner())).expect_err("changed compiler environment"),
        NominalError::CompilerEnvironmentChanged
    ));
    fs::write(&binding, fingerprint).expect("restore local binding");
    assert!(matches!(
        enforced(
            &checkout,
            "HEAD",
            &BTreeSet::from([String::from("\u{212a}")]),
            Some(id.as_inner())
        )
        .expect_err("Rust normalizes the Kelvin sign to the ASCII identifier K"),
        NominalError::UnicodeNormalizationRequired
    ));
    assert_mutated_receipts(&root, &checkout, &names, &mut receipt);
    checkout.finish().expect("complete");
    fs::write(root.join("src/lib.rs"), format!("{source}\n")).expect("unsaved parent commit");
    assert!(matches!(
        capture(&root).expect_err("dirty capture"),
        NominalError::CheckoutNotHead
    ));
}

/// Both configured Rust targets must draw their input paths from the checkout.
pub(super) fn outside_input(name: &str) {
    let base = tempfile::tempdir().expect("fixture");
    let repo = base.path().join("crate");
    previous(&repo, name, "u16");
    let external = base.path().join("upstream.rs");
    fs::write(&external, "pub const VALUE: usize = 9;").expect("outside source");
    fs::write(
        repo.join("src/lib.rs"),
        format!(
            "#[cfg(not(test))] include!({:?});\n#[cfg(test)] pub const VALUE: usize = 7;",
            external.to_str().expect("path")
        ),
    )
    .expect("library input");
    git(&repo, &["add", "src/lib.rs"]).expect("stage library");
    git(
        &repo,
        &[
            "-c",
            "user.name=RTI",
            "-c",
            "user.email=rti@invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Use a library-only input",
        ],
    )
    .expect("commit");
    assert!(matches!(
        capture(&repo).expect_err("external library capture"),
        NominalError::Checkout(CheckoutError::TestInputOutsideCheckout { path, source })
            if path.ends_with("upstream.rs") && !source.to_string().is_empty()
    ));
    let dependency = base.path().join("dependency");
    previous(&dependency, "outside", "u32");
    let manifest = repo.join("Cargo.toml");
    let mut contents = fs::read_to_string(&manifest).expect("manifest");
    contents.push_str("\n[dependencies]\noutside={path='../dependency'}\n");
    fs::write(&manifest, contents).expect("install untracked path dependency");
    fs::write(repo.join("src/lib.rs"), "pub use outside::width;\n")
        .expect("record local dependency");
    assert!(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&repo)
            .status()
            .expect("Cargo")
            .success()
    );
    git(&repo, &["add", "-A"]).expect("stage");
    git(
        &repo,
        &[
            "-c",
            "user.name=RTI",
            "-c",
            "user.email=rti@invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Use neighboring path dependency",
        ],
    )
    .expect("commit");
    assert!(matches!(
        capture(&repo).expect_err("external manifest"),
        NominalError::CargoInputOutsideCheckout { source } if !source.to_string().is_empty()
    ));
}

/// Rust expansions can only certify fresh names when their identifier normalization is understood.
pub(super) fn unsupported_identifier(name: &str) {
    let base = tempfile::tempdir().expect("fixture");
    let repo = base.path().canonicalize().expect("checkout");
    previous(&repo, name, "u16");
    fs::write(repo.join("src/lib.rs"), "pub struct Caf\u{e9};\n").expect("Unicode source");
    git(&repo, &["add", "src/lib.rs"]).expect("stage source");
    git(
        &repo,
        &[
            "-c",
            "user.name=RTI",
            "-c",
            "user.email=rti@invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Use a Unicode identifier",
        ],
    )
    .expect("commit");
    assert!(matches!(
        capture(&repo).expect_err("unavailable Unicode normalization"),
        NominalError::UnicodeNormalizationRequired
    ));
}

/// Validate the verifier bundle and empty-`CARGO_HOME` fallback inside the isolated child process.
fn verifier_child(root: &Path, expect_mismatch: bool) {
    use crate::NonBlankText;

    let checkout = Checkout::capture(root, &root.join("target"), &[]).expect("fixture checkout");
    if expect_mismatch {
        let err = super::configuration(&checkout, true)
            .expect_err("mismatched cargo-verus installation must fail");
        assert!(matches!(err, NominalError::VerusInstallMismatch), "{err:?}");
        checkout.finish().expect("source intact");
        return;
    }
    let config = super::configuration(&checkout, true).expect("verified configuration");
    let bundle = super::verus_bundle(root).expect("selected verifier directory");
    assert_eq!(bundle, root.parent().expect("base").join("tools"));
    let home_config = root.parent().expect("base").join("home/.cargo/config.toml");
    let home_key =
        NonBlankText::try_new(home_config.display().to_string()).expect("home cargo config key");
    assert!(
        config.cargo_configs.contains_key(&home_key),
        "empty CARGO_HOME must fall back to HOME/.cargo"
    );
    assert!(!config.allows_closed_source_qualification());
    assert!(config.matches_verification_mode(true));
    assert!(!config.matches_verification_mode(false));
    let verus = config.verus.as_ref().expect("verified Verus configuration");
    let hash_file = |file: &str| {
        let path = bundle.join(file);
        let id = git(
            root,
            &["hash-object", "--no-filters", path.to_str().expect("path")],
        )
        .expect("hash");
        str::from_utf8(&id).expect("digest").trim_end().to_owned()
    };
    assert_eq!(verus.verus.as_inner(), &hash_file("verus"));
    assert_eq!(verus.cargo_verus.as_inner(), &hash_file("cargo-verus"));
    assert_eq!(verus.rust_verify.as_inner(), &hash_file("rust_verify"));
    assert_eq!(verus.vstd_vir.as_inner(), &hash_file("vstd.vir"));
    assert_eq!(verus.libvstd.as_inner(), &hash_file("libvstd.rlib"));
    assert_eq!(verus.version_json.as_inner(), &hash_file("version.json"));
    assert_eq!(verus.solver.as_inner(), &hash_file("solver"));
    for lib_file in ["libverus_builtin.rlib", "libverus_builtin_macros.dylib"] {
        let lib_key = super::VerusLibName::try_new(lib_file.to_owned()).expect("valid lib name");
        assert_eq!(
            verus
                .libs
                .get(&lib_key)
                .expect("record actual verifier support lib")
                .as_inner(),
            &hash_file(lib_file)
        );
    }
    checkout.finish().expect("source intact");
}

/// Run one isolated `identifies_the_selected_verifier` child process with the given `PATH`.
fn run_verifier_child(
    root: &Path,
    fake_home: &Path,
    solver: &Path,
    search: &OsString,
    expect_mismatch: bool,
) {
    use std::env;
    let mut cmd = Command::new(env::current_exe().expect("test program"));
    cmd.args([
        "--exact",
        "nominal::tests::capture::identifies_the_selected_verifier",
        "--nocapture",
    ])
    .env("RTI_TEST_PARENT_VERIFIER", root)
    .env("HOME", fake_home)
    .env("CARGO_HOME", "")
    .env("VERUS_Z3_PATH", solver)
    .env("PATH", search);
    if expect_mismatch {
        cmd.env("RTI_TEST_VERIFIER_MISMATCH", "1");
    }
    if env::var_os("RUSTUP_HOME").is_none()
        && let Some(real_home) = env::var_os("HOME")
    {
        cmd.env("RUSTUP_HOME", PathBuf::from(real_home).join(".rustup"));
    }
    let out = cmd.output().expect("independent verifier selection");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Check every selected verifier input against a fixture installation without invoking Z3.
pub(super) fn verifier_identity(word: &str) {
    use crate::test_support::write_test_executable;
    use std::{env, os::unix::fs::PermissionsExt as _};
    let control = "RTI_TEST_PARENT_VERIFIER";
    let ambient_out = "RTI_TEST_AMBIENT_OUT";
    if let Some(value) = env::var_os(control) {
        let root = Path::new(&value);
        if let Some(target) = env::var_os(ambient_out) {
            let digest = super::ambient_inputs(root).expect("ambient input fingerprint");
            fs::write(target, digest).expect("record ambient input fingerprint");
            return;
        }
        verifier_child(root, env::var_os("RTI_TEST_VERIFIER_MISMATCH").is_some());
        return;
    }
    let temp = tempfile::tempdir().expect("scratch");
    let base = temp.path().canonicalize().expect("physical base");
    let root = base.join("project");
    previous(&root, "verifier", "u8");
    let decoy_dir = base.join("decoy-dir");
    fs::create_dir_all(decoy_dir.join("verus")).expect("decoy verus directory");
    let decoy_file = base.join("decoy-file");
    fs::create_dir_all(&decoy_file).expect("decoy file directory");
    let non_exec = decoy_file.join("verus");
    fs::write(&non_exec, "not executable").expect("non-executable verus");
    fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).expect("non-exec mode");
    let fake_home = base.join("home");
    fs::create_dir_all(fake_home.join(".cargo")).expect("fake cargo home");
    fs::write(
        fake_home.join(".cargo/config.toml"),
        "[net]\noffline = true\n",
    )
    .expect("fake home cargo config");
    let tools = base.join("tools");
    fs::create_dir_all(&tools).expect("fake installation");
    for name in [
        "cargo-verus",
        "verus",
        "rust_verify",
        "solver",
        "vstd.vir",
        "version.json",
        "libvstd.rlib",
        "libverus_builtin.rlib",
        "libverus_builtin_macros.dylib",
    ] {
        let file = tools.join(name);
        write_test_executable(&file, &format!("{name} {word}")).expect("tool bytes");
    }
    let path = env::var_os("PATH").expect("tool path");
    let search = env::join_paths(
        [decoy_dir, decoy_file, tools.clone()]
            .into_iter()
            .chain(env::split_paths(&path)),
    )
    .expect("PATH");
    let solver = tools.join("solver");
    run_verifier_child(&root, &fake_home, &solver, &search, false);

    let mismatch_dir = base.join("mismatch-tools");
    fs::create_dir_all(&mismatch_dir).expect("mismatch tools");
    write_test_executable(
        &mismatch_dir.join("cargo-verus"),
        &format!("different-cargo-verus {word}"),
    )
    .expect("mismatch cargo-verus");
    let mismatch_search = env::join_paths(
        [mismatch_dir, tools]
            .into_iter()
            .chain(env::split_paths(&path)),
    )
    .expect("mismatch PATH");
    run_verifier_child(&root, &fake_home, &solver, &mismatch_search, true);
    ambient_probe(&base, &root, word);
}

/// Check that ambient fingerprints ignore `RTI_PARENT_EVIDENCE` while tracking other env values.
fn ambient_probe(base: &Path, root: &Path, word: &str) {
    use std::env;
    let out_path = base.join("ambient");
    let probe = |evidence: &str, extra: &str| -> Vec<u8> {
        let status = Command::new(env::current_exe().expect("test program"))
            .args([
                "--exact",
                "nominal::tests::capture::identifies_the_selected_verifier",
                "--nocapture",
            ])
            .env("RTI_TEST_PARENT_VERIFIER", root)
            .env("RTI_TEST_AMBIENT_OUT", &out_path)
            .env("RTI_PARENT_EVIDENCE", evidence)
            .env("RTI_TEST_AMBIENT_EXTRA", extra)
            .output()
            .expect("ambient probe");
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        fs::read(&out_path).expect("read ambient probe output")
    };
    let first = probe("one", word);
    let same_ignoring_evidence = probe("two", word);
    let changed_extra = probe("one", &format!("{word}-changed"));
    assert!(first.len() >= 40);
    assert_eq!(first, same_ignoring_evidence);
    assert_ne!(first, changed_extra);
}

/// Exercise forwarding and the exact verifier-only rewrite through a child of the test process.
pub(super) fn proxy(word: &str) {
    use std::env;
    let child = "RTI_PARENT_TEST_PROXY_CHILD";
    if let Some(bundle) = env::var_os(child) {
        let mut args = vec![OsString::from("/bin/echo")];
        args.extend(
            env::var_os("RTI_PARENT_TEST_PROXY_FLAGS")
                .expect("flags")
                .to_str()
                .expect("UTF-8")
                .split(' ')
                .map(OsString::from),
        );
        let _status =
            expand_verus(Path::new(&bundle), args).expect("successful exec replaces the process");
        return;
    }
    let temp = tempfile::tempdir().expect("bundle");
    fs::write(temp.path().join("libvstd.rlib"), []).expect("verifier artifact");
    let invoke = |flags: &str| {
        Command::new(env::current_exe().expect("tests"))
            .args([
                "--exact",
                "nominal::tests::expand_verus::forwards_the_compiler",
                "--nocapture",
            ])
            .env(child, temp.path())
            .env("RTI_PARENT_TEST_PROXY_FLAGS", flags)
            .output()
            .expect("run proxy")
    };
    let build = invoke(word);
    assert!(build.status.success());
    assert!(
        String::from_utf8(build.stdout)
            .expect("proxy bytes")
            .lines()
            .any(|line| line == word)
    );
    let flags = format!("{word} -Zunpretty=expanded --extern vstd=/unverified/vstd.rlib");
    let ghost = invoke(&flags);
    assert!(ghost.status.success());
    let expected = format!(
        "{word} -Zunpretty=expanded --extern vstd={}/libvstd.rlib -L dependency={}",
        temp.path().display(),
        temp.path().display()
    );
    assert!(
        String::from_utf8(ghost.stdout)
            .expect("proxy bytes")
            .lines()
            .any(|line| line == expected)
    );
    let absent = expand_verus(temp.path(), iter::empty()).expect_err("missing compiler");
    assert!(matches!(absent, NominalError::CargoOmittedRustc));
    let misleading = expand_verus(
        temp.path(),
        [
            "missing-rti-compiler-for-invalid-arguments",
            "-Zunpretty=expanded",
            "--cfg",
            "vstd=wrong",
        ]
        .map(OsString::from),
    )
    .expect_err("only extern flags name vstd");
    assert!(matches!(misleading, NominalError::MissingVstdSelection));
    let duplicate = expand_verus(
        temp.path(),
        [
            "missing-rti-compiler-for-invalid-arguments",
            "-Zunpretty=expanded",
            "--extern",
            "vstd=a",
            "--extern",
            "vstd=b",
        ]
        .map(OsString::from),
    )
    .expect_err("an ambiguous vstd invalidates the capture");
    assert!(matches!(duplicate, NominalError::AmbiguousVstdExterns));
    let missing = expand_verus(
        temp.path(),
        [
            "missing-rti-compiler-for-invalid-arguments",
            "-Zunpretty=expanded",
        ]
        .map(OsString::from),
    )
    .expect_err("missing prelude");
    assert!(matches!(missing, NominalError::MissingVstdSelection));
}

/// Build a single committed tree from relative path/content pairs and return its Git tree ID.
fn tree_snapshot(root: &Path, files: &[(&str, &str)]) -> GitTreeId {
    if root.exists() {
        fs::remove_dir_all(root).expect("reset tree snapshot");
    }
    fs::create_dir_all(root).expect("create snapshot root");
    git(root, &["init", "-q"]).expect("init snapshot repo");
    for &(rel, body) in files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("snapshot parent")).expect("create parent");
        fs::write(&path, body).expect("write snapshot file");
    }
    git(root, &["add", "-A"]).expect("stage snapshot files");
    GitTreeId::try_new(
        str::from_utf8(&git(root, &["write-tree"]).expect("write snapshot tree"))
            .expect("tree ID UTF-8")
            .trim_end()
            .to_owned(),
    )
    .expect("canonical snapshot tree ID")
}

/// Exercise every simple-tree boundary condition in `source_inventory`.
fn inventory_controls(base: &Path, name: &str) {
    let manifest = "[package]\nname = \"simple\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    let plain_lib = "pub fn existing() -> u8 { 1 }\n";
    let names = BTreeSet::from([name.to_owned()]);
    let check = |label: &str, files: &[(&str, &str)], expected: bool| {
        let dir = base.join(label);
        let tree = tree_snapshot(&dir, files);
        assert_eq!(
            super::source_inventory(&dir, &tree, &names).expect(label),
            expected,
            "source_inventory mismatch for {label}"
        );
    };
    check(
        "simple",
        &[("Cargo.toml", manifest), ("src/lib.rs", plain_lib)],
        true,
    );
    check(
        "non_ascii",
        &[
            ("Cargo.toml", manifest),
            ("src/lib.rs", plain_lib),
            ("src/caf\u{e9}.rs", "pub fn accent() {}\n"),
        ],
        false,
    );
    check(
        "nested_manifest",
        &[
            ("Cargo.toml", manifest),
            ("src/lib.rs", plain_lib),
            ("sub/Cargo.toml", manifest),
        ],
        false,
    );
    check(
        "manifest_deps",
        &[
            ("Cargo.toml", &format!("{manifest}[dependencies]\n")),
            ("src/lib.rs", plain_lib),
        ],
        false,
    );
    check(
        "manifest_build_key",
        &[
            ("Cargo.toml", &format!("{manifest}build = \"custom.rs\"\n")),
            ("src/lib.rs", plain_lib),
        ],
        false,
    );
    for (label, extra_path, extra_body) in [
        ("dot_cargo", ".cargo/config.toml", "[net]\noffline = true\n"),
        ("src_bin", "src/bin/tool.rs", "fn main() {}\n"),
        ("tests_dir", "tests/it.rs", "fn case() {}\n"),
        ("examples_dir", "examples/ex.rs", "fn main() {}\n"),
        ("benches_dir", "benches/b.rs", "fn main() {}\n"),
        ("build_rs", "build.rs", "fn main() {}\n"),
    ] {
        check(
            label,
            &[
                ("Cargo.toml", manifest),
                ("src/lib.rs", plain_lib),
                (extra_path, extra_body),
            ],
            false,
        );
    }
    check(
        "attr_in_lib",
        &[
            ("Cargo.toml", manifest),
            ("src/lib.rs", "#[allow(dead_code)]\npub fn existing() {}\n"),
        ],
        false,
    );
    check("missing_manifest", &[("src/lib.rs", plain_lib)], false);
    check(
        "missing_lib",
        &[("Cargo.toml", manifest), ("src/other.rs", plain_lib)],
        false,
    );
}

/// Run the isolated child checks for `nominal::qualify` and `enforced`.
fn qualify_child(root: &Path, name: &str, mode: &str) {
    use std::env;
    if mode == "valid-evidence" && env::var_os("RTI_PARENT_EVIDENCE").is_none() {
        let id = capture(root).expect("capture parent receipt in isolated env");
        let id_path = env::var_os("RTI_TEST_QUALIFY_RECEIPT_OUT").expect("receipt out");
        fs::write(id_path, id.as_inner()).expect("write receipt id");
        return;
    }
    let checkout = Checkout::capture(root, &root.join("target"), &[]).expect("qualify checkout");
    let project = serde_json::json!({
        "workspace_root": root,
        "packages": [{"manifest_path": root.join("Cargo.toml")}]
    });
    let names = BTreeSet::from([name.to_owned()]);
    if mode == "clean" {
        assert_eq!(
            super::qualify(&checkout, "HEAD", &BTreeSet::new(), &project)
                .expect("empty names need no parent evidence"),
            None
        );
        let note = super::qualify(&checkout, "HEAD", &names, &project)
            .expect("closed simple library qualifies without receipt")
            .expect("closed simple library emits qualification note");
        assert!(note.contains("qualified fresh names"), "{note}");
    } else if mode == "valid-evidence" {
        let expected_id = env::var("RTI_PARENT_EVIDENCE").expect("valid evidence env var set");
        let note = super::qualify(&checkout, "HEAD", &names, &project)
            .expect("valid RTI_PARENT_EVIDENCE receipt must qualify")
            .expect("valid receipt emits qualification note");
        assert!(
            note.contains(&expected_id),
            "expected receipt {expected_id} in note: {note}"
        );
    } else if mode == "invalid-encoding" {
        let err = super::qualify(&checkout, "HEAD", &names, &project)
            .expect_err("non-UTF-8 RTI_PARENT_EVIDENCE must fail");
        assert!(
            matches!(err, NominalError::InvalidEvidenceEncoding),
            "{err:?}"
        );
    } else if mode == "override-rejected" {
        let err = super::qualify(&checkout, "HEAD", &names, &project)
            .expect_err("non-empty RUSTC override must fail");
        assert!(
            matches!(
                err,
                NominalError::CompilerOverrideUnsupported { key: "RUSTC" }
            ),
            "{err:?}"
        );
    } else {
        let err = super::qualify(&checkout, "HEAD", &names, &project)
            .expect_err("configured cargo or env must require explicit parent evidence");
        assert!(matches!(
            err,
            NominalError::ParentEvidenceRequired {
                before_treeish,
                names: required_names,
            } if before_treeish == "HEAD" && required_names == names
        ));
    }
    checkout.finish().expect("source intact");
}

/// Exercise every simple-tree boundary condition in `source_inventory`.
pub(super) fn qualify_inventory(name: &str) {
    let temp = tempfile::tempdir().expect("qualify inventory scratch");
    let base = temp.path().canonicalize().expect("physical base");
    inventory_controls(&base, name);
}

/// Build an isolated child test command with scrubbed compiler environment variables.
fn qualify_child_command(
    root: &Path,
    home: &Path,
    name: &str,
    mode: &str,
    rustflags: Option<&str>,
) -> Command {
    use std::env;
    let mut cmd = Command::new(env::current_exe().expect("test program"));
    cmd.args([
        "--exact",
        "nominal::tests::qualify::qualifies_clean_closed_library_without_receipt",
        "--nocapture",
    ])
    .env("RTI_TEST_QUALIFY_ROOT", root)
    .env("RTI_TEST_QUALIFY_MODE", mode)
    .env("RTI_TEST_QUALIFY_NAME", name)
    .env("HOME", home)
    .env("CARGO_HOME", "")
    .env_remove("RTI_PARENT_EVIDENCE")
    .env_remove("RUSTFLAGS")
    .env_remove("CARGO_ENCODED_RUSTFLAGS")
    .env_remove("RUSTC")
    .env_remove("RUSTC_WRAPPER")
    .env_remove("RUSTC_WORKSPACE_WRAPPER");
    if env::var_os("RUSTUP_HOME").is_none()
        && let Some(real_home) = env::var_os("HOME")
    {
        cmd.env("RUSTUP_HOME", PathBuf::from(real_home).join(".rustup"));
    }
    for (key, _) in env::vars_os() {
        if let Some(text) = key.to_str()
            && (text.starts_with("RUSTC")
                || text.starts_with("CARGO_PROFILE_")
                || text.starts_with("CARGO_UNSTABLE_")
                || text.starts_with("CARGO_PATCH_")
                || text.starts_with("CARGO_TARGET_")
                || (text.starts_with("CARGO_BUILD_")
                    && text != "CARGO_BUILD_BUILD_DIR"
                    && text != "CARGO_BUILD_JOBS"))
        {
            cmd.env_remove(&key);
        }
    }
    if let Some(flags) = rustflags {
        cmd.env("RUSTFLAGS", flags);
    }
    cmd
}

/// Create a committed closed library fixture for `qualify_env_mode`.
fn init_qualify_repo(base: &Path, with_cargo_config: bool) -> (PathBuf, PathBuf) {
    let root = base.join("closed-lib");
    fs::create_dir_all(root.join("src")).expect("closed lib src");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"closed\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("closed manifest");
    fs::write(root.join(".gitignore"), "/target/\n").expect("gitignore");
    fs::write(root.join("src/lib.rs"), "pub fn existing() -> u8 { 1 }\n").expect("closed lib");
    assert!(
        Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&root)
            .status()
            .expect("cargo lockfile")
            .success()
    );
    git(&root, &["init", "-q"]).expect("init closed lib");
    git(&root, &["add", "."]).expect("stage closed lib");
    git(
        &root,
        &[
            "-c",
            "user.name=RTI",
            "-c",
            "user.email=rti@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "initial closed library",
        ],
    )
    .expect("commit closed lib");
    let home = base.join("home");
    fs::create_dir_all(&home).expect("home");
    if with_cargo_config {
        fs::create_dir_all(home.join(".cargo")).expect("cargo home");
        fs::write(home.join(".cargo/config.toml"), "[net]\noffline = true\n")
            .expect("home cargo config");
    }
    (root, home)
}

/// Run one isolated environment-gate scenario for `nominal::qualify` and `enforced`.
fn qualify_env_mode(
    name: &str,
    mode: &str,
    with_cargo_config: bool,
    rustflags: Option<&str>,
    evidence: Option<OsString>,
) {
    use std::env;
    let control = "RTI_TEST_QUALIFY_ROOT";
    if let Some(root) = env::var_os(control) {
        let child_mode = env::var("RTI_TEST_QUALIFY_MODE").expect("qualify mode");
        let target_name = env::var("RTI_TEST_QUALIFY_NAME").expect("qualify name");
        qualify_child(Path::new(&root), &target_name, &child_mode);
        return;
    }
    let temp = tempfile::tempdir().expect("qualify scratch");
    let base = temp.path().canonicalize().expect("physical base");
    let (root, home) = init_qualify_repo(&base, with_cargo_config);
    let mut cmd = qualify_child_command(&root, &home, name, mode, rustflags);
    if let Some(value) = evidence {
        cmd.env("RTI_PARENT_EVIDENCE", value);
    }
    let out = cmd.output().expect("run qualify child");
    assert!(
        out.status.success(),
        "qualify mode {mode} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if mode == "custom-env" {
        let mut empty_rustc = qualify_child_command(&root, &home, name, "custom-env", None);
        empty_rustc.env("RUSTC", "");
        let empty_out = empty_rustc.output().expect("run empty RUSTC qualify child");
        assert!(
            empty_out.status.success(),
            "qualify empty RUSTC failed:\n{}\n{}",
            String::from_utf8_lossy(&empty_out.stdout),
            String::from_utf8_lossy(&empty_out.stderr)
        );
        let mut override_rustc =
            qualify_child_command(&root, &home, name, "override-rejected", None);
        override_rustc.env("RUSTC", "/bin/false");
        let override_out = override_rustc
            .output()
            .expect("run non-empty RUSTC qualify child");
        assert!(
            override_out.status.success(),
            "qualify override-rejected failed:\n{}\n{}",
            String::from_utf8_lossy(&override_out.stdout),
            String::from_utf8_lossy(&override_out.stderr)
        );
    }
}

/// Qualify a clean closed library with no Cargo config or custom compiler environment.
pub(super) fn qualify_clean_environment(name: &str) {
    qualify_env_mode(name, "clean", false, None, None);
}

/// Require explicit parent evidence when a home `.cargo/config.toml` file is present.
pub(super) fn qualify_cargo_config_gate(name: &str) {
    qualify_env_mode(name, "config", true, None, None);
}

/// Require explicit parent evidence when a custom compiler flag environment variable is set.
pub(super) fn qualify_custom_env_gate(name: &str) {
    qualify_env_mode(name, "custom-env", false, Some("-C opt-level=1"), None);
}

/// Accept a real captured parent receipt supplied through `RTI_PARENT_EVIDENCE`.
pub(super) fn qualify_with_parent_evidence_receipt(name: &str) {
    let temp = tempfile::tempdir().expect("qualify evidence scratch");
    let base = temp.path().canonicalize().expect("physical base");
    let (root, home) = init_qualify_repo(&base, true);
    let receipt_out = base.join("receipt-id");
    let mut capture_cmd = qualify_child_command(&root, &home, name, "valid-evidence", None);
    capture_cmd.env("RTI_TEST_QUALIFY_RECEIPT_OUT", &receipt_out);
    let cap = capture_cmd.output().expect("capture qualify receipt");
    assert!(
        cap.status.success(),
        "qualify capture failed:\n{}\n{}",
        String::from_utf8_lossy(&cap.stdout),
        String::from_utf8_lossy(&cap.stderr)
    );
    let receipt_id = fs::read_to_string(&receipt_out).expect("read captured receipt id");
    let mut verify_cmd = qualify_child_command(&root, &home, name, "valid-evidence", None);
    verify_cmd
        .env("RTI_TEST_QUALIFY_RECEIPT_OUT", &receipt_out)
        .env("RTI_PARENT_EVIDENCE", receipt_id.trim());
    let out = verify_cmd.output().expect("run qualify with valid receipt");
    assert!(
        out.status.success(),
        "qualify valid-evidence failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Reject a non-UTF-8 `RTI_PARENT_EVIDENCE` value with `InvalidEvidenceEncoding`.
pub(super) fn qualify_with_invalid_evidence_encoding(name: &str) {
    use std::os::unix::ffi::OsStringExt as _;
    qualify_env_mode(
        name,
        "invalid-encoding",
        true,
        None,
        Some(OsString::from_vec(vec![0xff])),
    );
}
