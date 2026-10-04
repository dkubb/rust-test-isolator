//! Finite work for private dependency targets and cache snapshots.
//!
//! Path quota counts component-normalized root-relative encoded bytes.
//! Inputs must share the root component prefix. Parent remainders and
//! distinct canonical-alias spellings refuse before filesystem access.
//! Callers retain canonical-container and no-follow trust checks: this
//! budget is not a general physical containment check. Walkers join individual
//! entry names and literals, whose existing relative charges are unchanged.
#![expect(
    clippy::implicit_return,
    clippy::question_mark_used,
    reason = "bounded filesystem operations preserve the original I/O cause"
)]
#![expect(
    clippy::redundant_pub_crate,
    reason = "the private crate module provides real shared production APIs"
)]
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};

/// Per-file ceiling shared by bounded reading and byte admission.
const CONTROL_READ_LIMIT: u64 = 8 * 1024 * 1024;

/// Finite filesystem and control work for one dependency target or cache snapshot.
#[derive(Debug)]
pub(crate) struct TargetBudget<'root> {
    /// Aggregate control bytes still admitted before decoding.
    controls: usize,
    /// Directory entries still admitted before accumulation.
    entries: usize,
    /// Aggregate relative path bytes still admitted.
    paths: usize,
    /// Aggregate regular payload bytes still admitted by metadata.
    payloads: u64,
    /// The target whose generated entries this walk can inspect.
    root: &'root Path,
}

impl<'root> TargetBudget<'root> {
    /// Uses finite cache-only ceilings; exceeding them preserves a cold build.
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "seed is the first production constructor consumer before cache admission"
        )
    )]
    #[inline]
    #[must_use]
    pub(crate) const fn new(root: &'root Path, payload_limit: u64) -> Self {
        Self {
            root,
            entries: 0x0001_0000,
            paths: 8 * 1024 * 1024,
            controls: 8 * 1024 * 1024,
            payloads: payload_limit,
        }
    }

    /// Charges aggregate admitted bytes before decoding; each attempted read is bounded.
    /// A final rejected read may use the reader's finite buffer without admitting its bytes.
    pub(crate) fn read_control(&mut self, path: &Path) -> io::Result<Vec<u8>> {
        let relative = path.strip_prefix(self.root).map_err(io::Error::other)?;
        if relative
            .components()
            .any(|component| component == Component::ParentDir)
        {
            return Err(io::Error::other(
                "budget paths must not contain parent components",
            ));
        }
        let bytes = read_control_file(path)?;
        self.controls = self
            .controls
            .checked_sub(bytes.len())
            .ok_or_else(|| invalid("dependency aggregate control bytes exhausted"))?;
        Ok(bytes)
    }
    /// Charges every generated entry before collecting or recursing into it.
    #[expect(
        clippy::filetype_is_file,
        reason = "only regular payloads consume the byte budget; special files are refused by callers"
    )]
    #[expect(
        clippy::return_and_then,
        reason = "filesystem errors are delegated without separate race-dependent branches"
    )]
    pub(crate) fn read_directory(&mut self, directory: &Path) -> io::Result<Vec<fs::DirEntry>> {
        const MAX_DEPTH: usize = 32;
        let directory_relative = directory
            .strip_prefix(self.root)
            .map_err(io::Error::other)?;
        if directory_relative
            .components()
            .any(|component| component == Component::ParentDir)
        {
            return Err(io::Error::other(
                "budget paths must not contain parent components",
            ));
        }
        if directory_relative.components().count() >= MAX_DEPTH {
            return Err(invalid("dependency traversal depth exhausted"));
        }
        let normalized_relative = directory_relative.components().collect::<PathBuf>();
        let mut entries = Vec::new();
        fs::read_dir(directory)?.try_for_each(|item| {
            item.and_then(|entry| {
                let relative = normalized_relative.join(entry.file_name());
                self.entries = self
                    .entries
                    .checked_sub(1)
                    .ok_or_else(|| invalid("dependency traversal entries exhausted"))?;
                self.paths = self
                    .paths
                    .checked_sub(relative.as_os_str().as_encoded_bytes().len())
                    .ok_or_else(|| invalid("dependency traversal paths exhausted"))?;
                entry
                    .file_type()
                    .and_then(|kind| {
                        if kind.is_file() {
                            entry.metadata().and_then(|metadata| {
                                self.payloads =
                                    self.payloads.checked_sub(metadata.len()).ok_or_else(|| {
                                        invalid("dependency traversal payload bytes exhausted")
                                    })?;
                                Ok(())
                            })
                        } else {
                            Ok(())
                        }
                    })
                    .map(|()| entries.push(entry))
            })
        })?;
        Ok(entries)
    }
}

/// Bounds controls and refuses links before decoding Cargo bytes.
#[expect(
    clippy::single_call_fn,
    reason = "aggregate admission owns the private file reader"
)]
#[expect(
    clippy::return_and_then,
    reason = "open and bounded-read errors retain their original cause through composition"
)]
fn read_control_file(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid("control must be a regular file"));
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(CONTROL_READ_LIMIT + 1).read_to_end(&mut bytes))
        .and_then(|_length| bounded_control_bytes(bytes))
}

/// Keeps opaque control bytes within the reader's admission limit.
#[expect(
    clippy::single_call_fn,
    reason = "the file reader owns control byte admission"
)]
fn bounded_control_bytes(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    if u64::try_from(bytes.len()).is_ok_and(|length| length <= CONTROL_READ_LIMIT) {
        Ok(bytes)
    } else {
        Err(invalid("control exceeds read bound"))
    }
}

/// Carries a bounded admission refusal with the original I/O category.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::inline_modules,
    reason = "direct inline filesystem contracts fail loudly on fixture errors"
)]
mod tests {

    mod target_budget {
        mod new {
            use std::path::Path;

            #[test]
            fn anchors_every_production_ceiling() {
                let root = Path::new("target");

                let budget = super::super::super::TargetBudget::new(root, 2 * 1024 * 1024 * 1024);

                assert_eq!(
                    (
                        budget.root,
                        budget.entries,
                        budget.paths,
                        budget.controls,
                        budget.payloads
                    ),
                    (
                        root,
                        0x0001_0000,
                        8 * 1024 * 1024,
                        8 * 1024 * 1024,
                        2 * 1024 * 1024 * 1024
                    )
                );
            }
        }
        mod read_directory {
            use core::ops::Range;
            use std::fs;
            #[cfg(unix)]
            use std::os::unix::fs::symlink;

            #[test]
            fn admits_exact_directory_budgets() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();

                let result = budget.read_directory(&fixture.root);

                assert_eq!(result.expect("exact directory ceilings").len(), 1);
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }

            #[test]
            fn refuses_exhausted_entry_budget() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();
                budget.entries = 0;

                let result = budget.read_directory(&fixture.root);

                assert_eq!(
                    result.expect_err("entry ceiling").to_string(),
                    "dependency traversal entries exhausted"
                );
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }

            #[test]
            fn refuses_short_path_budget() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();
                budget.paths = 4;

                let result = budget.read_directory(&fixture.root);

                assert_eq!(
                    result.expect_err("path ceiling").to_string(),
                    "dependency traversal paths exhausted"
                );
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }

            #[test]
            fn refuses_short_payload_budget() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();
                budget.payloads = fixture.length.checked_sub(1).expect("nonempty payload");

                let result = budget.read_directory(&fixture.root);

                assert_eq!(
                    result.expect_err("payload ceiling").to_string(),
                    "dependency traversal payload bytes exhausted"
                );
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }

            #[test]
            fn refuses_foreign_directory() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();

                let result = budget.read_directory(fixture.owned.path());

                result.expect_err("foreign input is refused");
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }

            #[test]
            fn admits_depth_thirty_one() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();
                let levels: Range<usize> = 0..31;
                let directory = levels.fold(fixture.root.clone(), |path, _level| path.join("a"));
                fs::create_dir_all(&directory).expect("depth31");

                let result = budget.read_directory(&directory);

                assert!(result.expect("depth31").is_empty());
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }

            #[test]
            fn refuses_depth_thirty_two() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();
                let levels: Range<usize> = 0..32;
                let directory = levels.fold(fixture.root.clone(), |path, _level| path.join("a"));
                fs::create_dir_all(&directory).expect("depth32");

                let result = budget.read_directory(&directory);

                assert_eq!(
                    result.expect_err("depth32").to_string(),
                    "dependency traversal depth exhausted"
                );
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }
            #[test]
            fn charges_exact_trailing_separators() {
                let (_owned, root, directory, path) =
                    super::super::super::tests::normalized_fixture("a//");
                let mut budget = super::super::super::TargetBudget::new(&root, 7);
                budget.paths = 3;

                let result = budget.read_directory(&directory);

                assert_eq!(result.expect("exact normalized quota").len(), 1);
                assert_eq!(budget.paths, 0);
                assert_eq!(fs::read(&path).expect("donor preserved"), b"payload");
            }

            #[test]
            fn refuses_one_short_trailing_separators() {
                let (_owned, root, directory, path) =
                    super::super::super::tests::normalized_fixture("a//");
                let mut budget = super::super::super::TargetBudget::new(&root, 7);
                budget.paths = 2;

                let result = budget.read_directory(&directory);

                assert_eq!(
                    result.expect_err("short normalized quota").to_string(),
                    "dependency traversal paths exhausted"
                );
                assert_eq!(fs::read(&path).expect("donor preserved"), b"payload");
            }

            #[test]
            fn charges_exact_trailing_current_component() {
                let (_owned, root, directory, path) =
                    super::super::super::tests::normalized_fixture("a/./");
                let mut budget = super::super::super::TargetBudget::new(&root, 7);
                budget.paths = 3;

                let result = budget.read_directory(&directory);

                assert_eq!(result.expect("exact normalized quota").len(), 1);
                assert_eq!(budget.paths, 0);
                assert_eq!(fs::read(&path).expect("donor preserved"), b"payload");
            }

            #[test]
            fn refuses_one_short_trailing_current_component() {
                let (_owned, root, directory, path) =
                    super::super::super::tests::normalized_fixture("a/./");
                let mut budget = super::super::super::TargetBudget::new(&root, 7);
                budget.paths = 2;

                let result = budget.read_directory(&directory);

                assert_eq!(
                    result.expect_err("short normalized quota").to_string(),
                    "dependency traversal paths exhausted"
                );
                assert_eq!(fs::read(&path).expect("donor preserved"), b"payload");
            }

            #[test]
            fn charges_exact_interior_separators() {
                let (_owned, root, directory, path) =
                    super::super::super::tests::normalized_fixture("a//b");
                let mut budget = super::super::super::TargetBudget::new(&root, 7);
                budget.paths = 5;

                let result = budget.read_directory(&directory);

                assert_eq!(result.expect("exact normalized quota").len(), 1);
                assert_eq!(budget.paths, 0);
                assert_eq!(fs::read(&path).expect("donor preserved"), b"payload");
            }

            #[test]
            fn refuses_one_short_interior_separators() {
                let (_owned, root, directory, path) =
                    super::super::super::tests::normalized_fixture("a//b");
                let mut budget = super::super::super::TargetBudget::new(&root, 7);
                budget.paths = 4;

                let result = budget.read_directory(&directory);

                assert_eq!(
                    result.expect_err("short normalized quota").to_string(),
                    "dependency traversal paths exhausted"
                );
                assert_eq!(fs::read(&path).expect("donor preserved"), b"payload");
            }

            #[test]
            fn charges_exact_interior_current_component() {
                let (_owned, root, directory, path) =
                    super::super::super::tests::normalized_fixture("a/./b");
                let mut budget = super::super::super::TargetBudget::new(&root, 7);
                budget.paths = 5;

                let result = budget.read_directory(&directory);

                assert_eq!(result.expect("exact normalized quota").len(), 1);
                assert_eq!(budget.paths, 0);
                assert_eq!(fs::read(&path).expect("donor preserved"), b"payload");
            }

            #[test]
            fn refuses_one_short_interior_current_component() {
                let (_owned, root, directory, path) =
                    super::super::super::tests::normalized_fixture("a/./b");
                let mut budget = super::super::super::TargetBudget::new(&root, 7);
                budget.paths = 4;

                let result = budget.read_directory(&directory);

                assert_eq!(
                    result.expect_err("short normalized quota").to_string(),
                    "dependency traversal paths exhausted"
                );
                assert_eq!(fs::read(&path).expect("donor preserved"), b"payload");
            }

            #[test]
            fn refuses_parent_component_before_filesystem_access() {
                let (_owned, root, _directory, donor) =
                    super::super::super::tests::normalized_fixture("a");
                let path = root.join("../outside");
                let mut budget = super::super::super::TargetBudget::new(&root, 7);

                let result = budget.read_directory(&path);

                assert_eq!(
                    result.expect_err("foreign parent").to_string(),
                    "budget paths must not contain parent components"
                );
                assert_eq!(fs::read(&donor).expect("donor preserved"), b"payload");
            }
            #[cfg(unix)]
            #[test]
            fn refuses_canonical_spelling_against_an_alias_root() {
                let (owned, root, _directory, donor) =
                    super::super::super::tests::normalized_fixture("a");
                let alias = owned.path().join("alias");
                symlink(&root, &alias).expect("root alias");
                let canonical = root.canonicalize().expect("canonical root").join("a");
                let mut budget = super::super::super::TargetBudget::new(&alias, 7);

                let result = budget.read_directory(&canonical);

                assert_eq!(
                    result.expect_err("foreign root spelling").to_string(),
                    "prefix not found"
                );
                assert_eq!(fs::read(&donor).expect("donor preserved"), b"payload");
                assert_eq!(fs::read_link(&alias).expect("alias preserved"), root);
            }

            #[test]
            fn charges_exact_bytes_with_a_trailing_root_separator() {
                let (_owned, root, directory, donor) =
                    super::super::super::tests::normalized_fixture("a");
                let trailing_root = root.join("");
                let mut budget = super::super::super::TargetBudget::new(&trailing_root, 7);
                budget.paths = 3;

                let result = budget.read_directory(&directory);

                assert_eq!(result.expect("normalized root quota").len(), 1);
                assert_eq!(budget.paths, 0);
                assert_eq!(fs::read(&donor).expect("donor preserved"), b"payload");
            }
        }

        mod read_control {
            use std::fs;
            use std::io::ErrorKind;
            #[cfg(unix)]
            use std::os::unix::fs::symlink;

            #[test]
            fn admits_exact_control_budget() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();

                let result = budget.read_control(&fixture.path);

                assert_eq!(result.expect("exact control ceiling"), fixture.payload);
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }
            #[test]
            fn refuses_exhausted_control_budget() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();
                budget.controls = 0;

                let result = budget.read_control(&fixture.path);

                assert_eq!(
                    result.expect_err("control ceiling").to_string(),
                    "dependency aggregate control bytes exhausted"
                );
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }
            #[test]
            fn refuses_short_control_budget() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();
                budget.controls = fixture
                    .payload
                    .len()
                    .checked_sub(1)
                    .expect("nonempty control");

                let result = budget.read_control(&fixture.path);

                assert_eq!(
                    result.expect_err("control ceiling").to_string(),
                    "dependency aggregate control bytes exhausted"
                );
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }
            #[test]
            fn refuses_nonregular_control() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();
                fs::remove_file(&fixture.path).expect("remove control");
                fs::create_dir_all(&fixture.path).expect("nonregular control");

                let result = budget.read_control(&fixture.path);

                assert_eq!(
                    result.expect_err("nonregular control").to_string(),
                    "control must be a regular file"
                );
                assert!(
                    fs::symlink_metadata(&fixture.path)
                        .expect("retained directory")
                        .is_dir()
                );
            }
            #[test]
            fn refuses_foreign_control() {
                let bytes: &[u8] = b"control";
                let fixture = super::super::super::tests::budget_fixture(bytes);
                let mut budget =
                    super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                budget.entries = 1;
                budget.paths = 5;
                budget.controls = fixture.payload.len();
                let outside = fixture.owned.path().join("foreign");
                fs::write(&outside, &fixture.payload).expect("foreign control");

                let result = budget.read_control(&outside);

                result.expect_err("foreign input is refused");
                assert_eq!(
                    fs::read(outside).expect("foreign preserved"),
                    fixture.payload
                );
                assert_eq!(
                    fs::read(&fixture.path).expect("donor preserved"),
                    fixture.payload
                );
            }
            #[test]
            fn refuses_parent_component_before_filesystem_access() {
                let (_owned, root, _directory, donor) =
                    super::super::super::tests::normalized_fixture("a");
                let path = root.join("../outside");
                let mut budget = super::super::super::TargetBudget::new(&root, 7);

                let result = budget.read_control(&path);

                assert_eq!(
                    result.expect_err("foreign parent").to_string(),
                    "budget paths must not contain parent components"
                );
                assert_eq!(fs::read(&donor).expect("donor preserved"), b"payload");
            }
            #[cfg(unix)]
            #[test]
            fn refuses_canonical_spelling_against_an_alias_root() {
                let (owned, root, _directory, donor) =
                    super::super::super::tests::normalized_fixture("a");
                let alias = owned.path().join("alias");
                symlink(&root, &alias).expect("root alias");
                let canonical = root.canonicalize().expect("canonical root").join("a/x");
                let mut budget = super::super::super::TargetBudget::new(&alias, 7);

                let result = budget.read_control(&canonical);

                assert_eq!(
                    result.expect_err("foreign root spelling").to_string(),
                    "prefix not found"
                );
                assert_eq!(fs::read(&donor).expect("donor preserved"), b"payload");
                assert_eq!(fs::read_link(&alias).expect("alias preserved"), root);
            }
            #[test]
            fn admits_an_exactly_bounded_control() {
                let (owned, path, expected) =
                    super::super::super::tests::bounded_control_fixture(8 * 1024 * 1024, 0);
                let mut budget =
                    super::super::super::TargetBudget::new(owned.path(), 2 * 1024 * 1024 * 1024);

                let result = budget.read_control(&path);

                assert_eq!(result.expect("exact read ceiling"), expected);
                assert_eq!(budget.controls, 0);
                assert_eq!(fs::read(&path).expect("donor preserved"), expected);
            }

            #[test]
            fn refuses_a_control_one_byte_over_the_read_ceiling() {
                let (owned, path, expected) =
                    super::super::super::tests::bounded_control_fixture(8 * 1024 * 1024 + 1, 0);
                let mut budget =
                    super::super::super::TargetBudget::new(owned.path(), 2 * 1024 * 1024 * 1024);

                let result = budget.read_control(&path);

                let error = result.expect_err("per-file read ceiling");
                assert_eq!(error.kind(), ErrorKind::InvalidData);
                assert_eq!(error.to_string(), "control exceeds read bound");
                assert_eq!(budget.controls, 8 * 1024 * 1024);
                assert_eq!(fs::read(&path).expect("donor preserved"), expected);
            }
        }
    }
    use std::fs;
    use std::path::PathBuf;
    pub(in crate::target_budget) struct BudgetFixture {
        pub length: u64,
        pub owned: tempfile::TempDir,
        pub path: PathBuf,
        pub payload: Vec<u8>,
        pub root: PathBuf,
    }

    pub(in crate::target_budget) fn budget_fixture(bytes: &[u8]) -> BudgetFixture {
        let owned = tempfile::tempdir().expect("budget fixture");
        let root = owned.path().join("target");
        fs::create_dir_all(&root).expect("target");
        let path = root.join("entry");
        let mut payload = bytes.to_vec();
        payload.push(b'x');
        fs::write(&path, &payload).expect("control");
        let length = u64::try_from(payload.len()).expect("small payload");
        BudgetFixture {
            length,
            owned,
            path,
            payload,
            root,
        }
    }
    /// Arranges one immutable payload under a requested directory spelling.
    pub(in crate::target_budget) fn normalized_fixture(
        relative: &str,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let owned = tempfile::tempdir().expect("owned fixture");
        let root = owned.path().join("target");
        let directory = root.join(relative);
        let physical_directory = directory.components().collect::<PathBuf>();
        fs::create_dir_all(&physical_directory).expect("directory");
        let path = directory.join("x");
        fs::write(&path, b"payload").expect("payload");
        (owned, root, directory, path)
    }
    /// Arranges the original per-file boundary with independently retained bytes.
    pub(in crate::target_budget) fn bounded_control_fixture(
        length: usize,
        byte: u8,
    ) -> (tempfile::TempDir, PathBuf, Vec<u8>) {
        let owned = tempfile::tempdir().expect("owned control fixture");
        let path = owned.path().join("control");
        let expected = vec![byte; length];
        fs::write(&path, &expected).expect("bounded control input");
        (owned, path, expected)
    }
}
#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::inline_modules,
    reason = "generated direct filesystem contracts fail loudly on fixture errors"
)]
mod proptests {
    mod target_budget {
        mod new {
            use proptest::prelude::*;
            use std::path::Path;

            proptest! {
                            #[test]
                            fn retains_only_the_requested_finite_payload_ceiling(limit in any::<u64>()) {let root = Path::new("target");

            let budget = super::super::super::TargetBudget::new(root, limit);

            assert_eq!((budget.root, budget.entries, budget.paths, budget.controls, budget.payloads), (root, 0x0001_0000, 8 * 1024 * 1024, 8 * 1024 * 1024, limit));}
                        }
        }
        mod read_directory {
            use core::ops::Range;
            use proptest::prelude::*;
            use proptest::test_runner::Config;
            use std::fs;

            const PADDING: Range<usize> = 1..8;

            proptest! {
             #![proptest_config(Config::with_cases(16))]
             #[test]
             fn admits_exact_directory_budgets_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = super::super::super::tests::budget_fixture(&bytes);
            let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
            budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();


            let result = budget.read_directory(&fixture.root);

            assert_eq!(result.expect("exact directory ceilings").len(), 1);
            assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
             }
            }

            proptest! {
             #![proptest_config(Config::with_cases(16))]
             #[test]
             fn refuses_exhausted_entry_budget_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = super::super::super::tests::budget_fixture(&bytes);
            let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
            budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();
            budget.entries = 0;

            let result = budget.read_directory(&fixture.root);

            assert_eq!(result.expect_err("entry ceiling").to_string(), "dependency traversal entries exhausted");
            assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
             }
            }

            proptest! {
             #![proptest_config(Config::with_cases(16))]
             #[test]
             fn refuses_short_path_budget_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = super::super::super::tests::budget_fixture(&bytes);
            let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
            budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();
            budget.paths = 4;

            let result = budget.read_directory(&fixture.root);

            assert_eq!(result.expect_err("path ceiling").to_string(), "dependency traversal paths exhausted");
            assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
             }
            }

            proptest! {
             #![proptest_config(Config::with_cases(16))]
             #[test]
             fn refuses_short_payload_budget_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = super::super::super::tests::budget_fixture(&bytes);
            let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
            budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();
            budget.payloads = fixture.length.checked_sub(1).expect("nonempty payload");

            let result = budget.read_directory(&fixture.root);

            assert_eq!(result.expect_err("payload ceiling").to_string(), "dependency traversal payload bytes exhausted");
            assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
             }
            }

            proptest! {
             #![proptest_config(Config::with_cases(16))]
             #[test]
             fn refuses_foreign_directory_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = super::super::super::tests::budget_fixture(&bytes);
            let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
            budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();


            let result = budget.read_directory(fixture.owned.path());

            result.expect_err("foreign input is refused");
            assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
             }
            }

            proptest! {
                         #![proptest_config(Config::with_cases(16))]
                         #[test]
                         fn admits_depth_thirty_one_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
                        let fixture = super::super::super::tests::budget_fixture(&bytes);
                        let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                        budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();
                        let levels: Range<usize> = 0..31;
            let directory = levels.fold(fixture.root.clone(), |path, _level| path.join("a")); fs::create_dir_all(&directory).expect("depth31");

                        let result = budget.read_directory(&directory);

                        assert!(result.expect("depth31").is_empty());
                        assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
                         }
                        }

            proptest! {
                         #![proptest_config(Config::with_cases(16))]
                         #[test]
                         fn refuses_depth_thirty_two_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
                        let fixture = super::super::super::tests::budget_fixture(&bytes);
                        let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
                        budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();
                        let levels: Range<usize> = 0..32;
            let directory = levels.fold(fixture.root.clone(), |path, _level| path.join("a")); fs::create_dir_all(&directory).expect("depth32");

                        let result = budget.read_directory(&directory);

                        assert_eq!(result.expect_err("depth32").to_string(), "dependency traversal depth exhausted");
                        assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
                         }
                        }
            proptest! {
                #![proptest_config(Config::with_cases(16))]
                #[test]
                fn charges_only_normalized_padding(padding in PADDING) {
                    let spelling = format!("a/{}./b{}", "/".repeat(padding), "/".repeat(padding));
                    let (_owned, root, directory, path) = super::super::super::tests::normalized_fixture(&spelling);
                    let mut budget = super::super::super::TargetBudget::new(&root, 7);
                    budget.paths = 5;

                    let result = budget.read_directory(&directory);

                    assert_eq!(result.expect("normalized quota").len(), 1); assert_eq!(budget.paths, 0);
                    assert_eq!(fs::read(&path).expect("donor preserved"), b"payload");
                }
            }

            proptest! {
                #![proptest_config(Config::with_cases(16))]
                #[test]
                fn refuses_one_short_normalized_padding(padding in PADDING) {
                    let spelling = format!("a/{}./b{}", "/".repeat(padding), "/".repeat(padding));
                    let (_owned, root, directory, path) = super::super::super::tests::normalized_fixture(&spelling);
                    let mut budget = super::super::super::TargetBudget::new(&root, 7);
                    budget.paths = 4;

                    let result = budget.read_directory(&directory);

                    assert_eq!(result.expect_err("short normalized quota").to_string(), "dependency traversal paths exhausted");
                    assert_eq!(fs::read(&path).expect("donor preserved"), b"payload");
                }
            }
            proptest! {
                #![proptest_config(Config::with_cases(16))]
                #[test]
                fn refuses_parent_components_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
                    let fixture = super::super::super::tests::budget_fixture(&bytes);
                    let outside = fixture.root.join("../escape");
                    let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);

                    let result = budget.read_directory(&outside);

                    assert_eq!(result.expect_err("foreign parent").to_string(), "budget paths must not contain parent components");
                    assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
                }
            }
        }

        mod read_control {
            use proptest::prelude::*;
            use proptest::test_runner::Config;
            use std::fs;
            use std::io::ErrorKind;

            proptest! {
             #![proptest_config(Config::with_cases(16))]
             #[test]
             fn admits_exact_control_budget_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = super::super::super::tests::budget_fixture(&bytes);
            let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
            budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();


            let result = budget.read_control(&fixture.path);

            assert_eq!(result.expect("exact control ceiling"), fixture.payload);
            assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
             }
            }
            proptest! {
             #![proptest_config(Config::with_cases(16))]
             #[test]
             fn refuses_exhausted_control_budget_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = super::super::super::tests::budget_fixture(&bytes);
            let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
            budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();
            budget.controls = 0;

            let result = budget.read_control(&fixture.path);

            assert_eq!(result.expect_err("control ceiling").to_string(), "dependency aggregate control bytes exhausted");
            assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
             }
            }
            proptest! {
             #![proptest_config(Config::with_cases(16))]
             #[test]
             fn refuses_short_control_budget_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = super::super::super::tests::budget_fixture(&bytes);
            let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
            budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();
            budget.controls = fixture.payload.len().checked_sub(1).expect("nonempty control");

            let result = budget.read_control(&fixture.path);

            assert_eq!(result.expect_err("control ceiling").to_string(), "dependency aggregate control bytes exhausted");
            assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
             }
            }
            proptest! {
             #![proptest_config(Config::with_cases(16))]
             #[test]
             fn refuses_nonregular_control_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = super::super::super::tests::budget_fixture(&bytes);
            let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
            budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();
            fs::remove_file(&fixture.path).expect("remove control"); fs::create_dir_all(&fixture.path).expect("nonregular control");

            let result = budget.read_control(&fixture.path);

            assert_eq!(result.expect_err("nonregular control").to_string(), "control must be a regular file"); assert!(fs::symlink_metadata(&fixture.path).expect("retained directory").is_dir());

             }
            }
            proptest! {
             #![proptest_config(Config::with_cases(16))]
             #[test]
             fn refuses_foreign_control_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
            let fixture = super::super::super::tests::budget_fixture(&bytes);
            let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);
            budget.entries = 1; budget.paths = 5; budget.controls = fixture.payload.len();
            let outside = fixture.owned.path().join("foreign"); fs::write(&outside, &fixture.payload).expect("foreign control");

            let result = budget.read_control(&outside);

            result.expect_err("foreign input is refused"); assert_eq!(fs::read(outside).expect("foreign preserved"), fixture.payload);
            assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
             }
            }
            proptest! {
                #![proptest_config(Config::with_cases(16))]
                #[test]
                fn refuses_parent_components_for_each_payload(bytes in prop::collection::vec(any::<u8>(), 0..80)) {
                    let fixture = super::super::super::tests::budget_fixture(&bytes);
                    let outside = fixture.root.join("../escape");
                    let mut budget = super::super::super::TargetBudget::new(&fixture.root, fixture.length);

                    let result = budget.read_control(&outside);

                    assert_eq!(result.expect_err("foreign parent").to_string(), "budget paths must not contain parent components");
                    assert_eq!(fs::read(&fixture.path).expect("donor preserved"), fixture.payload);
                }
            }
            proptest! {
                #![proptest_config(Config::with_cases(4))]
                #[test]
                fn admits_every_exactly_bounded_control(byte in any::<u8>()) {
                    let (owned, path, expected) = super::super::super::tests::bounded_control_fixture(8 * 1024 * 1024, byte);
                    let mut budget = super::super::super::TargetBudget::new(owned.path(), 2 * 1024 * 1024 * 1024);

                    let result = budget.read_control(&path);

                    assert_eq!(result.expect("exact read ceiling"), expected);
                    assert_eq!(budget.controls, 0);
                    assert_eq!(fs::read(&path).expect("donor preserved"), expected);
                }

                #[test]
                fn refuses_each_control_one_byte_over_the_read_ceiling(byte in any::<u8>()) {
                    let (owned, path, expected) = super::super::super::tests::bounded_control_fixture(8 * 1024 * 1024 + 1, byte);
                    let mut budget = super::super::super::TargetBudget::new(owned.path(), 2 * 1024 * 1024 * 1024);

                    let result = budget.read_control(&path);

                    let error = result.expect_err("per-file read ceiling");
                    assert_eq!(error.kind(), ErrorKind::InvalidData);
                    assert_eq!(error.to_string(), "control exceeds read bound");
                    assert_eq!(budget.controls, 8 * 1024 * 1024);
                    assert_eq!(fs::read(&path).expect("donor preserved"), expected);
                }
            }
        }
    }
}
