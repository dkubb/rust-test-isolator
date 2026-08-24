//! Deterministic scratch Git repositories.
//!
//! Every spawned `git` removes the inherited `GIT_DIR`,
//! `GIT_WORK_TREE`, and `GIT_INDEX_FILE` overrides so a harness run can
//! never hijack a host repository, neutralizes global and system
//! configuration, and pins author and committer identity and
//! timestamps. Identical fixture sequences therefore reproduce
//! identical object IDs on every machine.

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
    reason = "items follow the fixture lifecycle from creation to inspection"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]

use core::error;
use core::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

/// The fixed author and committer name of every fixture commit.
pub const AUTHOR_NAME: &str = "Fixture Author";

/// The fixed author and committer email of every fixture commit.
pub const AUTHOR_EMAIL: &str = "fixture@example.com";

/// The fixed author and committer timestamp of every fixture commit,
/// in Git's raw `<epoch> <offset>` form.
pub const TIMESTAMP: &str = "1112911993 +0000";

/// The fixed initial branch of every fixture repository.
pub const DEFAULT_BRANCH: &str = "main";

/// The environment overrides removed from every spawned `git` so an
/// inherited value can never redirect the harness at a host repository.
pub const REMOVED_VARIABLES: [&str; 3] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"];

/// One failure while building or querying a fixture.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[non_exhaustive]
#[derive(Debug)]
pub enum Error {
    /// Reading or writing fixture bytes failed.
    Io {
        /// The underlying filesystem error.
        source: io::Error,
    },
    /// A spawned `git` command failed, could not run, or produced
    /// non-UTF-8 output.
    Git {
        /// The rendered failure detail, including the argument vector.
        detail: String,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { source } => write!(f, "fixture filesystem operation failed: {source}"),
            Self::Git { detail } => write!(f, "fixture git command failed: {detail}"),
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
            Self::Git { .. } => None,
        }
    }
}

/// One deterministic scratch Git repository rooted in a temporary
/// directory that is removed on drop.
#[derive(Debug)]
pub struct Repo {
    /// The owned temporary directory holding the repository.
    root: TempDir,
}

impl Repo {
    /// Creates an empty repository on the fixed initial branch.
    ///
    /// # Errors
    ///
    /// Returns an error when the temporary directory cannot be created
    /// or `git init` fails.
    #[inline]
    pub fn init() -> Result<Self, Error> {
        let root = TempDir::new().map_err(|source| Error::Io { source })?;
        let repo = Self { root };
        repo.git(&["init", "--quiet", "--initial-branch", DEFAULT_BRANCH])?;
        Ok(repo)
    }

    /// The repository's working-tree root.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        self.root.path()
    }

    /// Writes one file below the working-tree root, creating parent
    /// directories as needed.
    ///
    /// # Errors
    ///
    /// Returns an error when a directory or the file cannot be written.
    #[inline]
    pub fn write_file(&self, relative: &str, contents: &str) -> Result<(), Error> {
        let path = self.root.path().join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| Error::Io { source })?;
        }
        fs::write(path, contents).map_err(|source| Error::Io { source })
    }

    /// Stages every change and commits it with the fixed identity and
    /// timestamp, returning the new commit's object ID.
    ///
    /// # Errors
    ///
    /// Returns an error when staging, committing, or resolving `HEAD`
    /// fails.
    #[inline]
    pub fn commit_all(&self, message: &str) -> Result<String, Error> {
        self.git(&["add", "--all"])?;
        self.git(&["commit", "--quiet", "--message", message])?;
        self.head_id()
    }

    /// The object ID of the current `HEAD` commit.
    ///
    /// # Errors
    ///
    /// Returns an error when `HEAD` cannot be resolved.
    #[inline]
    pub fn head_id(&self) -> Result<String, Error> {
        self.git(&["rev-parse", "HEAD"])
    }

    /// Runs one `git` command in the repository and returns its trimmed
    /// standard output.
    ///
    /// # Errors
    ///
    /// Returns an error when the command cannot run, exits non-zero, or
    /// produces non-UTF-8 output.
    #[inline]
    pub fn git(&self, arguments: &[&str]) -> Result<String, Error> {
        Self::capture(&mut self.command(arguments), arguments)
    }

    /// Runs one `git` command against an invocation-owned index file
    /// instead of the repository's real index, and returns its trimmed
    /// standard output.
    ///
    /// The deterministic spawner first removes any inherited
    /// `GIT_INDEX_FILE`, so the only index override a harness `git` can
    /// ever see is the one supplied here. Snapshot captures use this to
    /// build tree objects from the working tree without mutating the
    /// repository's real index.
    ///
    /// # Errors
    ///
    /// Returns an error when the command cannot run, exits non-zero, or
    /// produces non-UTF-8 output.
    #[inline]
    pub fn git_with_index(&self, index_file: &Path, arguments: &[&str]) -> Result<String, Error> {
        let mut command = self.command(arguments);
        command.env("GIT_INDEX_FILE", index_file);
        Self::capture(&mut command, arguments)
    }

    /// Runs one prepared `git` command and captures its trimmed
    /// standard output, rendering any failure with the argument vector.
    fn capture(command: &mut Command, arguments: &[&str]) -> Result<String, Error> {
        let output = command.output().map_err(|source| Error::Git {
            detail: format!("git {arguments:?} could not run: {source}"),
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Error::Git {
                detail: format!("git {arguments:?} exited {}: {stderr}", output.status),
            });
        }
        let stdout = String::from_utf8(output.stdout).map_err(|_error| Error::Git {
            detail: format!("git {arguments:?} produced non-UTF-8 output"),
        })?;
        Ok(stdout.trim_end().to_owned())
    }

    /// Builds the deterministic `git` invocation every harness call
    /// uses: inherited repository overrides removed, global and system
    /// configuration neutralized, and identity and timestamps pinned.
    #[inline]
    #[must_use]
    pub fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new("git");
        command.arg("-C").arg(self.root.path()).args(arguments);
        for variable in REMOVED_VARIABLES {
            command.env_remove(variable);
        }
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
            .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
            .env("GIT_AUTHOR_DATE", TIMESTAMP)
            .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
            .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
            .env("GIT_COMMITTER_DATE", TIMESTAMP);
        command
    }
}

#[cfg(test)]
/// Scratch-repository tests: determinism, ordering, and environment
/// hygiene, grouped by the function under test.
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
mod tests {
    use super::{Error, Repo};

    /// The pinned object ID of the one-file greeting commit; any drift
    /// means the harness stopped being deterministic.
    const GREETING_OID: &str = "056b839e8c6589ce77e343257d3512670bc276ef";

    /// Builds the standard greeting fixture: one committed file.
    fn greeting(repo: &Repo) -> String {
        repo.write_file("greeting.txt", "fixture greeting\n")
            .expect("the fixture file must write");
        repo.commit_all("Add the greeting")
            .expect("the fixture commit must succeed")
    }

    pub(super) mod repo {
        mod init {
            use super::super::{Error, Repo};
            use std::env;
            use std::ffi::OsStr;
            use std::fs;
            use std::process::Command;
            use tempfile::tempdir;

            const REENTRY: &str = "RUST_TEST_ISOLATOR_SCRATCH_INIT_REENTRY";

            fn reenter(test: &str, kind: &str, configure: impl FnOnce(&mut Command)) {
                let mut command = Command::new(
                    env::current_exe().expect("the current test executable must resolve"),
                );
                command
                    .arg("--exact")
                    .arg(test)
                    .arg("--nocapture")
                    .env(REENTRY, kind);
                configure(&mut command);

                let output = command.output().expect("the reentered test must run");

                assert!(
                    output.status.success(),
                    "the reentered test must pass:\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }

            #[test]
            fn creates_an_empty_repository_on_the_fixed_branch() {
                let repo = Repo::init().expect("the repository must initialize");
                assert_eq!(
                    repo.git(&["symbolic-ref", "HEAD"])
                        .expect("HEAD must resolve"),
                    "refs/heads/main"
                );
            }

            #[test]
            fn reports_a_temporary_directory_failure() {
                if env::var_os(REENTRY).as_deref() == Some(OsStr::new("temp-directory")) {
                    let error = Repo::init().expect_err("the invalid temp root must refuse");
                    assert!(matches!(error, Error::Io { .. }));
                    return;
                }
                let root = tempdir().expect("the parent temp root must build");
                let invalid = root.path().join("not-a-directory");
                fs::write(&invalid, "file").expect("the invalid temp root must be a file");

                reenter(
                    "scratch::tests::repo::init::reports_a_temporary_directory_failure",
                    "temp-directory",
                    |command| {
                        command.env("TMPDIR", &invalid);
                    },
                );
            }

            #[cfg(unix)]
            #[test]
            fn reports_a_git_initialization_failure() {
                use std::os::unix::fs::PermissionsExt as _;

                if env::var_os(REENTRY).as_deref() == Some(OsStr::new("git")) {
                    let error = Repo::init().expect_err("the failing git must refuse");
                    assert!(matches!(error, Error::Git { .. }));
                    return;
                }
                let path = tempdir().expect("the fake executable root must build");
                let git = path.path().join("git");
                fs::write(&git, "#!/bin/sh\nexit 64\n")
                    .expect("the fake git executable must write");
                let mut permissions = fs::metadata(&git)
                    .expect("the fake git metadata must resolve")
                    .permissions();
                permissions.set_mode(0o755);
                fs::set_permissions(&git, permissions)
                    .expect("the fake git executable bit must set");

                reenter(
                    "scratch::tests::repo::init::reports_a_git_initialization_failure",
                    "git",
                    |command| {
                        command.env("PATH", path.path());
                    },
                );
            }
        }
    }

    mod commit_all {
        use super::{GREETING_OID, Repo, greeting};

        #[test]
        fn reproduces_the_pinned_object_id() {
            let repo = Repo::init().expect("the repository must initialize");
            assert_eq!(greeting(&repo), GREETING_OID);
        }

        #[test]
        fn identical_sequences_reproduce_identical_ids() {
            let first = Repo::init().expect("the first repository must initialize");
            let second = Repo::init().expect("the second repository must initialize");
            assert_eq!(greeting(&first), greeting(&second));
        }
    }

    mod head_id {
        use super::{GREETING_OID, Repo, greeting};

        #[test]
        fn resolves_the_latest_commit() {
            let repo = Repo::init().expect("the repository must initialize");
            greeting(&repo);
            assert_eq!(repo.head_id().expect("HEAD must resolve"), GREETING_OID);
        }
    }

    mod git {
        use super::{GREETING_OID, Repo, greeting};

        #[test]
        fn lists_history_newest_first_in_stable_order() {
            let repo = Repo::init().expect("the repository must initialize");
            greeting(&repo);
            repo.write_file("farewell.txt", "fixture farewell\n")
                .expect("the fixture file must write");
            let farewell = repo
                .commit_all("Add the farewell")
                .expect("the fixture commit must succeed");
            assert_eq!(
                repo.git(&["log", "--format=%H"]).expect("the log must run"),
                format!("{farewell}\n{GREETING_OID}")
            );
        }

        #[test]
        fn refuses_a_failing_command_with_detail() {
            // The detail after this prefix carries the OS-formatted exit
            // status and git's version-dependent stderr text, so only the
            // prefix is deterministic; the assertion pins it exactly.
            const PREFIX: &str =
                "fixture git command failed: git [\"rev-parse\", \"HEAD\"] exited ";
            let repo = Repo::init().expect("the repository must initialize");
            let error = repo
                .git(&["rev-parse", "HEAD"])
                .expect_err("HEAD must not resolve in an empty repository");
            let message = error.to_string();
            assert!(
                message.starts_with(PREFIX),
                "the detail must open with the exact command prefix: {message}"
            );
        }
    }

    mod command {
        use super::super::REMOVED_VARIABLES;
        use super::Repo;

        #[test]
        fn removes_every_inherited_repository_override() {
            let repo = Repo::init().expect("the repository must initialize");
            let command = repo.command(&["status"]);
            for variable in REMOVED_VARIABLES {
                assert!(
                    command
                        .get_envs()
                        .any(|(key, value)| key == variable && value.is_none()),
                    "{variable} must be explicitly removed"
                );
            }
        }

        #[test]
        fn pins_identity_and_timestamps() {
            let repo = Repo::init().expect("the repository must initialize");
            let command = repo.command(&["status"]);
            for (variable, expected) in [
                ("GIT_AUTHOR_DATE", super::super::TIMESTAMP),
                ("GIT_COMMITTER_DATE", super::super::TIMESTAMP),
                ("GIT_AUTHOR_NAME", super::super::AUTHOR_NAME),
                ("GIT_COMMITTER_EMAIL", super::super::AUTHOR_EMAIL),
            ] {
                assert!(
                    command.get_envs().any(|(key, value)| key == variable
                        && value.and_then(|inner| inner.to_str()) == Some(expected)),
                    "{variable} must be pinned to {expected}"
                );
            }
        }
    }
}
