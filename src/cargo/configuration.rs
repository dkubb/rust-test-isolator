//! Cargo configuration input capture.
//!
//! Cargo reads configuration outside Git's tracked tree: it searches every
//! ancestor `.cargo` directory, reads the Cargo-home configuration, and
//! recursively follows top-level `include` entries. The invocation records
//! the exact bytes or absence of every file that can affect that search so a
//! later postflight can detect ignored or external configuration drift.

#![expect(
    clippy::implicit_return,
    reason = "configuration capture uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible configuration traversal is intentionally expressed with `?`"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the capture pipeline from carrier to recursive traversal"
)]
#![expect(
    clippy::single_call_fn,
    reason = "named parsing steps keep recursive configuration validation reviewable"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "the cargo namespace keeps the configuration carrier's meaning explicit"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring alloc imports adds no value"
)]

use crate::failure::FailureClass;
use core::error;
use core::fmt;
use core::str::from_utf8;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};

/// The largest Cargo configuration file the boundary accepts.
const MAX_CONFIGURATION_BYTES: u64 = 0x0010_0000;

/// The largest recursive Cargo configuration graph the boundary accepts.
const MAX_CONFIGURATION_SOURCES: usize = 256;

/// The two Cargo configuration file names, in Cargo's precedence order.
const CONFIGURATION_NAMES: [&str; 2] = ["config", "config.toml"];

/// The captured state of every Cargo configuration source Cargo can read.
pub struct ConfigurationInputs {
    /// Exact path-to-state map in canonical presentation order.
    sources: BTreeMap<PathBuf, SourceState>,
    /// The workspace lockfile state, when the workspace boundary was captured.
    lockfile: Option<(PathBuf, SourceState)>,
}

impl ConfigurationInputs {
    /// Captures Cargo's hierarchical configuration and recursive includes.
    ///
    /// `directory` is Cargo's invocation directory and `cargo_home` is the
    /// already-resolved Cargo home. Both must be absolute so no later current
    /// directory change can reinterpret a recorded path.
    ///
    /// # Errors
    ///
    /// Returns an error for relative roots, unreadable or oversized files,
    /// malformed include declarations, missing required includes, cycles,
    /// unstable reads, or a graph larger than the fixed source bound.
    #[inline]
    pub fn capture(directory: &Path, cargo_home: &Path) -> Result<Self, Error> {
        if !directory.is_absolute() {
            return Err(Error::RelativeRoot {
                kind: "Cargo invocation directory",
                path: directory.to_path_buf(),
            });
        }
        if !cargo_home.is_absolute() {
            return Err(Error::RelativeRoot {
                kind: "Cargo home",
                path: cargo_home.to_path_buf(),
            });
        }
        let mut capture = Capture::default();
        for ancestor in directory.ancestors() {
            capture.discover(&ancestor.join(".cargo"))?;
        }
        capture.discover(cargo_home)?;
        Ok(Self {
            sources: capture.sources,
            lockfile: None,
        })
    }

    /// Captures Cargo configuration together with the workspace lockfile.
    ///
    /// # Errors
    ///
    /// Returns the same refusals as [`Self::capture`], or a refusal when the
    /// workspace root is relative or its lockfile cannot be read safely.
    #[inline]
    pub fn capture_for_workspace(
        directory: &Path,
        cargo_home: &Path,
        workspace_root: &Path,
    ) -> Result<Self, Error> {
        if !workspace_root.is_absolute() {
            return Err(Error::RelativeRoot {
                kind: "Cargo workspace root",
                path: workspace_root.to_path_buf(),
            });
        }
        let mut inputs = Self::capture(directory, cargo_home)?;
        let path = normalize(&workspace_root.join("Cargo.lock"));
        let state = SourceState::read(&path)?;
        inputs.lockfile = Some((path, state));
        Ok(inputs)
    }

    /// Copies a captured workspace lockfile into the invocation-owned path.
    ///
    /// Returns whether a source lockfile was present.
    ///
    /// # Errors
    ///
    /// Returns a refusal when the destination already exists or cannot be
    /// created and written completely.
    #[inline]
    pub fn seed_lockfile(&self, destination: &Path) -> Result<bool, Error> {
        self.seed_lockfile_with(destination, create_lockfile)
    }

    /// Copies a captured lockfile through one injectable exclusive creator.
    fn seed_lockfile_with<W>(
        &self,
        destination: &Path,
        create: impl FnOnce(&Path) -> Result<W, Error>,
    ) -> Result<bool, Error>
    where
        W: Write,
    {
        let Some((_path, state)) = &self.lockfile else {
            return Ok(false);
        };
        let SourceState::Present(bytes) = state else {
            return Ok(false);
        };
        let file = create(destination)?;
        write_lockfile(file, destination, bytes)?;
        Ok(true)
    }

    /// Verifies that every recorded file still has exactly its captured state.
    ///
    /// # Errors
    ///
    /// Returns an error when a present file changes or disappears, a missing
    /// candidate appears, or a source can no longer be read safely.
    #[inline]
    pub fn verify(&self) -> Result<(), Error> {
        for (path, expected) in &self.sources {
            let found = SourceState::read(path)?;
            if &found != expected {
                return Err(Error::Drift { path: path.clone() });
            }
        }
        if let Some((path, expected)) = &self.lockfile {
            let found = SourceState::read(path)?;
            if &found != expected {
                return Err(Error::Drift { path: path.clone() });
            }
        }
        Ok(())
    }

    /// Every recorded source path, including optional or precedence candidates
    /// that were absent during capture.
    #[cfg(test)]
    fn paths(&self) -> impl Iterator<Item = &Path> {
        self.sources.keys().map(PathBuf::as_path)
    }
}

/// Creates one new invocation-owned lockfile without replacing prior bytes.
fn create_lockfile(destination: &Path) -> Result<File, Error> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(destination).map_err(|source| Error::Seed {
        path: destination.to_path_buf(),
        detail: source.to_string(),
    })
}

/// Writes every captured lockfile byte or returns one bounded refusal.
fn write_lockfile(
    mut destination_file: impl Write,
    destination: &Path,
    bytes: &[u8],
) -> Result<(), Error> {
    destination_file
        .write_all(bytes)
        .map_err(|source| Error::Seed {
            path: destination.to_path_buf(),
            detail: source.to_string(),
        })
}

/// Resolves the Cargo home Cargo children inherit from the current process.
///
/// A relative explicit `CARGO_HOME` is resolved from Cargo's child working
/// directory. Without that override, Cargo uses the platform home directory.
///
/// # Errors
///
/// Returns an error when neither `CARGO_HOME` nor a platform home variable is
/// available, or the invocation directory or platform home is relative.
#[inline]
pub fn cargo_home(directory: &Path) -> Result<PathBuf, Error> {
    cargo_home_from(
        directory,
        env::var_os("CARGO_HOME"),
        env::var_os("HOME"),
        env::var_os("USERPROFILE"),
    )
}

/// Resolves Cargo home from injectable environment values.
fn cargo_home_from(
    directory: &Path,
    configured: Option<OsString>,
    unix_home: Option<OsString>,
    windows_home: Option<OsString>,
) -> Result<PathBuf, Error> {
    if !directory.is_absolute() {
        return Err(Error::RelativeRoot {
            kind: "Cargo invocation directory",
            path: directory.to_path_buf(),
        });
    }
    if let Some(configured_home) = configured {
        let path = PathBuf::from(configured_home);
        return Ok(normalize(&if path.is_absolute() {
            path
        } else {
            directory.join(path)
        }));
    }
    let home = unix_home.or(windows_home).ok_or(Error::MissingCargoHome)?;
    absolute_home(&home)
}

/// Validates one platform home before appending Cargo's default directory.
fn absolute_home(home: &OsStr) -> Result<PathBuf, Error> {
    let path = PathBuf::from(home);
    if path.is_absolute() {
        return Ok(normalize(&path.join(".cargo")));
    }
    Err(Error::RelativeRoot {
        kind: "platform home",
        path,
    })
}

impl fmt::Debug for ConfigurationInputs {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigurationInputs")
            .field("source_count", &self.sources.len())
            .finish_non_exhaustive()
    }
}

/// One bounded Cargo configuration capture or verification refusal.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "configuration refusals are closed so every pipeline projection breaks when one is added"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Neither an explicit Cargo home nor a platform home was available.
    MissingCargoHome,
    /// One capture root was relative.
    RelativeRoot {
        /// Which root was relative.
        kind: &'static str,
        /// The refused spelling.
        path: PathBuf,
    },
    /// One configuration source could not be read.
    Read {
        /// The source path.
        path: PathBuf,
        /// The bounded operating-system diagnosis.
        detail: String,
    },
    /// The invocation-owned lockfile seed could not be created or written.
    Seed {
        /// The refused destination path.
        path: PathBuf,
        /// The bounded operating-system diagnosis.
        detail: String,
    },
    /// One configuration source exceeded the byte bound.
    TooLarge {
        /// The source path.
        path: PathBuf,
        /// The observed byte length.
        bytes: u64,
    },
    /// One configuration document or include declaration was malformed.
    Malformed {
        /// The source path.
        path: PathBuf,
        /// A content-free diagnosis.
        detail: &'static str,
    },
    /// One required include was absent.
    MissingInclude {
        /// The absent include path.
        path: PathBuf,
    },
    /// Recursive includes formed a cycle.
    IncludeCycle {
        /// The path that closed the cycle.
        path: PathBuf,
    },
    /// A source changed state during capture.
    Unstable {
        /// The unstable path.
        path: PathBuf,
    },
    /// The recursive graph exceeded its source bound.
    TooManySources {
        /// The fixed accepted source count.
        limit: usize,
    },
    /// A captured source changed before verification completed.
    Drift {
        /// The changed source path.
        path: PathBuf,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCargoHome => {
                f.write_str("Cargo home is unavailable from CARGO_HOME or the platform home")
            }
            Self::RelativeRoot { kind, path } => {
                write!(f, "{kind} {} is not absolute", path.display())
            }
            Self::Read { path, detail } => {
                write!(
                    f,
                    "cannot read Cargo configuration {}: {detail}",
                    path.display()
                )
            }
            Self::Seed { path, detail } => write!(
                f,
                "cannot seed invocation-owned Cargo lockfile {}: {detail}",
                path.display()
            ),
            Self::TooLarge { path, bytes } => write!(
                f,
                "Cargo configuration {} has {bytes} bytes; the limit is {MAX_CONFIGURATION_BYTES}",
                path.display()
            ),
            Self::Malformed { path, detail } => {
                write!(
                    f,
                    "Cargo configuration {} is malformed: {detail}",
                    path.display()
                )
            }
            Self::MissingInclude { path } => {
                write!(
                    f,
                    "required Cargo configuration include {} is missing",
                    path.display()
                )
            }
            Self::IncludeCycle { path } => {
                write!(
                    f,
                    "Cargo configuration include cycle reaches {}",
                    path.display()
                )
            }
            Self::Unstable { path } => write!(
                f,
                "Cargo configuration {} changed while inputs were captured",
                path.display()
            ),
            Self::TooManySources { limit } => {
                write!(f, "Cargo configuration names more than {limit} sources")
            }
            Self::Drift { path } => {
                write!(
                    f,
                    "Cargo configuration {} changed during the run",
                    path.display()
                )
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
        None
    }
}

impl Error {
    /// The broad failure class for one configuration refusal.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Read { .. } => FailureClass::Tooling,
            Self::MissingCargoHome
            | Self::RelativeRoot { .. }
            | Self::Seed { .. }
            | Self::TooLarge { .. }
            | Self::Malformed { .. }
            | Self::MissingInclude { .. }
            | Self::IncludeCycle { .. }
            | Self::Unstable { .. }
            | Self::TooManySources { .. }
            | Self::Drift { .. } => FailureClass::Repository,
        }
    }
}

/// The exact bytes or absence recorded for one source path.
#[derive(Clone, PartialEq, Eq)]
enum SourceState {
    /// The path did not exist.
    Missing,
    /// The path held these exact bytes.
    Present(Vec<u8>),
}

impl SourceState {
    /// Reads one bounded source without exposing its contents in errors.
    fn read(path: &Path) -> Result<Self, Error> {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Self::Missing),
            Err(source) => {
                return Err(Error::Read {
                    path: path.to_path_buf(),
                    detail: source.to_string(),
                });
            }
        };
        if metadata.len() > MAX_CONFIGURATION_BYTES {
            return Err(Error::TooLarge {
                path: path.to_path_buf(),
                bytes: metadata.len(),
            });
        }
        let bytes = fs::read(path).map_err(|source| Error::Read {
            path: path.to_path_buf(),
            detail: source.to_string(),
        })?;
        Self::from_bytes(path, bytes)
    }

    /// Applies the post-read byte bound, closing metadata/read races.
    fn from_bytes(path: &Path, bytes: Vec<u8>) -> Result<Self, Error> {
        let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if length > MAX_CONFIGURATION_BYTES {
            return Err(Error::TooLarge {
                path: path.to_path_buf(),
                bytes: length,
            });
        }
        Ok(Self::Present(bytes))
    }
}

impl fmt::Debug for SourceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("Missing"),
            Self::Present(bytes) => f
                .debug_struct("Present")
                .field("bytes", &bytes.len())
                .finish(),
        }
    }
}

/// Mutable state while the recursive input graph is captured.
#[derive(Debug, Default)]
struct Capture {
    /// Every path state observed so far.
    sources: BTreeMap<PathBuf, SourceState>,
    /// Files whose includes were already traversed.
    loaded: BTreeSet<PathBuf>,
    /// Files on the active recursion stack.
    active: BTreeSet<PathBuf>,
}

impl Capture {
    /// Discovers the effective configuration in one Cargo search directory.
    fn discover(&mut self, directory: &Path) -> Result<(), Error> {
        let legacy = normalize(&directory.join(CONFIGURATION_NAMES[0]));
        match SourceState::read(&legacy)? {
            SourceState::Present(bytes) => self.load(legacy, &bytes),
            SourceState::Missing => {
                self.record(legacy, SourceState::Missing)?;
                let preferred = normalize(&directory.join(CONFIGURATION_NAMES[1]));
                match SourceState::read(&preferred)? {
                    SourceState::Present(bytes) => self.load(preferred, &bytes),
                    SourceState::Missing => self.record(preferred, SourceState::Missing),
                }
            }
        }
    }

    /// Records and recursively loads one present configuration file.
    fn load(&mut self, path: PathBuf, bytes: &[u8]) -> Result<(), Error> {
        if self.active.contains(&path) {
            return Err(Error::IncludeCycle { path });
        }
        self.record(path.clone(), SourceState::Present(bytes.to_owned()))?;
        if !self.loaded.insert(path.clone()) {
            return Ok(());
        }
        self.active.insert(path.clone());
        let includes = includes(&path, bytes)?;
        for include in includes {
            self.include(&path, include)?;
        }
        self.active.remove(&path);
        Ok(())
    }

    /// Captures one required or optional include.
    fn include(&mut self, parent: &Path, include: Include) -> Result<(), Error> {
        let base = parent.parent().unwrap_or(parent);
        let path = normalize(&if include.path.is_absolute() {
            include.path
        } else {
            base.join(include.path)
        });
        match SourceState::read(&path)? {
            SourceState::Present(bytes) => self.load(path, &bytes),
            SourceState::Missing if include.optional => self.record(path, SourceState::Missing),
            SourceState::Missing => Err(Error::MissingInclude { path }),
        }
    }

    /// Records one stable path state under the global source bound.
    fn record(&mut self, path: PathBuf, state: SourceState) -> Result<(), Error> {
        if let Some(previous) = self.sources.get(&path) {
            return if previous == &state {
                Ok(())
            } else {
                Err(Error::Unstable { path })
            };
        }
        if self.sources.len() == MAX_CONFIGURATION_SOURCES {
            return Err(Error::TooManySources {
                limit: MAX_CONFIGURATION_SOURCES,
            });
        }
        self.sources.insert(path, state);
        Ok(())
    }
}

/// One parsed include declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Include {
    /// The declared path spelling.
    path: PathBuf,
    /// Whether absence is accepted and recorded.
    optional: bool,
}

/// Parses the supported top-level Cargo include vocabulary.
fn includes(path: &Path, bytes: &[u8]) -> Result<Vec<Include>, Error> {
    let text = from_utf8(bytes).map_err(|_source| Error::Malformed {
        path: path.to_path_buf(),
        detail: "the document is not UTF-8",
    })?;
    let document = text
        .parse::<toml::Table>()
        .map_err(|_source| Error::Malformed {
            path: path.to_path_buf(),
            detail: "the document is not valid TOML",
        })?;
    let Some(value) = document.get("include") else {
        return Ok(Vec::new());
    };
    let entries = value.as_array().ok_or_else(|| Error::Malformed {
        path: path.to_path_buf(),
        detail: "include is not an array",
    })?;
    entries.iter().map(|entry| include(path, entry)).collect()
}

/// Parses one string or inline-table include entry.
fn include(source: &Path, value: &toml::Value) -> Result<Include, Error> {
    if let Some(path) = value.as_str() {
        return include_path(source, path, false);
    }
    let table = value.as_table().ok_or_else(|| Error::Malformed {
        path: source.to_path_buf(),
        detail: "an include entry is not a string or inline table",
    })?;
    if table.keys().any(|key| key != "path" && key != "optional") {
        return Err(Error::Malformed {
            path: source.to_path_buf(),
            detail: "an include table contains an unknown field",
        });
    }
    let path = table
        .get("path")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| Error::Malformed {
            path: source.to_path_buf(),
            detail: "an include table has no string path",
        })?;
    let optional = match table.get("optional") {
        Some(optional_value) => optional_value.as_bool().ok_or_else(|| Error::Malformed {
            path: source.to_path_buf(),
            detail: "an include optional flag is not Boolean",
        })?,
        None => false,
    };
    include_path(source, path, optional)
}

/// Validates one Cargo include path.
fn include_path(source: &Path, path: &str, optional: bool) -> Result<Include, Error> {
    let parsed = PathBuf::from(path);
    if parsed.extension().and_then(|extension| extension.to_str()) != Some("toml") {
        return Err(Error::Malformed {
            path: source.to_path_buf(),
            detail: "an include path does not end in .toml",
        });
    }
    Ok(Include {
        path: parsed,
        optional,
    })
}

/// Normalizes an absolute lexical path without requiring it to exist.
fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the fixture boundary"
)]
mod tests {
    use super::{
        Capture, ConfigurationInputs, Error, Include, MAX_CONFIGURATION_BYTES,
        MAX_CONFIGURATION_SOURCES, SourceState, cargo_home_from, normalize,
    };
    use crate::failure::FailureClass;
    use core::error::Error as _;
    use std::fs;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use tempfile::{TempDir, tempdir};

    /// A writer that deterministically refuses every byte.
    struct RefusingWriter;

    #[expect(
        clippy::missing_trait_methods,
        reason = "the refusal witness needs only scalar writes and flushing"
    )]
    impl Write for RefusingWriter {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "refused lockfile seed",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// One absolute fixture root with disjoint workspace and Cargo home.
    fn roots() -> (TempDir, PathBuf, PathBuf) {
        let root = tempdir().expect("the fixture root must build");
        let workspace = root.path().join("workspace/member");
        let cargo_home = root.path().join("cargo-home");
        fs::create_dir_all(&workspace).expect("the workspace must build");
        fs::create_dir_all(&cargo_home).expect("the Cargo home must build");
        (root, workspace, cargo_home)
    }

    /// Writes one fixture file after creating its parent directory.
    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().expect("the fixture path must have a parent"))
            .expect("the fixture parent must build");
        fs::write(path, contents).expect("the fixture file must be written");
    }

    #[test]
    fn discovers_hierarchical_cargo_home_and_recursive_include_inputs() {
        let (_root, workspace, cargo_home) = roots();
        let workspace_config = workspace.join(".cargo/config.toml");
        let parent_config = workspace
            .parent()
            .expect("the member must have a parent")
            .join(".cargo/config.toml");
        let included = workspace.join(".cargo/shared.toml");
        let optional = workspace.join(".cargo/optional.toml");
        let home_config = cargo_home.join("config.toml");
        write(
            &workspace_config,
            "include = [\"shared.toml\", { path = \"optional.toml\", optional = true }]\n",
        );
        write(&included, "[build]\ntarget = \"host\"\n");
        write(&parent_config, "[profile.test]\ndebug-assertions = false\n");
        write(&home_config, "[net]\noffline = true\n");

        let inputs = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect("the complete configuration graph must capture");
        let paths: Vec<&Path> = inputs.paths().collect();

        for expected in [
            workspace_config,
            parent_config,
            included,
            optional,
            home_config,
        ] {
            assert!(paths.contains(&expected.as_path()), "missing {expected:?}");
        }
    }

    #[test]
    fn records_legacy_precedence_and_the_missing_legacy_candidate() {
        let (_root, workspace, cargo_home) = roots();
        let legacy = workspace.join(".cargo/config");
        let preferred = workspace.join(".cargo/config.toml");
        write(&preferred, "[build]\njobs = 2\n");

        let without_legacy = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect("the preferred configuration must capture");
        write(&legacy, "[build]\njobs = 1\n");
        let with_legacy = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect("the legacy configuration must take precedence");

        assert!(without_legacy.paths().any(|path| path == legacy));
        assert!(without_legacy.paths().any(|path| path == preferred));
        assert!(with_legacy.paths().any(|path| path == legacy));
        assert!(!with_legacy.paths().any(|path| path == preferred));
    }

    #[test]
    fn detects_ignored_or_external_configuration_drift() {
        let (_root, workspace, cargo_home) = roots();
        let ignored = workspace.join(".cargo/config.toml");
        let external = cargo_home.join("config.toml");
        write(&ignored, "[env]\nCAPTURE = \"one\"\n");
        write(&external, "[net]\nretry = 1\n");
        let ignored_inputs = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect("the ignored configuration must capture");
        write(&ignored, "[env]\nCAPTURE = \"two\"\n");

        let ignored_error = ignored_inputs
            .verify()
            .expect_err("ignored configuration drift must refuse");

        assert!(matches!(ignored_error, Error::Drift { path } if path == ignored));
        let external_inputs = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect("the external configuration must capture");
        write(&external, "[net]\nretry = 2\n");

        let external_error = external_inputs
            .verify()
            .expect_err("external configuration drift must refuse");

        assert!(matches!(external_error, Error::Drift { path } if path == external));
    }

    #[test]
    fn refuses_missing_required_includes_cycles_and_malformed_documents() {
        let (_root, workspace, cargo_home) = roots();
        let config = workspace.join(".cargo/config.toml");
        write(&config, "include = [\"missing.toml\"]\n");
        let missing = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect_err("a required include must exist");
        assert!(matches!(missing, Error::MissingInclude { .. }));

        write(&config, "include = [\"cycle.toml\"]\n");
        write(
            &workspace.join(".cargo/cycle.toml"),
            "include = [\"config.toml\"]\n",
        );
        let cycle = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect_err("an include cycle must refuse");
        assert!(matches!(cycle, Error::IncludeCycle { .. }));

        write(&config, "include = 1\n");
        let malformed = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect_err("a malformed include must refuse");
        assert!(matches!(malformed, Error::Malformed { .. }));
        assert!(!malformed.to_string().contains("include = 1"));
    }

    #[test]
    fn requires_absolute_capture_roots_and_verifies_stable_absence() {
        let (_root, workspace, cargo_home) = roots();

        let relative_directory = ConfigurationInputs::capture(Path::new("workspace"), &cargo_home)
            .expect_err("a relative invocation directory must refuse");
        let relative_home = ConfigurationInputs::capture(&workspace, Path::new("cargo-home"))
            .expect_err("a relative Cargo home must refuse");
        let stable = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect("an empty absolute configuration graph must capture");

        assert!(matches!(relative_directory, Error::RelativeRoot { .. }));
        assert!(matches!(relative_home, Error::RelativeRoot { .. }));
        stable
            .verify()
            .expect("unchanged absent candidates must verify");
        assert!(format!("{stable:?}").contains("source_count"));
    }

    #[test]
    fn refuses_unreadable_and_oversized_configuration_sources() {
        let (_root, workspace, cargo_home) = roots();
        let legacy = workspace.join(".cargo/config");
        fs::create_dir_all(&legacy).expect("the directory-shaped source must build");

        let unreadable = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect_err("a directory cannot be read as configuration bytes");

        assert!(matches!(unreadable, Error::Read { .. }));
        fs::remove_dir(&legacy).expect("the directory-shaped source must be removed");
        write(&legacy, "");
        fs::File::options()
            .write(true)
            .open(&legacy)
            .expect("the oversized fixture must open")
            .set_len(MAX_CONFIGURATION_BYTES + 1)
            .expect("the oversized fixture must resize");

        let oversized = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect_err("an oversized configuration must refuse");

        assert!(matches!(oversized, Error::TooLarge { .. }));
    }

    #[test]
    fn verification_retains_read_refusals_without_exposing_bytes() {
        let (_root, workspace, cargo_home) = roots();
        let config = workspace.join(".cargo/config.toml");
        write(&config, "[env]\nSECRET = \"not-for-diagnostics\"\n");
        let inputs = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect("the present source must capture");
        fs::remove_file(&config).expect("the source must be removed");
        fs::create_dir_all(&config).expect("the directory-shaped replacement must build");

        let error = inputs
            .verify()
            .expect_err("an unreadable replacement must refuse");

        assert!(matches!(error, Error::Read { .. }));
        assert!(!error.to_string().contains("not-for-diagnostics"));
    }

    #[test]
    fn accepts_duplicate_absolute_and_required_table_includes() {
        let (_root, workspace, cargo_home) = roots();
        let config = workspace.join(".cargo/config.toml");
        let shared = workspace.join(".cargo/shared.toml");
        write(&shared, "[build]\njobs = 1\n");
        write(
            &config,
            &format!(
                "include = [\"shared.toml\", \"shared.toml\", {{ path = {:?} }}]\n",
                shared.to_string_lossy()
            ),
        );

        let inputs = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect("duplicate and absolute includes must capture once");

        assert_eq!(inputs.paths().filter(|path| *path == shared).count(), 1);
    }

    #[test]
    fn seeds_and_verifies_the_workspace_lockfile() {
        let (root, workspace, cargo_home) = roots();
        let source = workspace.join("Cargo.lock");
        let destination = root.path().join("owned/Cargo.lock");
        fs::create_dir_all(destination.parent().expect("the destination has a parent"))
            .expect("the owned directory must build");
        write(&source, "version = 4\n");
        let inputs =
            ConfigurationInputs::capture_for_workspace(&workspace, &cargo_home, &workspace)
                .expect("the workspace inputs must capture");

        assert!(
            inputs
                .seed_lockfile(&destination)
                .expect("the captured lockfile must seed")
        );
        assert_eq!(
            fs::read(&destination).expect("the seed must remain readable"),
            b"version = 4\n"
        );
        write(&source, "version = 3\n");
        assert!(matches!(inputs.verify(), Err(Error::Drift { path }) if path == source));
        fs::remove_file(&source).expect("the changed source lockfile must be removable");
        fs::create_dir_all(&source).expect("the unreadable source lockfile directory must build");
        assert!(matches!(inputs.verify(), Err(Error::Read { .. })));
    }

    #[test]
    fn refuses_each_workspace_lockfile_capture_boundary() {
        let (_root, workspace, cargo_home) = roots();
        let relative_root = ConfigurationInputs::capture_for_workspace(
            &workspace,
            &cargo_home,
            Path::new("relative"),
        )
        .expect_err("a relative workspace root must refuse");
        let relative_directory = ConfigurationInputs::capture_for_workspace(
            Path::new("relative"),
            &cargo_home,
            &workspace,
        )
        .expect_err("a relative invocation directory must refuse");
        fs::create_dir_all(workspace.join("Cargo.lock"))
            .expect("the unreadable lockfile directory must build");
        let unreadable =
            ConfigurationInputs::capture_for_workspace(&workspace, &cargo_home, &workspace)
                .expect_err("an unreadable lockfile must refuse");

        assert!(matches!(relative_root, Error::RelativeRoot { .. }));
        assert!(matches!(relative_directory, Error::RelativeRoot { .. }));
        assert!(matches!(unreadable, Error::Read { .. }));
    }

    #[test]
    fn refuses_lockfile_creation_and_write_failures() {
        let (root, workspace, cargo_home) = roots();
        let source = workspace.join("Cargo.lock");
        let destination = root.path().join("owned/Cargo.lock");
        fs::create_dir_all(destination.parent().expect("the destination has a parent"))
            .expect("the owned directory must build");
        write(&source, "version = 4\n");
        write(&destination, "occupied\n");
        let inputs =
            ConfigurationInputs::capture_for_workspace(&workspace, &cargo_home, &workspace)
                .expect("the workspace inputs must capture");

        let create_error = inputs
            .seed_lockfile(&destination)
            .expect_err("an existing destination must refuse replacement");
        let write_error = inputs
            .seed_lockfile_with(&destination, |_path| Ok(RefusingWriter))
            .expect_err("an incomplete seed write must refuse");

        assert!(matches!(create_error, Error::Seed { .. }));
        assert!(matches!(write_error, Error::Seed { .. }));
        assert_eq!(write_error.class(), FailureClass::Repository);
    }

    #[test]
    fn declines_a_lockfile_seed_without_workspace_capture() {
        let (root, workspace, cargo_home) = roots();
        let destination = root.path().join("Cargo.lock");
        let inputs = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect("configuration-only inputs must capture");

        assert!(
            !inputs
                .seed_lockfile(&destination)
                .expect("configuration-only capture has no lockfile to seed")
        );
        assert!(!destination.exists());
    }

    #[test]
    fn preserves_an_absent_workspace_lockfile() {
        let (root, workspace, cargo_home) = roots();
        let source = workspace.join("Cargo.lock");
        let destination = root.path().join("owned/Cargo.lock");
        fs::create_dir_all(destination.parent().expect("the destination has a parent"))
            .expect("the owned directory must build");
        let inputs =
            ConfigurationInputs::capture_for_workspace(&workspace, &cargo_home, &workspace)
                .expect("the absent workspace lockfile must capture");

        assert!(
            !inputs
                .seed_lockfile(&destination)
                .expect("absence needs no seed")
        );
        assert!(!destination.exists());
        write(&source, "version = 4\n");
        assert!(matches!(inputs.verify(), Err(Error::Drift { path }) if path == source));
    }

    #[test]
    fn refuses_every_malformed_include_shape_without_echoing_contents() {
        let (_root, workspace, cargo_home) = roots();
        let config = workspace.join(".cargo/config.toml");
        let cases: [(&[u8], &str); 7] = [
            (b"\xff", "not UTF-8"),
            (b"include = [", "not valid TOML"),
            (b"include = [1]\n", "not a string or inline table"),
            (
                b"include = [{ path = \"one.toml\", extra = true }]\n",
                "unknown field",
            ),
            (b"include = [{ optional = true }]\n", "no string path"),
            (
                b"include = [{ path = \"one.toml\", optional = 1 }]\n",
                "not Boolean",
            ),
            (b"include = [\"one.conf\"]\n", "does not end in .toml"),
        ];
        for (document, diagnosis) in cases {
            fs::create_dir_all(config.parent().expect("the config must have a parent"))
                .expect("the configuration directory must build");
            fs::write(&config, document).expect("the malformed document must be written");

            let error = ConfigurationInputs::capture(&workspace, &cargo_home)
                .expect_err("each malformed include shape must refuse");

            assert!(error.to_string().contains(diagnosis), "{error}");
        }
    }

    #[test]
    fn bounds_the_recursive_configuration_graph() {
        let (_root, workspace, cargo_home) = roots();
        let config = workspace.join(".cargo/config.toml");
        let source_count: usize = 300;
        let includes = (0..source_count)
            .map(|index| format!("{{ path = \"missing-{index}.toml\", optional = true }}"))
            .collect::<Vec<_>>()
            .join(", ");
        write(&config, &format!("include = [{includes}]\n"));

        let error = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect_err("an unbounded include graph must refuse");

        assert!(matches!(error, Error::TooManySources { .. }));
    }

    #[test]
    fn retains_internal_stability_and_path_normalization_invariants() {
        let (_root, workspace, _cargo_home) = roots();
        let path = workspace.join("one.toml");
        let mut capture = Capture::default();
        capture
            .record(path.clone(), SourceState::Missing)
            .expect("the first state must record");

        let unstable = capture
            .record(path, SourceState::Present(Vec::new()))
            .expect_err("a second state for one path must refuse");
        let parentless = capture
            .include(
                Path::new("config.toml"),
                Include {
                    path: PathBuf::from("missing.toml"),
                    optional: false,
                },
            )
            .expect_err("a parentless required include must remain required");
        let normalized = normalize(&workspace.join("one/./two/../three"));

        assert!(matches!(unstable, Error::Unstable { .. }));
        assert!(matches!(parentless, Error::MissingInclude { .. }));
        assert_eq!(normalized, workspace.join("one/three"));
        assert_eq!(format!("{:?}", SourceState::Missing), "Missing");
        assert!(format!("{:?}", SourceState::Present(vec![1, 2])).contains("bytes: 2"));
    }

    #[test]
    fn renders_every_bounded_error_without_a_source() {
        let path = PathBuf::from("/workspace/.cargo/config.toml");
        let errors = [
            Error::MissingCargoHome,
            Error::RelativeRoot {
                kind: "Cargo home",
                path: PathBuf::from("relative"),
            },
            Error::Read {
                path: path.clone(),
                detail: "refused".to_owned(),
            },
            Error::Seed {
                path: path.clone(),
                detail: "refused".to_owned(),
            },
            Error::TooLarge {
                path: path.clone(),
                bytes: MAX_CONFIGURATION_BYTES + 1,
            },
            Error::Malformed {
                path: path.clone(),
                detail: "invalid",
            },
            Error::MissingInclude { path: path.clone() },
            Error::IncludeCycle { path: path.clone() },
            Error::Unstable { path: path.clone() },
            Error::TooManySources { limit: 1 },
            Error::Drift { path },
        ];

        for error in errors {
            assert!(!error.to_string().is_empty());
            assert!(error.source().is_none());
        }
    }

    #[test]
    fn resolves_explicit_relative_and_platform_cargo_homes() {
        let directory = Path::new("/workspace/member");

        let explicit_absolute = cargo_home_from(
            directory,
            Some("/cargo-home".into()),
            Some("/home/user".into()),
            None,
        )
        .expect("an explicit absolute Cargo home must win");
        let explicit_relative = cargo_home_from(
            directory,
            Some("owned-cargo".into()),
            Some("/home/user".into()),
            None,
        )
        .expect("a relative explicit Cargo home must use the child directory");
        let unix = cargo_home_from(directory, None, Some("/home/user".into()), None)
            .expect("the Unix platform home must resolve");
        let windows = cargo_home_from(directory, None, None, Some("/Users/user".into()))
            .expect("the Windows platform home fallback must resolve");

        assert_eq!(explicit_absolute, PathBuf::from("/cargo-home"));
        assert_eq!(
            explicit_relative,
            PathBuf::from("/workspace/member/owned-cargo")
        );
        assert_eq!(unix, PathBuf::from("/home/user/.cargo"));
        assert_eq!(windows, PathBuf::from("/Users/user/.cargo"));
    }

    #[test]
    fn refuses_missing_or_relative_platform_home_inputs() {
        let relative_directory = cargo_home_from(
            Path::new("workspace"),
            Some("cargo-home".into()),
            None,
            None,
        )
        .expect_err("the child directory must be absolute");
        let missing = cargo_home_from(Path::new("/workspace"), None, None, None)
            .expect_err("a missing Cargo and platform home must refuse");
        let relative_platform = cargo_home_from(
            Path::new("/workspace"),
            None,
            Some("home/user".into()),
            None,
        )
        .expect_err("a relative platform home must refuse");

        assert!(matches!(relative_directory, Error::RelativeRoot { .. }));
        assert!(matches!(missing, Error::MissingCargoHome));
        assert!(matches!(relative_platform, Error::RelativeRoot { .. }));
        assert_eq!(missing.class(), FailureClass::Repository);
        assert_eq!(
            Error::Read {
                path: PathBuf::from("/configuration"),
                detail: "refused".to_owned(),
            }
            .class(),
            FailureClass::Tooling
        );
    }

    #[test]
    fn retains_each_recursive_error_edge_and_post_read_bound() {
        let (_root, workspace, cargo_home) = roots();
        write(&cargo_home.join("config.toml"), "include = 1\n");
        let home_error = ConfigurationInputs::capture(&workspace, &cargo_home)
            .expect_err("a malformed Cargo-home source must refuse");
        let invalid_path = Path::new("\0");
        let metadata_error = SourceState::read(invalid_path)
            .expect_err("an invalid operating-system path must refuse");
        let post_read = SourceState::from_bytes(
            Path::new("/oversized.toml"),
            vec![
                0;
                usize::try_from(MAX_CONFIGURATION_BYTES + 1)
                    .expect("the configured bound must fit usize")
            ],
        )
        .expect_err("a post-read oversized source must refuse");

        assert!(matches!(home_error, Error::Malformed { .. }));
        assert!(matches!(metadata_error, Error::Read { .. }));
        assert!(matches!(post_read, Error::TooLarge { .. }));

        let preferred = workspace.join(".cargo/config.toml");
        fs::create_dir_all(&preferred).expect("the directory-shaped preferred source must build");
        let mut preferred_capture = Capture::default();
        let preferred_error = preferred_capture
            .discover(&workspace.join(".cargo"))
            .expect_err("an unreadable preferred source must refuse");
        assert!(matches!(preferred_error, Error::Read { .. }));

        let mut bounded = Capture::default();
        for index in 0..MAX_CONFIGURATION_SOURCES {
            bounded
                .record(
                    workspace.join(format!("already-{index}.toml")),
                    SourceState::Missing,
                )
                .expect("each source within the bound must record");
        }
        let bound_error = bounded
            .discover(&workspace.join("empty-cargo"))
            .expect_err("the first discovered source above the bound must refuse");
        assert!(matches!(bound_error, Error::TooManySources { .. }));

        let unstable_path = workspace.join("unstable.toml");
        let mut unstable = Capture::default();
        unstable
            .record(unstable_path.clone(), SourceState::Missing)
            .expect("the missing state must record");
        let load_error = unstable
            .load(unstable_path, b"")
            .expect_err("loading bytes after recorded absence must refuse");
        let include_error = unstable
            .include(
                &workspace.join("config.toml"),
                Include {
                    path: PathBuf::from("\0"),
                    optional: false,
                },
            )
            .expect_err("an unreadable include path must refuse");

        assert!(matches!(load_error, Error::Unstable { .. }));
        assert!(matches!(include_error, Error::Read { .. }));
        assert_eq!(normalize(Path::new("./one/../two")), PathBuf::from("two"));
    }
}
