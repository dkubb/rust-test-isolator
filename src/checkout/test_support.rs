//! Disposable checkout fixtures shared by the named boundary and property suites.
#![expect(
    clippy::expect_used,
    reason = "an invalid Git or filesystem fixture must fail its test"
)]

use super::{CheckoutError, CheckoutFailure, InputPaths};
use crate::mutation::MutantId;
use crate::workspace::SourcePath;
use crate::{EditSpan, SourceSubstitution};
use core::slice::from_ref;
use proptest::test_runner::{Config, FileFailurePersistence};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc;

/// Subprocess probe invoked via `--exact --ignored` by `Checkout::capture_attested` suites.
#[test]
#[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
fn assert_boundary_root_replacement_returns_superseded() {
    use std::env;
    let root = PathBuf::from(env::var_os("RTI_TEST_CAPTURE_ROOT").expect("capture root"));
    let target = root.join("target");
    let err = super::Checkout::capture_attested(&root, &target, &[])
        .expect_err("root change during capture must fail boundary with Superseded");
    assert_eq!(
        err,
        CheckoutFailure::Superseded(String::from("superseded: checkout root identity changed"))
    );
}

/// Store generated replay inputs at the project's declared optional output.
pub(super) fn cases(count: u32) -> Config {
    Config {
        cases: count,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
            "proptest-regressions/lib.txt",
        ))),
        ..Config::default()
    }
}

/// Locate the real `git` executable on the current `PATH` for subprocess wrapper fixtures.
pub(super) fn resolve_real_git() -> PathBuf {
    use std::env;
    let path_var = env::var_os("PATH").expect("PATH must be set");
    env::split_paths(&path_var)
        .map(|dir| dir.join("git"))
        .find(|candidate| candidate.is_file())
        .expect("git executable must exist on PATH")
}

/// Execute one checked fixture Git command and return its text response.
pub(super) fn git(root: &Path, args: &[&str]) -> String {
    let output = super::git_command(root)
        .env_remove("GIT_DEFAULT_HASH")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultObjectFormat=sha1",
            "-c",
            "user.name=RTI fixture",
            "-c",
            "user.email=rti@example.invalid",
        ])
        .args(args)
        .output()
        .expect("run fixture Git");
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("Git output")
        .trim_end_matches('\n')
        .to_owned()
}

/// The temporary repository remains alive for the complete scenario.
pub(super) struct Fixture {
    /// Own the directory until the scenario completes.
    pub _dir: tempfile::TempDir,
    /// Normalized root and seed paths.
    pub paths: InputPaths,
}

impl Fixture {
    /// Initialize a workspace whose only allowed seed is the libtest seed.
    pub(super) fn create() -> Self {
        let dir = tempfile::tempdir().expect("temporary checkout");
        let root = dir.path().canonicalize().expect("canonical checkout");
        git(&root, &["init", "--quiet"]);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='test-case'\nversion='0.0.0'\n",
        )
        .expect("manifest");
        fs::write(root.join(".gitignore"), "/target/\n").expect("ignore target");
        let paths = InputPaths::resolve(
            &root,
            &root.join("target"),
            &[PathBuf::from("proptest-regressions/lib.txt")],
        )
        .expect("valid checkout paths");
        Self { _dir: dir, paths }
    }
    /// Add or replace one workspace file, creating its parent.
    pub(super) fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.paths.root.join(name);
        fs::create_dir_all(path.parent().expect("workspace parent")).expect("parent");
        fs::write(path, bytes).expect("source bytes");
    }
    /// Record the staged representation as a Git commit.
    pub(super) fn commit(&self) {
        git(&self.paths.root, &["add", "-A"]);
        git(&self.paths.root, &["commit", "--quiet", "-m", "fixture"]);
    }
}

/// Resolve the executing directory through the native Git command independently.
pub(super) fn current_directory(name: &str) {
    use std::env;
    if let Some(expected) = env::var_os("RTI_TEST_EXPECT_ROOT") {
        let root = super::root().expect("current repository under inherited Git overrides");
        assert_eq!(root, PathBuf::from(expected));
        let snapshot =
            super::Checkout::capture(&root, Path::new("target"), &[]).expect("current checkout");
        assert_eq!(
            snapshot.tree().as_inner(),
            &env::var("RTI_TEST_EXPECT_TREE").expect("committed source tree")
        );
        return;
    }
    let primary = Fixture::create();
    primary.write("tracked-input", name.as_bytes());
    primary.write(".gitignore", b"/target/\n/tracked-input\n");
    git(&primary.paths.root, &["add", "-f", "tracked-input"]);
    primary.commit();
    let expected_tree = git(&primary.paths.root, &["rev-parse", "HEAD^{tree}"]);
    let external = Fixture::create();
    external.write("foreign-input", b"elsewhere");
    external.commit();
    let other_git = external.paths.root.join(".git");
    let child = Command::new(env::current_exe().expect("test executable"))
        .args(["--exact", "checkout::tests::root::enforces_its_contract"])
        .current_dir(&primary.paths.root)
        .env("RTI_TEST_EXPECT_ROOT", &primary.paths.root)
        .env("RTI_TEST_EXPECT_TREE", expected_tree)
        .env("GIT_DIR", &other_git)
        .env("GIT_COMMON_DIR", &other_git)
        .env("GIT_WORK_TREE", &external.paths.root)
        .env("GIT_INDEX_FILE", other_git.join("index"))
        .env("GIT_OBJECT_DIRECTORY", other_git.join("objects"))
        .output()
        .expect("run under inherited Git repository redirects");
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
}

/// Capture one configured checkout for a test.
pub(super) fn checkout(fixture: &Fixture) -> super::Checkout {
    super::Checkout::capture(
        &fixture.paths.root,
        Path::new("target"),
        &[PathBuf::from("proptest-regressions/lib.txt")],
    )
    .expect("captured checkout")
}

/// Run `body` with a `Checkout` backed by a synthetic watch that echoes only boundary markers
/// and invokes `on_marker(marker_index, marker_path, sender)` before echoing each marker.
pub(super) fn with_silent_watch_on_marker<R>(
    fixture: &Fixture,
    seeds: &[PathBuf],
    mut on_marker: impl FnMut(usize, &Path, &mpsc::Sender<notify::Result<notify::Event>>) + Send,
    body: impl FnOnce(&super::Checkout, &mpsc::Sender<notify::Result<notify::Event>>) -> R,
) -> R {
    use notify::event::CreateKind;
    use notify::{Event, EventKind};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    /// Signal the marker echo thread to stop even if `body` unwinds on assertion failure.
    struct StopOnDrop<'flag>(&'flag AtomicBool);

    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let paths = InputPaths::resolve(&fixture.paths.root, Path::new("target"), seeds)
        .expect("resolved fixture paths");
    let (watch, send) = super::watch::test_support::stream_for_paths(&paths);
    let markers_dir = super::watch::test_support::markers_dir(&watch);
    let tree = super::git::capture(&paths, |path, meta| watch.capture_file(path, meta))
        .expect("captured silent checkout tree");
    watch.bind_tree(&tree).expect("bind silent checkout tree");
    let snapshot = super::Checkout {
        paths,
        tree,
        watch,
        blobs: super::git::BlobStore::default(),
        cache: super::git::WorkingCache::default(),
    };
    let done = AtomicBool::new(false);
    let marker_sender = send.clone();
    thread::scope(|scope| {
        let echo = scope.spawn(|| {
            let mut seen = BTreeSet::new();
            let mut index: usize = 0;
            while !done.load(Ordering::Acquire) {
                if let Ok(entries) = fs::read_dir(&markers_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if seen.insert(path.clone()) {
                            index = index.wrapping_add(1);
                            on_marker(index, &path, &marker_sender);
                            let _sent = marker_sender
                                .send(Ok(
                                    Event::new(EventKind::Create(CreateKind::File)).add_path(path)
                                ));
                        }
                    }
                }
                thread::sleep(Duration::from_millis(1));
            }
        });
        let result = {
            let _stop = StopOnDrop(&done);
            body(&snapshot, &send)
        };
        echo.join().expect("marker echo thread finished cleanly");
        result
    })
}

/// Run `body` with a `Checkout` backed by a synthetic watch that echoes only boundary markers.
pub(super) fn with_silent_watch<R>(
    fixture: &Fixture,
    seeds: &[PathBuf],
    body: impl FnOnce(&super::Checkout, &mpsc::Sender<notify::Result<notify::Event>>) -> R,
) -> R {
    with_silent_watch_on_marker(fixture, seeds, |_, _, _| (), body)
}

/// Confirm reads remain anchored in the captured tree, including uncommitted source bytes.
pub(super) fn captured_file(name: &str, source: &[u8]) {
    let fixture = Fixture::create();
    fixture.write(name, b"committed source");
    fixture.commit();
    fixture.write(name, source);
    let image = checkout(&fixture);
    fixture.write(name, b"later save");
    assert_eq!(
        image
            .working_file(Path::new(name))
            .expect("captured working file"),
        Some(source.to_vec())
    );
    assert_eq!(
        image
            .working_file(Path::new("absent.rs"))
            .expect("absent working file"),
        None
    );
    let _rejected = image
        .working_file(Path::new("../outside.rs"))
        .expect_err("outside the captured tree");
}

/// Check identity and bytes from the same captured tree.
pub(super) fn captured_blob(name: &str, source: &[u8]) {
    let fixture = Fixture::create();
    fixture.write(name, source);
    let image = checkout(&fixture);
    let hash = super::GitBlobId::try_new(git(
        image.root(),
        &["rev-parse", &format!("{}:{name}", image.tree())],
    ))
    .expect("canonical captured blob ID");
    fixture.write(name, b"later save");
    let fetch = |path: &Path| {
        [
            super::git::identified_blob(image.root(), image.tree(), path),
            image.working_blob(path),
        ]
    };
    for result in fetch(Path::new(name)) {
        assert_eq!(
            result.expect("captured blob"),
            Some((hash.clone(), source.to_vec()))
        );
    }
    for result in fetch(Path::new("absent.rs")) {
        assert_eq!(result.expect("absent blob"), None);
    }
    for invalid in [Path::new(""), Path::new("../outside.rs")] {
        for result in fetch(invalid) {
            assert!(matches!(
                result.expect_err("invalid path"),
                CheckoutError::ExpectedRelativeFile { path } if path == invalid
            ));
        }
    }
}

/// Reject invalid target directories and regression seed paths before capture.
fn invalid_capture_inputs(root: &Path, name: &str) {
    for target in [root.to_owned(), root.parent().expect("parent").to_owned()] {
        assert!(matches!(
            super::Checkout::capture(root, &target, &[]).expect_err("distinct target"),
            CheckoutError::CargoTargetDistinct
        ));
    }
    assert!(matches!(
        super::Checkout::capture(root, &root.join("target/../source"), &[])
            .expect_err("unresolved parent target"),
        CheckoutError::CargoTargetUnresolvedParent { path }
            if path == root.join("target/../source")
    ));
    assert!(matches!(
        super::Checkout::capture(root, &root.join(name), &[]).expect_err("in-checkout non-target"),
        CheckoutError::CargoTargetAncestorNotDir { path } if path == root.join(name)
    ));
    for seed in [
        PathBuf::from("../proptest-regressions/lib.txt"),
        root.join("proptest-regressions/lib.txt"),
        PathBuf::from("proptest-regressions/other.log"),
    ] {
        assert!(matches!(
            super::Checkout::capture(root, Path::new("target"), from_ref(&seed))
                .expect_err("invalid seed"),
            CheckoutError::UnexpectedSeedPath { path } if path == seed
        ));
    }
    let missing_manifest_seed = PathBuf::from("missing/proptest-regressions/lib.txt");
    assert!(matches!(
        super::Checkout::capture(root, Path::new("target"), from_ref(&missing_manifest_seed))
            .expect_err("seed without manifest"),
        CheckoutError::SeedMissingManifest { path } if path == missing_manifest_seed
    ));
}

/// Enforce path and restoration restrictions before beginning a campaign.
pub(super) fn capture_paths(name: &str) {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::create();
    let root = &fixture.paths.root;
    fixture.write(name, b"current");
    invalid_capture_inputs(root, name);
    let nested_seed = PathBuf::from("proptest-regressions/nested/module.txt");
    super::Checkout::capture(root, Path::new("target"), &[nested_seed])
        .expect("nested seed belongs to the root package");
    direct_seeds(&fixture);
    let blocked_seed = PathBuf::from(name).join("proptest-regressions/lib.txt");
    let inaccessible_parent = root.join(name).join("proptest-regressions");
    let original_error = inaccessible_parent
        .symlink_metadata()
        .expect_err("file cannot contain a seed directory");
    assert!(matches!(
        super::Checkout::capture(root, Path::new("target"), &[blocked_seed])
            .expect_err("seed admission must preserve the filesystem error"),
        CheckoutError::Io(err) if err.kind() == original_error.kind()
    ));
    fixture.write(
        "member/Cargo.toml",
        b"[package]\nname='member'\nversion='0.0.0'\n",
    );
    let expected = checkout(&fixture);
    let member = super::Checkout::capture(&root.join("member"), Path::new("target"), &[])
        .expect("nested working directory");
    assert_eq!(member.root(), root);
    assert_eq!(member.tree(), expected.tree());
    drop((expected, member));
    let external = tempfile::tempdir().expect("external cache");
    let seed_parent = root.join("proptest-regressions");
    fixture.write(".gitignore", b"/target/\n/proptest-regressions\n");
    symlink(external.path(), &seed_parent).expect("ignored seed directory redirect");
    assert!(matches!(
        super::Checkout::capture(
            root,
            Path::new("target"),
            &[PathBuf::from("proptest-regressions/lib.txt")]
        )
        .expect_err("seed output would escape through ignored parent"),
        CheckoutError::SeedParentNotDir { path } if path == Path::new("proptest-regressions")
    ));
    fs::remove_file(&seed_parent).expect("remove seed link");
    external_cache(&fixture, external.path(), name);
    fixture.write("target/verus-mutants/in-place-original.json", b"record");
    assert!(matches!(
        super::Checkout::capture(root, Path::new("target"), &[]).expect_err("outstanding backup"),
        CheckoutError::BackupRequiresRecovery { state }
            if state == root.join("target/verus-mutants")
    ));
    fs::remove_dir_all(root.join("target")).expect("clear fixture outputs");
    fixture.write("target/verus-mutants", b"regular file");
    let failure = fs::create_dir_all(root.join("target/verus-mutants"))
        .expect_err("cannot create directory over a file");
    let rejected = super::Checkout::capture(root, Path::new("target"), &[])
        .expect_err("preserve filesystem failure");
    assert!(matches!(rejected, CheckoutError::Io(err) if err.kind() == failure.kind()));
    fs::remove_dir_all(root.join("target")).expect("clear blocked output");
    symlink(external.path(), root.join("target")).expect("redirect state path");
    assert!(matches!(
        super::Checkout::capture(root, Path::new("target"), &[]).expect_err("unsafe state path"),
        CheckoutError::MutationStateSymlink
    ));
    assert!(
        !external.path().join("verus-mutants").exists(),
        "rejected output escaped the checkout"
    );
}

/// Require direct `.proptest-regressions` seeds to pair with a physical Rust source file.
fn direct_seeds(fixture: &Fixture) {
    let root = &fixture.paths.root;
    fixture.write("src/direct.rs", b"pub fn direct() {}\n");
    let direct_seed = PathBuf::from("src/direct.proptest-regressions");
    super::Checkout::capture(root, Path::new("target"), &[direct_seed])
        .expect("direct seed belongs to an existing Rust source file");
    let orphan_seed = PathBuf::from("src/missing.proptest-regressions");
    assert!(matches!(
        super::Checkout::capture(root, Path::new("target"), from_ref(&orphan_seed))
            .expect_err("direct seed requires a physical Rust source file"),
        CheckoutError::SeedMissingSource { path } if path == orphan_seed
    ));
}

/// Exercise external Cargo cache resolution and forbidden redirects into source.
fn external_cache(fixture: &Fixture, external: &Path, name: &str) {
    use std::os::unix::fs::symlink;
    let root = &fixture.paths.root;
    super::Checkout::capture(root, external, &[]).expect("external target");
    let sibling = Path::new("..").join(external.file_name().expect("external cache basename"));
    super::Checkout::capture(root, &sibling, &[])
        .expect("existing sibling cache addressed through parent");
    super::Checkout::capture(root, &sibling.join("new/build"), &[])
        .expect("pending child of a sibling cache");
    fixture.write("src/lib.rs", b"pub fn checked() {}");
    let metadata = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .env("CARGO_TARGET_DIR", sibling.join("target"))
        .current_dir(root)
        .output()
        .expect("Cargo metadata");
    assert!(
        metadata.status.success(),
        "{}",
        String::from_utf8_lossy(&metadata.stderr)
    );
    let project: serde_json::Value =
        serde_json::from_slice(&metadata.stdout).expect("metadata JSON");
    let actual = project
        .get("target_directory")
        .and_then(serde_json::Value::as_str)
        .expect("Cargo target");
    super::Checkout::capture(root, Path::new(actual), &[])
        .expect("the actual target reported by Cargo");
    let through_file = root.join(name).join("child");
    assert!(matches!(
        super::Checkout::capture(root, &through_file, &[])
            .expect_err("a file cannot be a cache ancestor"),
        CheckoutError::CargoTargetResolve { path, source }
            if path == through_file && !source.to_string().is_empty()
    ));
    let unresolved = Path::new("missing-component/../target");
    assert!(matches!(
        super::Checkout::capture(root, unresolved, &[]).expect_err("unresolved parent step"),
        CheckoutError::CargoTargetUnresolvedParent { path } if path == root.join(unresolved)
    ));
    fs::create_dir_all(root.join("source")).expect("source directory");
    symlink(root.join("source"), external.join("redirect")).expect("external link into source");
    assert!(matches!(
        super::Checkout::capture(root, &sibling.join("redirect/new"), &[])
            .expect_err("would write to source"),
        CheckoutError::CheckoutTargetNotUnderTarget
    ));
    symlink(root, external.join("ancestor")).expect("external link to checkout root");
    assert!(matches!(
        super::Checkout::capture(root, &sibling.join("ancestor"), &[])
            .expect_err("root cache alias"),
        CheckoutError::CargoTargetDistinct
    ));
    symlink(external.join("absent"), external.join("dangling")).expect("dangling cache link");
    assert!(matches!(
        super::Checkout::capture(root, &sibling.join("dangling/new"), &[])
            .expect_err("dangling cache prefix"),
        CheckoutError::CargoTargetResolve { path, source }
            if path.ends_with("dangling") && !source.to_string().is_empty()
    ));
}

/// Return the captured repository independent of caller-relative paths.
pub(super) fn anchored(name: &str) {
    let fixture = Fixture::create();
    fixture.write(name, b"original");
    assert_eq!(checkout(&fixture).root(), fixture.paths.root);
}

/// The working input identity equals the Git tree at capture time.
pub(super) fn tree(name: &str) {
    let fixture = Fixture::create();
    fixture.write(name, b"original");
    fixture.commit();
    assert_eq!(
        checkout(&fixture).tree().as_inner(),
        &git(&fixture.paths.root, &["rev-parse", "HEAD^{tree}"])
    );
    fixture.write(name, b"dirty");
    assert_ne!(
        checkout(&fixture).tree().as_inner(),
        &git(&fixture.paths.root, &["rev-parse", "HEAD^{tree}"])
    );
}

/// Exercise comparison selection through the held snapshot.
pub(super) fn compare(name: &str) {
    let fixture = Fixture::create();
    fixture.write(name, b"original");
    fixture.commit();
    fixture.write(name, b"dirty");
    let snapshot = checkout(&fixture);
    let changes = snapshot.compare(None).expect("changed checkout");
    assert_eq!(changes.len(), 1);
    let change = changes.first().expect("one change");
    assert_eq!(change.path, Path::new(name));
    assert_eq!(change.content.before(), Some(b"original".as_slice()));
    assert_eq!(change.working.as_deref(), Some(b"dirty".as_slice()));
}

/// After an unexpected event, subsequent checks retain the first failure.
pub(super) fn foreign(name: &str) {
    let fixture = Fixture::create();
    fixture.write(name, b"original");
    let snapshot = checkout(&fixture);
    fixture.write(name, b"changed");
    let reason = if let CheckoutError::Failure(CheckoutFailure::Superseded(detail)) = snapshot
        .watch
        .boundary(None)
        .expect_err("foreign write recognized")
    {
        Some(detail)
    } else {
        None
    }
    .expect("expected CheckoutFailure::Superseded");
    assert!(reason.contains(name));
    assert!(matches!(
        snapshot.check().expect_err("latch must persist"),
        CheckoutError::Failure(CheckoutFailure::Superseded(detail)) if detail == reason
    ));
}

/// Final checks observe the runner backup and the permitted seed's complete history.
pub(super) fn finish(name: &str) {
    let fixture = Fixture::create();
    let seed = "proptest-regressions/lib.txt";
    fixture.write(seed, name.as_bytes());
    let snapshot = checkout(&fixture);
    fixture.write(seed, format!("{name}\nnew").as_bytes());
    snapshot.finish().expect("seed append");
    fixture.write(seed, b"");
    assert!(matches!(
        snapshot.finish().expect_err("lost regression"),
        CheckoutError::Failure(CheckoutFailure::Superseded(detail))
            if detail.contains("regression seeds")
    ));
    fixture.write(seed, name.as_bytes());
    let backup = "target/verus-mutants/in-place-original.json";
    fixture.write(backup, b"pending");
    assert!(matches!(
        snapshot.finish().expect_err("unfinished restoration"),
        CheckoutError::Failure(CheckoutFailure::Incomplete(detail))
            if detail.contains("incomplete restoration") && detail.contains(backup)
    ));
    fixture.write("unexpected", name.as_bytes());
    assert!(matches!(
        snapshot
            .finish()
            .expect_err("external write during mutation"),
        CheckoutError::Failure(CheckoutFailure::Superseded(detail)) if detail.contains(backup)
    ));
    assert_eq!(
        fs::read(fixture.paths.root.join("unexpected")).expect("newer edit"),
        name.as_bytes()
    );
}

/// Exercise the independent source witness even when an unrelated message uses identical wording.
pub(super) fn attested(name: &str) {
    use super::CheckoutFailure::{Incomplete, Superseded};
    let fixture = Fixture::create();
    fixture.write(name, b"original");
    let seed = "proptest-regressions/lib.txt";
    fixture.write(seed, name.as_bytes());
    let captured = checkout(&fixture);
    let mut missing_tool = Command::new(fixture.paths.root.join("missing-tool"));
    captured
        .run(&mut missing_tool, &[])
        .expect_err("missing executable");
    captured
        .finish_attested()
        .expect("unchanged source after command failure");
    fixture.write(seed, b"");
    assert!(matches!(captured.finish_attested(), Err(Superseded(detail)) if detail.contains(seed)));
    fixture.write(seed, name.as_bytes());
    fixture.write(name, b"new bytes");
    let supersession = captured.finish_attested().expect_err("source write");
    assert!(matches!(&supersession, Superseded(detail) if detail.contains(name)));
    let diagnostic = supersession.to_string();
    let unrelated = checkout(&fixture);
    unrelated
        .watch
        .remember(Err::<(), _>(super::CheckoutError::Failure(Incomplete(
            diagnostic.clone(),
        ))))
        .expect_err("adapter failed");
    assert_eq!(unrelated.finish_attested(), Err(Incomplete(diagnostic)));
    let backup = "target/verus-mutants/in-place-original.json";
    fixture.write(backup, b"pending");
    assert!(
        matches!(captured.finish_attested(), Err(Superseded(detail)) if detail.contains(backup))
    );
    assert!(
        matches!(unrelated.finish_attested(), Err(Incomplete(detail)) if detail.contains(backup))
    );
}

/// Preserve the child exit status and each output stream.
pub(super) fn command(name: &str) {
    let fixture = Fixture::create();
    fixture.write("input", b"original");
    let snapshot = checkout(&fixture);
    let mut invocation = Command::new("/bin/sh");
    invocation.args([
        "-c",
        "printf '%s' \"$1\"; printf trouble >&2; exit 7",
        "sh",
        name,
    ]);
    let output = snapshot
        .run(&mut invocation, &[])
        .expect("supervised child");
    assert_eq!(output.status.code(), Some("7".parse().expect("exit code")));
    assert_eq!(output.stdout, name.as_bytes());
    assert_eq!(output.stderr, b"trouble");
    let mutant_id = name.replace(' ', "-");
    let edit = super::Edit {
        id: MutantId::try_new(mutant_id.clone()).expect("valid fixture mutant ID"),
        path: SourcePath::try_new("input".to_owned()).expect("valid fixture source path"),
        substitution: Arc::new(
            SourceSubstitution::try_new(
                EditSpan::try_new(0, 8).expect("valid span"),
                String::from("original"),
                String::from("mutated"),
            )
            .expect("valid fixture substitution"),
        ),
    };
    let mut runner = super::campaign::test_support::invoke("omit-restore");
    runner
        .current_dir(&fixture.paths.root)
        .env("RTI_TEST_MUTANT", &mutant_id);
    let failed = snapshot
        .run(&mut runner, &[edit])
        .expect_err("runner omitted restoration");
    let failed_text = crate::format_error_chain(&failed);
    assert!(matches!(
        failed,
        CheckoutError::CampaignRecovered {
            err,
            record,
            recovery: super::RecoveryOutcome::NotAttempted,
        } if matches!(
            err.as_ref(),
            CheckoutError::IncompleteSourceBytes { detail }
                if detail.contains("restored bytes differ")
        ) && record.ends_with("in-place-original.json")
    ));
    assert_eq!(
        fs::read(fixture.paths.root.join("input")).expect("remaining mutant"),
        b"mutated"
    );
    assert!(failed_text.contains(&mutant_id));
    assert!(matches!(
        snapshot.check().expect_err("failed session stays terminal"),
        CheckoutError::Failure(CheckoutFailure::Incomplete(detail)) if detail == failed_text
    ));
    assert!(matches!(
        snapshot
            .run(&mut Command::new("missing-second-command"), &[])
            .expect_err("no further command may launch"),
        CheckoutError::Failure(CheckoutFailure::Incomplete(detail)) if detail == failed_text
    ));
    assert!(matches!(
        snapshot.finish().expect_err("failed session cannot attest"),
        CheckoutError::Failure(CheckoutFailure::Incomplete(detail)) if detail == failed_text
    ));
    foreign_write(name);
}

/// A watcher failure retains the original cause while the failing process names its recovery record.
fn foreign_write(name: &str) {
    let fixture = Fixture::create();
    fixture.write("input", b"original");
    let snapshot = checkout(&fixture);
    let backup = "target/verus-mutants/in-place-original.json";
    fixture.write(backup, b"recovery information");
    let mutant_id = name.replace(' ', "-");
    let edit = super::Edit {
        id: MutantId::try_new(mutant_id.clone()).expect("valid fixture mutant ID"),
        path: SourcePath::try_new("input".to_owned()).expect("valid fixture source path"),
        substitution: Arc::new(
            SourceSubstitution::try_new(
                EditSpan::try_new(0, 8).expect("valid span"),
                String::from("original"),
                String::from("mutated"),
            )
            .expect("valid fixture substitution"),
        ),
    };
    let mut runner = super::campaign::test_support::invoke("foreign");
    runner
        .current_dir(&fixture.paths.root)
        .env("RTI_TEST_MUTANT", &mutant_id);
    let failed = snapshot
        .run(&mut runner, &[edit])
        .expect_err("runner wrote an unauthorized file");
    let cause = if let CheckoutError::Failure(CheckoutFailure::Superseded(detail)) =
        snapshot.check().expect_err("superseded checkout")
    {
        Some(detail)
    } else {
        None
    }
    .expect("expected superseded checkout failure");
    assert!(cause.contains("other"));
    assert!(matches!(
        failed,
        CheckoutError::CampaignRecovered {
            err,
            record,
            recovery: super::RecoveryOutcome::Failed(_) | super::RecoveryOutcome::Restored,
        } if matches!(
            err.as_ref(),
            CheckoutError::Failure(CheckoutFailure::Superseded(detail)) if *detail == cause
        ) && record.ends_with(backup)
    ));
    assert!(matches!(
        snapshot.finish().expect_err("recovery required"),
        CheckoutError::Failure(CheckoutFailure::Superseded(detail)) if detail.contains(backup)
    ));
}

/// A dirty owner is read at the before, selected and working endpoints even when only its external test changed.
pub(super) fn endpoints(name: &str) {
    let fixture = Fixture::create();
    let owner = format!("src/{name}.rs");
    let test = "tests/external.rs";
    fixture.write(&owner, b"committed owner");
    fixture.write(test, b"original test");
    fixture.commit();
    fixture.write(test, b"selected test");
    fixture.commit();
    fixture.write(&owner, b"dirty owner");
    fixture.write(test, b"working test");
    let checkout = checkout(&fixture);
    let comparison = checkout
        .comparison(Some("HEAD"))
        .expect("test-only comparison");
    assert_eq!(
        comparison.left_endpoint(),
        git(&fixture.paths.root, &["rev-parse", "HEAD^"])
    );
    assert_eq!(comparison.changes().len(), 1);
    assert_eq!(
        comparison.changes().first().expect("changed test").path,
        Path::new(test)
    );
    reject_directory(&comparison);
    let owner_path = Path::new(&owner);
    assert_eq!(
        comparison
            .before(owner_path)
            .expect("parent owner")
            .as_deref(),
        Some(b"committed owner".as_slice())
    );
    assert_eq!(
        comparison
            .after(owner_path)
            .expect("selected owner")
            .as_deref(),
        Some(b"committed owner".as_slice())
    );
    assert_eq!(
        comparison
            .working(owner_path)
            .expect("captured owner")
            .as_deref(),
        Some(b"dirty owner".as_slice())
    );
    let path = Path::new(test);
    assert_eq!(
        comparison.before(path).expect("parent test").as_deref(),
        Some(b"original test".as_slice())
    );
    assert_eq!(
        comparison.after(path).expect("selected test").as_deref(),
        Some(b"selected test".as_slice())
    );
    assert_eq!(
        comparison.working(path).expect("captured test").as_deref(),
        Some(b"working test".as_slice())
    );
    // Repoint HEAD and alter the checkout after selection. All three readers retain the evidence for the original request.
    fixture.write(test, b"later");
    fixture.commit();
    assert_eq!(
        comparison.before(path).expect("pinned parent").as_deref(),
        Some(b"original test".as_slice())
    );
    assert_eq!(
        comparison.after(path).expect("pinned selection").as_deref(),
        Some(b"selected test".as_slice())
    );
    assert_eq!(
        comparison
            .working(path)
            .expect("pinned working source")
            .as_deref(),
        Some(b"working test".as_slice())
    );
    assert_eq!(
        comparison
            .before(Path::new("absent"))
            .expect("absent in parent"),
        None
    );
    assert_eq!(
        comparison
            .after(Path::new("absent"))
            .expect("absent in selection"),
        None
    );
    assert_eq!(
        comparison
            .working(Path::new("absent"))
            .expect("absent in working tree"),
        None
    );
}

/// Directory pathspecs never identify a regular file at any pinned endpoint.
fn reject_directory(comparison: &super::Comparison<'_>) {
    let directory = Path::new("src/");
    for result in [
        comparison.before(directory),
        comparison.after(directory),
        comparison.working(directory),
    ] {
        assert!(matches!(
            result.expect_err("directory lookup must not return its first child"),
            CheckoutError::DifferentGitPath { path } if path == directory
        ));
    }
}

/// Only the input and contents recorded in the source tree can satisfy this artifact's rule.
pub(super) fn check_artifact(name: &str, contents: &[u8]) {
    use super::validate_test_inputs;
    use std::os::unix::fs::symlink;

    let checkout = tempfile::tempdir().expect("fixture directory");
    let root = checkout.path().canonicalize().expect("resolve fixture");
    git(&root, &["init", "--quiet"]);
    let source = root.join(name);
    fs::write(&source, contents).expect("write declared input");
    git(&root, &["add", "--", name]);
    let tree =
        super::GitTreeId::try_new(git(&root, &["write-tree"])).expect("canonical captured tree ID");
    let executable = root.join("example");
    let depfile = executable.with_added_extension("d");
    let escaped = name.replace(' ', "\\ ");
    let rule = format!(
        "{}: {escaped}\n\n{escaped}:\n\n# env-dep:RTI_EXAMPLE=ends-in-a-colon:\n",
        executable.display()
    );
    fs::write(&depfile, &rule).expect("write artifact dependency list");
    validate_test_inputs(&root, &tree, &executable).expect("captured input must validate");
    let mut changed = contents.to_vec();
    changed.push(0);
    fs::write(&source, changed).expect("change captured source");
    let rejection = validate_test_inputs(&root, &tree, &executable)
        .expect_err("changed input must invalidate the artifact");
    assert!(matches!(
        rejection,
        CheckoutError::TestInputAbsentOrChanged {
            path,
            tree: found_tree,
        } if path == source && found_tree == tree
    ));
    fs::write(&source, contents).expect("restore captured source");
    fs::write(root.join("extra"), contents).expect("write untracked source");
    fs::write(
        &depfile,
        format!(
            "{}: {escaped} extra\n\n{escaped}:\nextra:\n",
            executable.display()
        ),
    )
    .expect("write second input in dependency rule");
    let missing = validate_test_inputs(&root, &tree, &executable)
        .expect_err("all reported inputs must be captured");
    assert!(matches!(
        missing,
        CheckoutError::TestInputAbsentOrChanged {
            path,
            tree: found_tree,
        } if path == root.join("extra") && found_tree == tree
    ));
    symlink(&source, root.join("alias")).expect("create uncaptured alias to tracked input");
    fs::write(
        &depfile,
        format!("{}: alias\n\nalias:\n", executable.display()),
    )
    .expect("write aliased input rule");
    let aliased = validate_test_inputs(&root, &tree, &executable)
        .expect_err("the compiler traversed an uncaptured symlink");
    assert!(matches!(
        aliased,
        CheckoutError::TestInputSymlink { path } if path == root.join("alias")
    ));
    fs::write(&depfile, format!("{rule}{rule}")).expect("write ambiguous dependency rules");
    let ambiguous = validate_test_inputs(&root, &tree, &executable)
        .expect_err("exactly one rule must name this artifact");
    assert!(matches!(
        ambiguous,
        CheckoutError::DepfileAmbiguousRule { artifact }
            if artifact == executable.to_string_lossy()
    ));
}
