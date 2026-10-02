//! Deterministic copies of the checked-in external-tool fixture
//! workspace.
//!
//! The checked-in workspace below `fixtures/tool-workspace` follows the
//! adopted `tests`/`proptests` convention with deliberate gaps: a
//! missing property class, an ignored test, an uncovered branch, a
//! survivable mutant, an unviable mutant, and a private helper. Every
//! real-tool run copies those bytes into an invocation-owned temporary
//! directory and redirects builds and reports to further
//! invocation-owned directories, so no external tool ever writes inside
//! this repository (ARCHITECTURE Section 9.2).

#![expect(
    clippy::implicit_return,
    reason = "the harness uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible fixture construction is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the fixture lifecycle from creation to invocation"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]

use core::error;
use core::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

/// The pinned stable toolchain every non-coverage tool run selects
/// explicitly, so an inherited `RUSTUP_TOOLCHAIN` can never change
/// which toolchain a contract was proven against.
pub const STABLE_TOOLCHAIN: &str = "1.98.1";

/// The environment variables removed from every spawned tool.
///
/// Scrubbing them means an outer `cargo test`, `cargo llvm-cov`, or
/// nextest invocation can never leak build redirection, coverage
/// instrumentation, or runner configuration into a fixture run.
pub const REMOVED_VARIABLES: [&str; 16] = [
    "CARGO",
    "CARGO_HOME",
    "CARGO_BUILD_BUILD_DIR",
    "CARGO_LLVM_COV",
    "CARGO_LLVM_COV_SHOW_ENV",
    "CARGO_LLVM_COV_TARGET_DIR",
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_RESOLVER_LOCKFILE_PATH",
    "CARGO_TARGET_DIR",
    "LLVM_PROFILE_FILE",
    "NEXTEST",
    "NEXTEST_PROFILE",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTC_WRAPPER",
    "RUSTFLAGS",
];

/// The checked-in fixture workspace files, as workspace-relative path
/// and contents pairs in install order.
const FILES: [(&str, &str); 6] = [
    (
        "Cargo.toml",
        include_str!("../fixtures/tool-workspace/Cargo.toml"),
    ),
    (
        "alpha/Cargo.toml",
        include_str!("../fixtures/tool-workspace/alpha/Cargo.toml"),
    ),
    (
        "alpha/src/lib.rs",
        include_str!("../fixtures/tool-workspace/alpha/src/lib.rs"),
    ),
    (
        "alpha/tests/collision.rs",
        include_str!("../fixtures/tool-workspace/alpha/tests/collision.rs"),
    ),
    (
        "beta/Cargo.toml",
        include_str!("../fixtures/tool-workspace/beta/Cargo.toml"),
    ),
    (
        "beta/src/lib.rs",
        include_str!("../fixtures/tool-workspace/beta/src/lib.rs"),
    ),
];

/// A binary with unit and property contracts that observe its real process.
const BINARY_ENTRYPOINT_FILES: [(&str, &str); 3] = [
    (
        "Cargo.toml",
        include_str!("../fixtures/binary-entrypoint/Cargo.toml"),
    ),
    (
        "src/main.rs",
        include_str!("../fixtures/binary-entrypoint/src/main.rs"),
    ),
    (
        "tests/process-contract.rs",
        include_str!("../fixtures/binary-entrypoint/tests/process-contract.rs"),
    ),
];

/// A root package with no test harness and one non-default member package.
const MEMBER_FILES: [(&str, &str); 4] = [
    (
        "Cargo.toml",
        include_str!("../fixtures/member-workspace/Cargo.toml"),
    ),
    (
        "src/main.rs",
        include_str!("../fixtures/member-workspace/src/main.rs"),
    ),
    (
        "member/Cargo.toml",
        include_str!("../fixtures/member-workspace/member/Cargo.toml"),
    ),
    (
        "member/src/lib.rs",
        include_str!("../fixtures/member-workspace/member/src/lib.rs"),
    ),
];

/// One failure while materializing a fixture workspace or creating an
/// invocation-owned directory.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[non_exhaustive]
#[derive(Debug)]
pub enum Error {
    /// Creating a directory or writing fixture bytes failed.
    Io {
        /// The underlying filesystem error.
        source: io::Error,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { source } => {
                write!(f, "fixture workspace filesystem operation failed: {source}")
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {
    #[inline]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io { source } => Some(source),
        }
    }
}

/// One invocation-owned copy of the checked-in fixture workspace,
/// rooted in a temporary directory that is removed on drop.
#[derive(Debug)]
pub struct Workspace {
    /// The owned temporary directory holding the copied workspace.
    root: TempDir,
}

impl Workspace {
    /// Copies the checked-in fixture workspace into a fresh temporary
    /// directory below the platform temporary root.
    ///
    /// # Errors
    ///
    /// Returns an error when the temporary directory or a fixture file
    /// cannot be created.
    #[inline]
    pub fn materialize() -> Result<Self, Error> {
        Self::materialize_files("tool-workspace", &FILES)
    }

    /// Copies the root-package workspace whose member is excluded from the
    /// default-member set into a fresh temporary directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the temporary directory or a fixture file
    /// cannot be created.
    #[inline]
    pub fn materialize_member_workspace() -> Result<Self, Error> {
        Self::materialize_files("member-workspace", &MEMBER_FILES)
    }

    /// Copies the binary process-contract fixture into a fresh temporary root.
    ///
    /// # Errors
    ///
    /// Returns an error when a temporary directory or fixture file cannot be created.
    #[inline]
    pub fn materialize_binary_entrypoint() -> Result<Self, Error> {
        Self::materialize_files("binary-entrypoint", &BINARY_ENTRYPOINT_FILES)
    }

    /// Copies one checked-in fixture file set into a fresh temporary root.
    fn materialize_files(prefix: &str, files: &[(&str, &str)]) -> Result<Self, Error> {
        let root = owned_dir(prefix)?;
        for &(relative, contents) in files {
            let path = root.path().join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|source| Error::Io { source })?;
            }
            fs::write(path, contents).map_err(|source| Error::Io { source })?;
        }
        Ok(Self { root })
    }

    /// The workspace's root directory.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        self.root.path()
    }

    /// The workspace's manifest path.
    #[inline]
    #[must_use]
    pub fn manifest_path(&self) -> PathBuf {
        self.root.path().join("Cargo.toml")
    }

    /// Writes one file below the workspace root, creating parent
    /// directories as needed; fixtures use this to install repository
    /// configuration such as a nextest `default-filter`.
    ///
    /// # Errors
    ///
    /// Returns an error when the path has no parent or when a directory
    /// or the file cannot be written.
    #[inline]
    pub fn write_file(&self, relative: &str, contents: &str) -> Result<(), Error> {
        let path = self.root.path().join(relative);
        let parent = path.parent().ok_or_else(|| Error::Io {
            source: io::ErrorKind::InvalidInput.into(),
        })?;
        fs::create_dir_all(parent).map_err(|source| Error::Io { source })?;
        fs::write(path, contents).map_err(|source| Error::Io { source })
    }

    /// Removes one file below the workspace root.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be removed.
    #[inline]
    pub fn remove_file(&self, relative: &str) -> Result<(), Error> {
        fs::remove_file(self.root.path().join(relative)).map_err(|source| Error::Io { source })
    }

    /// Builds a scrubbed `cargo` invocation running inside this
    /// workspace copy on the named toolchain: the inherited redirection
    /// and instrumentation variables are removed and the toolchain is
    /// pinned explicitly, so the contract under test is exactly the
    /// spawned tool's.
    #[inline]
    #[must_use]
    pub fn cargo(&self, toolchain: &str) -> Command {
        let mut command = Command::new("cargo");
        command.current_dir(self.root.path());
        for variable in REMOVED_VARIABLES {
            command.env_remove(variable);
        }
        command.env("RUSTUP_TOOLCHAIN", toolchain);
        command
    }
}

/// Creates one invocation-owned temporary directory with the given
/// prefix below the platform temporary root, outside this repository.
///
/// # Errors
///
/// Returns an error when the directory cannot be created.
#[inline]
pub fn owned_dir(prefix: &str) -> Result<TempDir, Error> {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .map_err(|source| Error::Io { source })
}

#[cfg(test)]
/// Fixture-workspace tests: convention shape and invocation isolation,
/// grouped by the function under test.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
#[expect(
    clippy::module_inception,
    reason = "RTI's Error trait contract repeats the trait and type names"
)]
mod tests {
    use super::{FILES, MEMBER_FILES, REMOVED_VARIABLES, Workspace, owned_dir};
    use std::fs;

    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::workspace::Error;
                    use std::io;

                    #[test]
                    fn renders_the_underlying_filesystem_failure() {
                        let failure = Error::Io {
                            source: io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "fixture is read-only",
                            ),
                        };
                        assert_eq!(
                            failure.to_string(),
                            "fixture workspace filesystem operation failed: fixture is read-only"
                        );
                    }
                }
            }
        }

        mod error {
            mod error {
                mod source {
                    use crate::workspace::Error;
                    use core::error::Error as _;
                    use std::io;

                    #[test]
                    fn exposes_the_underlying_filesystem_error() {
                        let failure = Error::Io {
                            source: io::Error::new(io::ErrorKind::NotFound, "missing fixture"),
                        };
                        let source = failure
                            .source()
                            .expect("the filesystem error must be exposed");
                        let io_error = source
                            .downcast_ref::<io::Error>()
                            .expect("the source must retain its concrete error type");
                        assert_eq!(io_error.kind(), io::ErrorKind::NotFound);
                        assert_eq!(io_error.to_string(), "missing fixture");
                    }
                }
            }
        }
    }

    mod files {
        use super::FILES;

        #[test]
        fn ship_the_convention_shaped_workspace_with_its_deliberate_gaps() {
            let paths: Vec<&str> = FILES.iter().map(|&(path, _)| path).collect();
            assert_eq!(
                paths,
                [
                    "Cargo.toml",
                    "alpha/Cargo.toml",
                    "alpha/src/lib.rs",
                    "alpha/tests/collision.rs",
                    "beta/Cargo.toml",
                    "beta/src/lib.rs",
                ]
            );
            let (_, alpha) = FILES
                .iter()
                .find(|&&(path, _)| path == "alpha/src/lib.rs")
                .expect("the alpha library must ship");
            assert!(
                alpha.contains("mod tests {"),
                "unit tests live below mod tests"
            );
            assert!(
                alpha.contains("mod proptests {"),
                "property tests live below mod proptests"
            );
            assert!(
                alpha.contains("#[ignore = "),
                "the deliberate ignored test must ship"
            );
            let (_, property_class) = alpha
                .split_once("mod proptests {")
                .expect("the property class must ship");
            assert!(
                !property_class.contains("mod describe"),
                "describe must keep its deliberately missing property class"
            );
            assert!(
                alpha.contains("fn is_large"),
                "the private helper must ship"
            );
        }
    }

    pub(super) mod workspace {
        mod remove_file {
            use super::super::Workspace;
            use crate::workspace::Error;
            use std::io;

            #[test]
            fn removes_only_the_named_file() {
                let fixture = Workspace::materialize().expect("the workspace must materialize");
                fixture
                    .write_file("nested/keep", "keep")
                    .expect("the retained file must be writable");
                fixture
                    .write_file("nested/remove", "remove")
                    .expect("the selected file must be writable");

                fixture
                    .remove_file("nested/remove")
                    .expect("the selected file must be removable");
                assert!(!fixture.path().join("nested/remove").exists());
                assert!(fixture.path().join("nested/keep").is_file());
            }

            #[test]
            fn reports_missing_files_and_directories() {
                let fixture = Workspace::materialize().expect("the workspace must materialize");
                let missing = fixture.remove_file("no-such-file");
                assert!(
                    matches!(missing, Err(Error::Io { source }) if source.kind() == io::ErrorKind::NotFound)
                );
                assert!(fixture.remove_file("alpha").is_err());
                assert!(fixture.path().join("alpha").is_dir());
            }
        }

        mod write_file {
            use super::super::{Workspace, fs};
            #[cfg(unix)]
            use crate::workspace::Error;
            #[cfg(unix)]
            use std::io;

            #[test]
            fn creates_nested_files_and_replaces_their_contents() {
                let fixture = Workspace::materialize().expect("the workspace must materialize");
                fixture
                    .write_file("nested/config.toml", "first")
                    .expect("the first write must succeed");
                assert_eq!(
                    fs::read_to_string(fixture.path().join("nested/config.toml"))
                        .expect("the new file must be readable"),
                    "first"
                );
                fixture
                    .write_file("nested/config.toml", "second")
                    .expect("the replacement must succeed");
                assert_eq!(
                    fs::read_to_string(fixture.path().join("nested/config.toml"))
                        .expect("the replacement must be readable"),
                    "second"
                );
            }

            #[test]
            fn reports_parent_creation_and_file_write_failures() {
                let fixture = Workspace::materialize().expect("the workspace must materialize");
                fixture
                    .write_file("blocker", "contents")
                    .expect("the blocker file must be writable");
                assert!(fixture.write_file("blocker/child", "contents").is_err());
                assert!(fixture.write_file("alpha", "contents").is_err());
            }

            #[cfg(unix)]
            #[test]
            fn rejects_a_path_without_a_parent_before_writing() {
                let fixture = Workspace::materialize().expect("the workspace must materialize");
                let failure = fixture.write_file("/", "contents");
                assert!(
                    matches!(failure, Err(Error::Io { source }) if source.kind() == io::ErrorKind::InvalidInput)
                );
            }
        }

        mod cargo {
            use super::super::{REMOVED_VARIABLES, Workspace};

            #[test]
            fn removes_the_outer_resolver_lockfile_path() {
                let fixture = Workspace::materialize().expect("the workspace must materialize");

                let command = fixture.cargo("1.98.1");

                assert_eq!(
                    command
                        .get_envs()
                        .find(|&(key, _)| key == "CARGO_RESOLVER_LOCKFILE_PATH")
                        .map(|(_, value)| value),
                    Some(None)
                );
            }

            #[test]
            fn scrubs_the_inherited_tool_environment() {
                let fixture =
                    Workspace::materialize().expect("the fixture workspace must materialize");
                let command = fixture.cargo("1.98.1");
                assert_eq!(command.get_program(), "cargo");
                assert_eq!(command.get_current_dir(), Some(fixture.path()));
                let removed: Vec<&str> = command
                    .get_envs()
                    .filter(|&(_, value)| value.is_none())
                    .map(|(key, _)| key.to_str().expect("keys are UTF-8"))
                    .collect();
                for variable in REMOVED_VARIABLES {
                    assert!(removed.contains(&variable), "{variable} must be removed");
                }
                assert!(removed.contains(&"CARGO_BUILD_BUILD_DIR"));
                let pinned = command
                    .get_envs()
                    .find(|&(key, _)| key == "RUSTUP_TOOLCHAIN")
                    .and_then(|(_, value)| value)
                    .expect("the toolchain must be pinned");
                assert_eq!(pinned, "1.98.1");
            }
        }

        mod manifest_path {
            use super::super::Workspace;

            #[test]
            fn points_to_the_manifest_in_the_owned_root() {
                let fixture = Workspace::materialize().expect("the workspace must materialize");
                assert_eq!(fixture.manifest_path(), fixture.path().join("Cargo.toml"));
                assert!(fixture.manifest_path().is_file());
            }
        }

        mod path {
            use super::super::Workspace;

            #[test]
            fn returns_the_owned_root_for_each_workspace() {
                let first = Workspace::materialize().expect("the first workspace must materialize");
                let second =
                    Workspace::materialize().expect("the second workspace must materialize");

                assert_eq!(first.path(), first.root.path());
                assert_eq!(second.path(), second.root.path());
                assert_ne!(first.path(), second.path());
                assert!(first.path().is_dir());
                assert!(second.path().is_dir());
            }
        }

        mod materialize_binary_entrypoint {
            use super::super::{Workspace, fs};

            #[test]
            fn preserves_the_standalone_process_contract_workspace() {
                let fixture = Workspace::materialize_binary_entrypoint()
                    .expect("the binary fixture must materialize");
                for (relative, expected) in super::super::super::BINARY_ENTRYPOINT_FILES {
                    assert_eq!(
                        fs::read_to_string(fixture.path().join(relative))
                            .expect("each process fixture file must be readable"),
                        expected
                    );
                }
                assert!(!fixture.path().starts_with(env!("CARGO_MANIFEST_DIR")));
            }
        }

        mod materialize {
            use super::super::{Workspace, fs};

            #[test]
            fn copies_every_fixture_file_outside_the_repository() {
                let fixture =
                    Workspace::materialize().expect("the fixture workspace must materialize");
                let manifest = fs::read_to_string(fixture.manifest_path())
                    .expect("the manifest must be readable");
                assert!(manifest.contains("[workspace]"));
                assert!(
                    !fixture.path().starts_with(env!("CARGO_MANIFEST_DIR")),
                    "the copy must live outside the repository"
                );
                assert!(fixture.path().join("alpha/src/lib.rs").is_file());
                assert!(fixture.path().join("beta/src/lib.rs").is_file());
            }
        }

        mod materialize_member_workspace {
            use super::super::{MEMBER_FILES, Workspace, fs};

            #[test]
            fn copies_the_root_package_and_hidden_member() {
                let fixture = Workspace::materialize_member_workspace()
                    .expect("the member workspace must materialize");
                let manifest = fs::read_to_string(fixture.manifest_path())
                    .expect("the manifest must be readable");
                let paths: Vec<&str> = MEMBER_FILES.iter().map(|&(path, _)| path).collect();

                assert!(manifest.contains("default-members = [\".\"]"));
                assert_eq!(
                    paths,
                    [
                        "Cargo.toml",
                        "src/main.rs",
                        "member/Cargo.toml",
                        "member/src/lib.rs"
                    ]
                );
                assert!(fixture.path().join("member/src/lib.rs").is_file());
            }
        }
    }

    mod owned_dir {
        use super::owned_dir;

        #[test]
        fn creates_a_prefixed_directory_outside_the_repository() {
            let owned = owned_dir("spike-owned").expect("the directory must create");
            assert!(owned.path().is_dir());
            let name = owned
                .path()
                .file_name()
                .expect("the directory has a name")
                .to_string_lossy()
                .into_owned();
            assert!(name.starts_with("spike-owned"));
            assert!(!owned.path().starts_with(env!("CARGO_MANIFEST_DIR")));
        }

        #[test]
        fn reports_a_prefix_with_a_missing_parent() {
            let failure = owned_dir("rust-test-isolator-no-such-prefix-parent/child");
            failure.expect_err("a missing prefix parent must be refused");
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "property tests live inline with the code under test"
)]
#[expect(
    clippy::module_inception,
    reason = "RTI's Error trait contract repeats the trait and type names"
)]
mod proptests {
    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::workspace::Error;
                    use proptest::prelude::*;
                    use std::io;

                    proptest! {
                        #[test]
                        fn renders_generated_filesystem_failures(detail in "[a-z]{0,16}") {
                            let failure = Error::Io {
                                source: io::Error::new(io::ErrorKind::NotFound, detail.clone()),
                            };
                            prop_assert_eq!(
                                failure.to_string(),
                                format!("fixture workspace filesystem operation failed: {detail}")
                            );
                        }
                    }
                }
            }
        }

        mod error {
            mod error {
                mod source {
                    use crate::workspace::Error;
                    use core::error::Error as _;
                    use proptest::prelude::*;
                    use std::io;

                    proptest! {
                        #[test]
                        fn preserves_generated_io_error_sources(
                            detail in "[a-z]{0,16}",
                            missing in any::<bool>(),
                        ) {
                            let kind = if missing {
                                io::ErrorKind::NotFound
                            } else {
                                io::ErrorKind::PermissionDenied
                            };
                            let failure = Error::Io {
                                source: io::Error::new(kind, detail.clone()),
                            };
                            let source = failure.source().expect("the source must exist");
                            let io_error = source.downcast_ref::<io::Error>()
                                .expect("the source must remain an I/O error");
                            prop_assert_eq!(io_error.kind(), kind);
                            prop_assert_eq!(io_error.to_string(), detail);
                        }
                    }
                }
            }
        }
    }

    mod owned_dir {
        use crate::workspace::owned_dir;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn creates_generated_prefixes_and_reports_missing_parents(prefix in "[a-z]{1,8}") {
                let owned = owned_dir(&prefix).expect("the generated directory must create");
                prop_assert!(owned.path().is_dir());
                let name = owned.path().file_name().expect("the directory must have a name");
                prop_assert!(name.to_string_lossy().starts_with(&prefix));
                prop_assert!(!owned.path().starts_with(env!("CARGO_MANIFEST_DIR")));

                let invalid = format!("rust-test-isolator-no-such-prefix-parent/{prefix}");
                prop_assert!(owned_dir(&invalid).is_err());
            }
        }
    }

    mod workspace {
        mod remove_file {
            use crate::workspace::{Error, Workspace};
            use proptest::prelude::*;
            use std::io;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn removes_generated_files_once(name in "[a-z]{1,8}", contents in "[a-z0-9]{0,16}") {
                    let fixture = Workspace::materialize_files("remove-file", &[])
                        .expect("the generated workspace must materialize");
                    let relative = format!("nested/{name}");
                    prop_assert!(fixture.write_file(&relative, &contents).is_ok());
                    prop_assert!(fixture.path().join(&relative).is_file());
                    prop_assert!(fixture.remove_file(&relative).is_ok());
                    prop_assert!(!fixture.path().join(&relative).exists());
                    let again = fixture.remove_file(&relative);
                    let missing = matches!(again, Err(Error::Io { source }) if source.kind() == io::ErrorKind::NotFound);
                    prop_assert!(missing);
                }
            }
        }

        mod write_file {
            #[cfg(unix)]
            use crate::workspace::Error;
            use crate::workspace::Workspace;
            use proptest::prelude::*;
            use std::fs;
            #[cfg(unix)]
            use std::io;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn writes_generated_nested_contents_and_rejects_blocked_paths(
                    name in "[a-z]{1,8}",
                    contents in "[a-z0-9]{0,16}",
                ) {
                    let fixture = Workspace::materialize_files("write-file", &[])
                        .expect("the generated workspace must materialize");
                    let relative = format!("nested/{name}");
                    prop_assert!(fixture.write_file(&relative, &contents).is_ok());
                    let observed = fs::read_to_string(fixture.path().join(&relative))
                        .expect("the generated file must be readable");
                    prop_assert_eq!(observed, contents.as_str());

                    prop_assert!(fixture.write_file("blocker", "file").is_ok());
                    prop_assert!(fixture.write_file("blocker/child", "file").is_err());
                    fs::create_dir_all(fixture.path().join("directory"))
                        .expect("the blocking directory must be creatable");
                    prop_assert!(fixture.write_file("directory", "file").is_err());

                    #[cfg(unix)]
                    {
                        let no_parent = fixture.write_file("/", &contents);
                        let refused = matches!(no_parent, Err(Error::Io { source }) if source.kind() == io::ErrorKind::InvalidInput);
                        prop_assert!(refused);
                    }
                }
            }
        }

        mod cargo {
            use crate::workspace::{REMOVED_VARIABLES, Workspace};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn pins_generated_toolchains_in_a_scrubbed_workspace(toolchain in "[a-z0-9.-]{1,12}") {
                    let fixture = Workspace::materialize().expect("the workspace must materialize");
                    let command = fixture.cargo(&toolchain);
                    prop_assert_eq!(command.get_program(), "cargo");
                    prop_assert_eq!(command.get_current_dir(), Some(fixture.path()));
                    let pinned = command.get_envs()
                        .find(|&(key, _)| key == "RUSTUP_TOOLCHAIN")
                        .and_then(|(_, value)| value);
                    prop_assert_eq!(pinned, Some(toolchain.as_ref()));
                    prop_assert!(command.get_envs().any(|(key, value)| key == "CARGO_BUILD_BUILD_DIR" && value.is_none()));
                    for variable in REMOVED_VARIABLES {
                        let removed = command.get_envs()
                            .any(|(key, value)| key == variable && value.is_none());
                        prop_assert!(removed);
                    }
                    let lockfile = command.get_envs()
                        .find(|&(key, _)| key == "CARGO_RESOLVER_LOCKFILE_PATH")
                        .map(|(_, value)| value);
                    prop_assert_eq!(lockfile, Some(None));
                }
            }
        }

        mod manifest_path {
            use crate::workspace::Workspace;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn points_to_the_generated_manifest(prefix in "[a-z]{1,8}") {
                    let fixture = Workspace::materialize_files(
                        &prefix,
                        &[("Cargo.toml", "[workspace]\n")],
                    ).expect("the generated workspace must materialize");
                    prop_assert_eq!(fixture.manifest_path(), fixture.path().join("Cargo.toml"));
                    prop_assert!(fixture.manifest_path().is_file());
                }
            }
        }

        mod path {
            use crate::workspace::Workspace;
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn returns_the_generated_workspace_root(prefix in "[a-z]{1,8}") {
                    let fixture = Workspace::materialize_files(&prefix, &[])
                        .expect("the generated workspace must materialize");
                    prop_assert_eq!(fixture.path(), fixture.root.path());
                    prop_assert!(fixture.path().is_dir());
                    let name = fixture.path().file_name().expect("the root must have a name");
                    prop_assert!(name.to_string_lossy().starts_with(&prefix));
                }
            }
        }
    }
}
