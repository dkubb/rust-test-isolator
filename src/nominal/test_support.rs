//! Exercise parent evidence against a real disposable Git checkout and Cargo library.
#![expect(clippy::expect_used, reason = "a malformed fixture must fail its test")]

use super::{Checkout, Receipt, capture, expand_verus, git};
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
        let bytes = git(root, &["cat-file", "blob", identity]).expect("expansion");
        let text = str::from_utf8(&bytes).expect("Rust source");
        assert_eq!(text.contains("harness_only_witness"), phase == "tests");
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

/// Create the exact previous candidate tree without depending on system Git author settings.
pub(super) fn receipt(name: &str, word: &str) {
    let temp = tempfile::tempdir().expect("fixture");
    let root = temp.path().canonicalize().expect("physical root");
    let source = previous(&root, name, word);
    let id = capture(&root).expect("capture actual parent");
    let value = git(&root, &["cat-file", "blob", &id]).expect("receipt object");
    let receipt: Receipt = serde_json::from_slice(&value).expect("receipt");
    let checkout = Checkout::capture(&root, &root.join("target"), &[]).expect("checkout");
    assert_eq!(receipt.tree.as_ref(), checkout.tree());
    contents(&root, &receipt);
    assert_eq!(
        receipt
            .expansions
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["library", "tests"]
    );
    for identity in receipt.expansions.values() {
        let expansion = git(&root, &["cat-file", "blob", identity]).expect("stored expansion");
        let expanded = String::from_utf8(expansion).expect("expanded Rust");
        assert!(expanded.contains("width"));
        assert!(expanded.contains(word));
    }
    checkout.finish().expect("complete");
    fs::write(root.join("src/lib.rs"), format!("{source}\n")).expect("unsaved parent commit");
    let error = capture(&root).expect_err("dirty capture").to_string();
    assert!(error.contains("checked-out HEAD"), "{error}");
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
    assert!(
        capture(&repo)
            .expect_err("external library capture")
            .to_string()
            .contains("outside the captured checkout")
    );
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
    assert!(
        capture(&repo)
            .expect_err("external manifest")
            .to_string()
            .contains("mutable paths outside the captured checkout")
    );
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
    assert!(
        capture(&repo)
            .expect_err("unavailable Unicode normalization")
            .to_string()
            .contains("normalized parent evidence")
    );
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
    assert!(absent.to_string().contains("omitted rustc"));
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
    assert!(misleading.to_string().contains("did not select vstd"));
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
    assert!(duplicate.to_string().contains("ambiguous vstd externs"));
    let missing = expand_verus(
        temp.path(),
        [
            "missing-rti-compiler-for-invalid-arguments",
            "-Zunpretty=expanded",
        ]
        .map(OsString::from),
    )
    .expect_err("missing prelude");
    assert!(missing.to_string().contains("did not select vstd"));
}
