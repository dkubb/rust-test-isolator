//! Exercise parent evidence against a real disposable Git checkout and Cargo library.
#![expect(clippy::expect_used, reason = "a malformed fixture must fail its test")]

use super::BTreeSet;
use super::{
    Checkout, CheckoutError, GitTreeId, NominalError, Receipt, capture, enforced, expand_verus,
    git, object, store,
};
use core::iter;
use proptest::test_runner::{Config, FileFailurePersistence};
use std::ffi::OsString;
use std::fs;
use std::path::Path;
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
    use std::env;
    let config = root.join(".cargo/config.toml");
    for (key, path) in [
        (format!("config {}", config.display()), config),
        (
            String::from("producer"),
            env::current_exe().expect("test binary"),
        ),
    ] {
        let expected = git(
            root,
            &["hash-object", "--no-filters", path.to_str().expect("path")],
        )
        .expect("Git hash");
        assert_eq!(
            receipt
                .configuration
                .get(&key)
                .expect("configuration binding"),
            str::from_utf8(&expected).expect("hash bytes").trim_end()
        );
    }
    for name in ["rustc", "cargo", "rustc launcher", "cargo launcher"] {
        assert!(
            receipt.configuration.get(name).is_some_and(
                |hash| hash.len() >= 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            ),
            "{name}"
        );
    }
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

/// Create the exact previous candidate tree without depending on system Git author settings.
pub(super) fn receipt(name: &str, word: &str) {
    use core::mem::replace;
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
    let wrong = GitTreeId::try_new("0".repeat(checkout.tree().as_inner().len()))
        .expect("valid tree spelling");
    let initial = replace(&mut receipt.tree, wrong);
    let invalid =
        store(&root, &serde_json::to_vec(&receipt).expect("encoding")).expect("wrong receipt");
    assert!(matches!(
        supplied(Some(invalid.as_inner())).expect_err("incorrect tree"),
        NominalError::DifferentSourceTree
    ));
    receipt.tree = initial;
    receipt.expansions.remove(&super::ExpansionPhase::Tests);
    let missing =
        store(&root, &serde_json::to_vec(&receipt).expect("encoding")).expect("incomplete receipt");
    assert!(matches!(
        supplied(Some(missing.as_inner())).expect_err("incomplete targets"),
        NominalError::IncompleteEvidence
    ));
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
fn verifier_child(root: &Path) {
    let checkout = Checkout::capture(root, &root.join("target"), &[]).expect("fixture checkout");
    let config = super::configuration(&checkout, true).expect("verified configuration");
    let bundle = super::verus_bundle(root).expect("selected verifier directory");
    assert_eq!(bundle, root.parent().expect("base").join("tools"));
    let home_config = root.parent().expect("base").join("home/.cargo/config.toml");
    assert!(
        config.contains_key(&format!("config {}", home_config.display())),
        "empty CARGO_HOME must fall back to HOME/.cargo"
    );
    for (key, file) in [
        ("verus verus", "verus"),
        ("verus cargo-verus", "cargo-verus"),
        ("verus rust_verify", "rust_verify"),
        ("verus vstd.vir", "vstd.vir"),
        ("verus libvstd.rlib", "libvstd.rlib"),
        ("verus version.json", "version.json"),
        ("libverus_builtin.rlib", "libverus_builtin.rlib"),
        (
            "libverus_builtin_macros.dylib",
            "libverus_builtin_macros.dylib",
        ),
        ("verus solver", "solver"),
    ] {
        let path = bundle.join(file);
        let id = git(
            root,
            &["hash-object", "--no-filters", path.to_str().expect("path")],
        )
        .expect("hash");
        assert_eq!(
            config.get(key).expect("record actual verifier input"),
            str::from_utf8(&id).expect("digest").trim_end()
        );
    }
    checkout.finish().expect("source intact");
}

/// Check every selected verifier input against a fixture installation without invoking Z3.
pub(super) fn verifier_identity(word: &str) {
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
        verifier_child(root);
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
        fs::write(&file, format!("{name} {word}")).expect("tool bytes");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).expect("executable");
    }
    let path = env::var_os("PATH").expect("tool path");
    let search = env::join_paths(
        [decoy_dir, decoy_file, tools.clone()]
            .into_iter()
            .chain(env::split_paths(&path)),
    )
    .expect("PATH");
    let out = Command::new(env::current_exe().expect("test program"))
        .args([
            "--exact",
            "nominal::tests::capture::identifies_the_selected_verifier",
            "--nocapture",
        ])
        .env(control, &root)
        .env("HOME", &fake_home)
        .env("CARGO_HOME", "")
        .env("VERUS_Z3_PATH", tools.join("solver"))
        .env("PATH", search)
        .output()
        .expect("independent verifier selection");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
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

/// Exercise `nominal::qualify`, `source_inventory`, and environment gates in `enforced`.
pub(super) fn qualify_contract(name: &str) {
    use std::env;
    let control = "RTI_TEST_QUALIFY_ROOT";
    if let Some(root) = env::var_os(control) {
        let mode = env::var("RTI_TEST_QUALIFY_MODE").expect("qualify mode");
        let target_name = env::var("RTI_TEST_QUALIFY_NAME").expect("qualify name");
        qualify_child(Path::new(&root), &target_name, &mode);
        return;
    }
    let temp = tempfile::tempdir().expect("qualify scratch");
    let base = temp.path().canonicalize().expect("physical base");
    inventory_controls(&base, name);
    let root = base.join("closed-lib");
    fs::create_dir_all(root.join("src")).expect("closed lib src");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"closed\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("closed manifest");
    fs::write(root.join(".gitignore"), "/target/\n").expect("gitignore");
    fs::write(root.join("src/lib.rs"), "pub fn existing() -> u8 { 1 }\n").expect("closed lib");
    git(&root, &["init", "-q"]).expect("init closed lib");
    git(&root, &["add", "."]).expect("stage closed lib");
    git(
        &root,
        &[
            "-c",
            "user.name=RTI",
            "-c",
            "user.email=rti@example.invalid",
            "commit",
            "-q",
            "-m",
            "initial closed library",
        ],
    )
    .expect("commit closed lib");
    let clean_home = base.join("clean-home");
    fs::create_dir_all(&clean_home).expect("clean home");
    let config_home = base.join("config-home");
    fs::create_dir_all(config_home.join(".cargo")).expect("config home");
    fs::write(
        config_home.join(".cargo/config.toml"),
        "[net]\noffline = true\n",
    )
    .expect("config home cargo config");
    for (mode, home, rustflags) in [
        ("clean", &clean_home, None),
        ("config", &config_home, None),
        ("custom-env", &clean_home, Some("-C opt-level=1")),
    ] {
        let mut cmd = Command::new(env::current_exe().expect("test program"));
        cmd.args([
            "--exact",
            "nominal::tests::qualify::enforces_closed_inventory_and_environment_gates",
            "--nocapture",
        ])
        .env(control, &root)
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
        let out = cmd.output().expect("run qualify child");
        assert!(
            out.status.success(),
            "qualify mode {mode} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
