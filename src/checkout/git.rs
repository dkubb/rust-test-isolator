//! Git selection and byte-exact working-source snapshots.
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Seek as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::str;

use super::{
    Change, CheckoutError, CheckoutFailure, DiffContent, GitBlobId, GitTreeId, InputPaths,
    git_command as git,
};

/// Regular Git file permission mode (`100644` vs `100755`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GitFileMode {
    /// Executable regular file (`100755`).
    Executable,
    /// Non-executable regular file (`100644`).
    Regular,
}

impl GitFileMode {
    /// Format as a Git tree entry mode string (`"100644"` or `"100755"`).
    const fn as_git_mode(self) -> &'static str {
        match self {
            Self::Executable => "100755",
            Self::Regular => "100644",
        }
    }

    /// Classify a Unix permission bitmask into its Git regular file mode.
    const fn from_unix_mode(mode: u32) -> Self {
        if mode & 0o111 != 0 {
            Self::Executable
        } else {
            Self::Regular
        }
    }
}

/// A Git tree entry admitted during capture or read from a tree snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
enum TreeEntry {
    /// Ordinary executable (`100755`) or non-executable (`100644`) file blob.
    Regular(GitFileMode, GitBlobId),
    /// Symbolic link entry (`120000`) whose blob holds the raw link target bytes.
    Symlink(GitBlobId),
    /// Directory (`040000`), submodule (`160000`), or other non-blob Git entry.
    Unsupported,
}

/// Long-lived `git cat-file --batch` reader closed automatically on drop.
#[derive(Debug)]
struct BatchReader {
    /// Running `git cat-file --batch` process.
    child: Child,
    /// Stdin pipe dropped first so Git sees EOF before `wait`.
    stdin: Option<ChildStdin>,
    /// Buffered stdout pipe closed before `wait` so unread output cannot deadlock drop.
    stdout: Option<BufReader<ChildStdout>>,
}

impl BatchReader {
    /// Start a single `git cat-file --batch` process for this repository.
    fn spawn(root: &Path) -> Result<Self, CheckoutError> {
        let child = git(root)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        Self::from_child(child)
    }

    /// Take the stdio pipes of a spawned `git cat-file --batch` child, killing and reaping it if a pipe is missing.
    fn from_child(mut child: Child) -> Result<Self, CheckoutError> {
        let Some(stdin) = child.stdin.take() else {
            let _killed = child.kill();
            let _reaped = child.wait();
            return Err(CheckoutError::BatchStdinMissing);
        };
        let Some(stdout) = child.stdout.take() else {
            drop(stdin);
            let _killed = child.kill();
            let _reaped = child.wait();
            return Err(CheckoutError::BatchStdoutMissing);
        };
        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout: Some(BufReader::new(stdout)),
        })
    }

    /// Fetch the exact raw bytes of one Git blob object ID.
    fn read_blob(&mut self, hash: &GitBlobId) -> Result<Vec<u8>, CheckoutError> {
        let input = self
            .stdin
            .as_mut()
            .ok_or(CheckoutError::BatchReaderClosed)?;
        let output = self
            .stdout
            .as_mut()
            .ok_or(CheckoutError::BatchReaderClosed)?;
        writeln!(input, "{hash}")?;
        input.flush()?;
        let mut header = String::new();
        let read = output.read_line(&mut header)?;
        if read == 0 {
            return Err(CheckoutError::UnexpectedBlobEof { hash: hash.clone() });
        }
        let parts: Vec<_> = header.split_whitespace().collect();
        let size = match parts.as_slice() {
            [_, "blob", length] => length.parse::<usize>()?,
            _ => {
                return Err(CheckoutError::GitBlobHeader {
                    hash: hash.clone(),
                    header,
                });
            }
        };
        let mut bytes = vec![0; size];
        output.read_exact(&mut bytes)?;
        let mut terminator = [0; 1];
        output.read_exact(&mut terminator)?;
        if terminator != *b"\n" {
            return Err(CheckoutError::GitBlobUnterminated { hash: hash.clone() });
        }
        Ok(bytes)
    }
}

impl Drop for BatchReader {
    fn drop(&mut self) {
        drop(self.stdin.take());
        drop(self.stdout.take());
        drop(self.child.wait());
    }
}

/// Memoized Git blob reader sharing one `git cat-file --batch` process per checkout.
#[derive(Debug, Default)]
pub(super) struct BlobStore {
    /// Cached raw blob bytes keyed by object ID.
    blobs: RefCell<HashMap<GitBlobId, Vec<u8>>>,
    /// Lazily spawned batch reader, closed before supervised runs and on drop.
    batch: RefCell<Option<BatchReader>>,
}

impl BlobStore {
    /// Read one Git blob object ID, caching its bytes for repeated lookups.
    fn read(&self, root: &Path, hash: &GitBlobId) -> Result<Vec<u8>, CheckoutError> {
        if let Some(cached) = self.blobs.borrow().get(hash) {
            return Ok(cached.clone());
        }
        let mut batch = self.batch.borrow_mut();
        if batch.is_none() {
            *batch = Some(BatchReader::spawn(root)?);
        }
        let bytes = batch
            .as_mut()
            .ok_or(CheckoutError::BatchReaderMissing)?
            .read_blob(hash)?;
        drop(batch);
        self.blobs.borrow_mut().insert(hash.clone(), bytes.clone());
        Ok(bytes)
    }

    /// Terminate any open `git cat-file --batch` child before supervised mutation runs.
    pub(super) fn close(&self) {
        drop(self.batch.borrow_mut().take());
    }
}

/// Lazily indexed Git tree snapshot built from a single `git ls-tree -r -t -z`.
#[derive(Debug)]
pub(super) struct TreeCache<'checkout> {
    /// Repository root containing the tree object.
    root: &'checkout Path,
    /// Commit or tree object ID indexed by this snapshot.
    oid: String,
    /// Complete map of literal paths in this tree to their Git entries.
    entries: OnceCell<HashMap<PathBuf, TreeEntry>>,
}

impl<'checkout> TreeCache<'checkout> {
    /// Bind a lazy snapshot to one immutable commit or tree object ID.
    pub(super) const fn new(root: &'checkout Path, oid: String) -> Self {
        Self {
            root,
            oid,
            entries: OnceCell::new(),
        }
    }

    /// Return the immutable Git commit or tree object ID backing this snapshot.
    pub(super) fn oid(&self) -> &str {
        &self.oid
    }

    /// Index the tree once and return all entries.
    fn entries(&self) -> Result<&HashMap<PathBuf, TreeEntry>, CheckoutError> {
        if let Some(cached) = self.entries.get() {
            return Ok(cached);
        }
        let listing = output(git(self.root).args(["ls-tree", "-r", "-t", "-z", &self.oid]))?;
        let mut map = HashMap::new();
        for record in listing.split(|byte| *byte == 0) {
            if record.is_empty() {
                continue;
            }
            let (path, parsed) = parse_tree_record(record)?;
            map.insert(path, parsed);
        }
        drop(self.entries.set(map));
        self.entries.get().ok_or(CheckoutError::TreeCacheInitFailed)
    }

    /// Look up one validated repository-relative regular file's bytes.
    pub(super) fn blob(
        &self,
        store: &BlobStore,
        path: &Path,
    ) -> Result<Option<Vec<u8>>, CheckoutError> {
        validate_relative_path(path)?;
        match self.entries()?.get(path) {
            None => Ok(None),
            Some(TreeEntry::Regular(_, hash)) => Ok(Some(store.read(self.root, hash)?)),
            Some(TreeEntry::Symlink(_) | TreeEntry::Unsupported) => {
                Err(CheckoutError::UnsupportedGitObject {
                    oid: self.oid.clone(),
                    path: path.to_path_buf(),
                })
            }
        }
    }

    /// Confirm an on-disk regular file matches the exact mode and bytes recorded in this tree,
    /// returning its verified Git blob object ID when it matches.
    pub(super) fn regular_input_blob(
        &self,
        store: &BlobStore,
        path: &Path,
        checked_dirs: &mut HashSet<PathBuf>,
    ) -> Result<Option<GitBlobId>, CheckoutError> {
        let Some(TreeEntry::Regular(mode, hash)) = self.entries()?.get(path) else {
            return Ok(None);
        };
        let file = self.root.join(path);
        let metadata = fs::symlink_metadata(&file)?;
        if !metadata.is_file()
            || !parent_is_canonical(self.root, path, checked_dirs)?
            || *mode != GitFileMode::from_unix_mode(metadata.permissions().mode())
        {
            return Ok(None);
        }
        if fs::read(&file)? == store.read(self.root, hash)? {
            Ok(Some(hash.clone()))
        } else {
            Ok(None)
        }
    }
    /// Confirm an on-disk symlink matches the exact link target recorded in this Git tree.
    pub(super) fn symlink_input_matches(
        &self,
        store: &BlobStore,
        path: &Path,
    ) -> Result<bool, CheckoutError> {
        let Some(TreeEntry::Symlink(hash)) = self.entries()?.get(path) else {
            return Ok(false);
        };
        let file = self.root.join(path);
        let metadata = fs::symlink_metadata(&file)?;
        if !metadata.file_type().is_symlink() {
            return Ok(false);
        }
        let target = fs::read_link(&file)?;
        Ok(target.as_os_str().as_encoded_bytes() == store.read(self.root, hash)?.as_slice())
    }
}

/// Compute the Git blob hash of an arbitrary regular file without writing to the object database.
pub(super) fn hash_object(root: &Path, file: &Path) -> Result<GitBlobId, CheckoutError> {
    let raw = output(git(root).args(["hash-object", "--"]).arg(file))?;
    let oid = str::from_utf8(&raw)?.trim().to_owned();
    if oid.is_empty() {
        return Err(CheckoutError::GitHashEmpty {
            path: file.to_path_buf(),
        });
    }
    Ok(GitBlobId::try_new(oid)?)
}

/// Compute Git blob hashes for a slice of regular files in a single `git hash-object --stdin-paths`
/// invocation when paths are plain single-line UTF-8, falling back per file otherwise.
///
/// Writes paths on a scoped worker thread while draining stdout/stderr concurrently so large
/// file lists (thousands of `$OUT_DIR` files) never deadlock on OS pipe buffers.
pub(super) fn hash_objects_batch(
    root: &Path,
    files: &[PathBuf],
) -> Result<Vec<GitBlobId>, CheckoutError> {
    use std::io::Write as _;
    use std::process::Stdio;
    use std::thread;

    if files.is_empty() {
        return Ok(Vec::new());
    }
    let plain_paths: Option<Vec<&str>> = files
        .iter()
        .map(|path| {
            path.to_str().filter(|text| {
                !text.contains('\n')
                    && !text.contains('\r')
                    && !text.contains('"')
                    && !text.contains('\\')
            })
        })
        .collect();
    let Some(lines) = plain_paths else {
        return files.iter().map(|file| hash_object(root, file)).collect();
    };
    let mut child = git(root)
        .args(["hash-object", "--stdin-paths"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take();
    let (write_result, output_result) = thread::scope(|scope| {
        let writer = scope.spawn(move || -> Result<(), CheckoutError> {
            if let Some(mut handle) = stdin {
                for line in &lines {
                    writeln!(handle, "{line}")?;
                }
            }
            Ok(())
        });
        let collected = child.wait_with_output().map_err(CheckoutError::Io);
        let written = writer
            .join()
            .unwrap_or(Err(CheckoutError::GitHashBatchWriterPanicked));
        (written, collected)
    });
    let result = output_result?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
        return Err(CheckoutError::GitHashBatchFailed { stderr });
    }
    write_result?;
    let text = str::from_utf8(&result.stdout)?;
    let raw_oids: Vec<&str> = text.lines().map(str::trim).collect();
    if raw_oids.len() != files.len() || raw_oids.iter().any(|row| row.is_empty()) {
        return Err(CheckoutError::GitHashBatchCountMismatch {
            files: files.len(),
            hashes: raw_oids.len(),
        });
    }
    raw_oids
        .into_iter()
        .map(|row| GitBlobId::try_new(row.to_owned()).map_err(CheckoutError::from))
        .collect()
}

/// Lifetime-free tree index owned by a live `Checkout` for repeated working-tree lookups.
#[derive(Debug, Default)]
pub(super) struct WorkingCache {
    /// Complete map of literal paths in the captured working tree.
    entries: OnceCell<HashMap<PathBuf, TreeEntry>>,
}

impl WorkingCache {
    /// Look up one validated repository-relative regular file's blob ID and bytes.
    pub(super) fn identified_blob(
        &self,
        root: &Path,
        oid: &GitTreeId,
        store: &BlobStore,
        path: &Path,
    ) -> Result<Option<(GitBlobId, Vec<u8>)>, CheckoutError> {
        validate_relative_path(path)?;
        let entries = if let Some(cached) = self.entries.get() {
            cached
        } else {
            let listing = output(git(root).args(["ls-tree", "-r", "-t", "-z", oid.as_inner()]))?;
            let mut map = HashMap::new();
            for record in listing.split(|byte| *byte == 0) {
                if record.is_empty() {
                    continue;
                }
                let (entry_path, parsed) = parse_tree_record(record)?;
                map.insert(entry_path, parsed);
            }
            drop(self.entries.set(map));
            self.entries
                .get()
                .ok_or(CheckoutError::WorkingCacheInitFailed)?
        };
        let hash = match entries.get(path) {
            None => return Ok(None),
            Some(TreeEntry::Regular(_, hash)) => hash,
            Some(TreeEntry::Symlink(_) | TreeEntry::Unsupported) => {
                return Err(CheckoutError::UnsupportedGitObject {
                    oid: oid.to_string(),
                    path: path.to_path_buf(),
                });
            }
        };
        Ok(Some((hash.clone(), store.read(root, hash)?)))
    }
}

/// Validate a repository-relative path with no parent, root, prefix, or trailing slash.
fn validate_relative_path(path: &Path) -> Result<(), CheckoutError> {
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(CheckoutError::ExpectedRelativeFile {
            path: path.to_path_buf(),
        });
    }
    if path.as_os_str().as_bytes().ends_with(b"/") {
        return Err(CheckoutError::DifferentGitPath {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

/// Parse one NUL-terminated `git ls-tree -z` record into its literal path and entry kind.
fn parse_tree_record(record: &[u8]) -> Result<(PathBuf, TreeEntry), CheckoutError> {
    let tab = record
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or(CheckoutError::GitTreePathMissing)?;
    let (header, rest) = record.split_at(tab);
    let name = rest.get(1..).ok_or(CheckoutError::GitTreePathMissing)?;
    let fields: Vec<_> = str::from_utf8(header)?.split_whitespace().collect();
    let entry = match fields.as_slice() {
        ["100644", "blob", hash] => TreeEntry::Regular(
            GitFileMode::Regular,
            GitBlobId::try_new((*hash).to_owned())?,
        ),
        ["100755", "blob", hash] => TreeEntry::Regular(
            GitFileMode::Executable,
            GitBlobId::try_new((*hash).to_owned())?,
        ),
        ["120000", "blob", hash] => TreeEntry::Symlink(GitBlobId::try_new((*hash).to_owned())?),
        _ => TreeEntry::Unsupported,
    };
    Ok((PathBuf::from(OsStr::from_bytes(name)), entry))
}

/// Confirm that every parent directory of `path` inside `root` is a canonical real directory.
fn parent_is_canonical(
    root: &Path,
    path: &Path,
    checked_dirs: &mut HashSet<PathBuf>,
) -> Result<bool, CheckoutError> {
    let Some(parent) = path.parent() else {
        return Ok(true);
    };
    if parent.as_os_str().is_empty() || checked_dirs.contains(parent) {
        return Ok(true);
    }
    let full_parent = root.join(parent);
    if full_parent.canonicalize()? != full_parent {
        return Ok(false);
    }
    checked_dirs.insert(parent.to_owned());
    Ok(true)
}

/// Collect binary stdout only after Git reports success.
fn output(command: &mut Command) -> Result<Vec<u8>, CheckoutError> {
    let result = command.output()?;
    if result.status.success() {
        Ok(result.stdout)
    } else {
        Err(CheckoutError::GitCommandFailed {
            command: format!("{command:?}"),
            stderr: String::from_utf8_lossy(&result.stderr).trim().to_owned(),
        })
    }
}

/// Read one UTF-8 response, removing its trailing line terminator.
fn text(command: &mut Command) -> Result<String, CheckoutError> {
    let mut value = String::from_utf8(output(command)?)?;
    if value.ends_with('\n') {
        value.pop();
    }
    Ok(value)
}

/// Discover nested Cargo package target directories (`<pkg>/target`) from tracked or untracked manifests.
pub(super) fn nested_target_dirs(root: &Path) -> Result<BTreeSet<PathBuf>, CheckoutError> {
    let listed = output(git(root).args([
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
        "--",
        ":(glob)**/Cargo.toml",
    ]))?;
    let mut dirs = BTreeSet::new();
    for manifest in paths(&listed) {
        if let Some(parent) = manifest.parent().filter(|dir| !dir.as_os_str().is_empty())
            && !parent.starts_with("target")
        {
            dirs.insert(parent.join("target"));
        }
    }
    Ok(dirs)
}

/// Preserve the native bytes of the reported Git working-directory path.
pub(super) fn root(from: &Path) -> Result<PathBuf, CheckoutError> {
    let mut bytes = output(git(from).args(["rev-parse", "--show-toplevel"]))?;
    if bytes.ends_with(b"\n") {
        bytes.pop();
    }
    Ok(fs::canonicalize(PathBuf::from(OsString::from_vec(bytes)))?)
}

/// Decode zero-terminated Git paths, including tabs and newlines.
fn paths(bytes: &[u8]) -> Vec<&Path> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| Path::new(OsStr::from_bytes(part)))
        .collect()
}

/// Supply binary Git input through an anonymous file without pipe backpressure.
fn stdin(command: &mut Command, contents: &[u8]) -> Result<(), CheckoutError> {
    let mut input = tempfile::tempfile()?;
    input.write_all(contents)?;
    input.rewind()?;
    command.stdin(Stdio::from(input));
    Ok(())
}

/// Hash raw working bytes and build a tree without changing the user index.
pub(super) fn capture(
    inputs: &InputPaths,
    mut observed: impl FnMut(&Path, &fs::Metadata),
) -> Result<GitTreeId, CheckoutError> {
    let root = &inputs.root;
    let index_dir = tempfile::tempdir()?;
    let index = index_dir.path().join("index");
    let indexed = || {
        let mut command = git(root);
        command.env("GIT_INDEX_FILE", &index);
        command
    };
    output(indexed().args(["read-tree", "--empty"]))?;
    let tracked = output(git(root).args([
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
        "--",
    ]))?;
    let mut files = Vec::new();
    let mut symlinks = Vec::new();
    let mut checked_dirs = HashSet::new();
    // Tracked seed paths can also appear explicitly below. Each index entry is unique.
    let candidates: BTreeSet<_> = paths(&tracked)
        .into_iter()
        .chain(inputs.seeds.iter().map(PathBuf::as_path))
        .collect();
    for path in candidates {
        if inputs.optional(path) && !inputs.seeds.contains(path) {
            continue;
        }
        let full = root.join(path);
        let metadata = match fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(CheckoutError::Io(err)),
        };
        if !parent_is_canonical(root, path, &mut checked_dirs)? {
            return Err(CheckoutError::UnsupportedSourcePath {
                path: path.to_path_buf(),
            });
        }
        if metadata.file_type().is_symlink() {
            if inputs.seeds.contains(path) {
                return Err(CheckoutError::UnsupportedSourcePath {
                    path: path.to_path_buf(),
                });
            }
            let target = fs::read_link(&full)?;
            observed(path, &metadata);
            symlinks.push((path, target.into_os_string().into_vec()));
            continue;
        }
        if !metadata.is_file() {
            return Err(CheckoutError::UnsupportedSourcePath {
                path: path.to_path_buf(),
            });
        }
        observed(path, &metadata);
        let mode = GitFileMode::from_unix_mode(metadata.permissions().mode()).as_git_mode();
        files.push((path, mode));
    }
    let mut entries = Vec::new();
    for chunk in files.chunks(512) {
        let digest_output = text(
            git(root)
                .args(["hash-object", "-w", "--no-filters", "--"])
                .args(chunk.iter().map(|(path, _)| *path)),
        )?;
        let hashes: Vec<_> = digest_output.lines().collect();
        if hashes.len() != chunk.len() {
            return Err(CheckoutError::GitHashInventoryIncomplete);
        }
        for ((path, mode), hash) in chunk.iter().zip(hashes) {
            write!(entries, "{mode} {hash}\t")?;
            entries.extend(path.as_os_str().as_bytes());
            entries.push(0);
        }
    }
    for (path, target_bytes) in symlinks {
        let mut command = git(root);
        command.args(["hash-object", "-w", "--stdin"]);
        stdin(&mut command, &target_bytes)?;
        let hash = text(&mut command)?;
        write!(entries, "120000 {hash}\t")?;
        entries.extend(path.as_os_str().as_bytes());
        entries.push(0);
    }
    let mut update = indexed();
    update.args(["update-index", "-z", "--index-info"]);
    stdin(&mut update, &entries)?;
    output(&mut update)?;
    Ok(GitTreeId::try_new(text(indexed().arg("write-tree"))?)?)
}

/// Resolve a revision to a verified commit object ID.
fn commit(root: &Path, reference: &str) -> Result<String, CheckoutError> {
    text(git(root).args([
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{reference}^{{commit}}"),
    ]))
}

/// Create the empty tree for a root commit or unborn branch.
fn empty_tree(root: &Path) -> Result<String, CheckoutError> {
    text(git(root).args(["mktree"]).stdin(Stdio::null()))
}

/// Choose comparison endpoints and reject ambiguous merge or shallow history.
fn sides(
    root: &Path,
    tree: &str,
    selector: Option<&str>,
) -> Result<(String, String), CheckoutError> {
    match selector {
        None => {
            let base = match commit(root, "HEAD") {
                Ok(head) => head,
                Err(err) => {
                    // An unborn symbolic branch has no commit yet.
                    let reference = text(git(root).args(["symbolic-ref", "-q", "HEAD"]))?;
                    let check = git(root)
                        .args(["show-ref", "--verify", "--quiet", &reference])
                        .status()?;
                    if check.code() != Some(1) {
                        return Err(err);
                    }
                    empty_tree(root)?
                }
            };
            Ok((base, tree.to_owned()))
        }
        Some(range) if range.contains("..") => {
            let Some((left, right)) = range.split_once("..") else {
                return Err(CheckoutError::ComparisonRangeInvalid);
            };
            if left.is_empty() || right.starts_with('.') || right.contains("..") {
                return Err(CheckoutError::ComparisonRangeInvalid);
            }
            let after = if right.is_empty() {
                tree.to_owned()
            } else {
                commit(root, right)?
            };
            Ok((commit(root, left)?, after))
        }
        Some(reference) => {
            let id = commit(root, reference)?;
            let history = text(git(root).args(["rev-list", "--parents", "-n", "1", &id]))?;
            let parents: Vec<_> = history.split_whitespace().skip(1).collect();
            let parent = match parents.as_slice() {
                [] => {
                    let raw = output(git(root).args(["cat-file", "commit", &id]))?;
                    if raw
                        .split(|byte| *byte == b'\n')
                        .take_while(|line| !line.is_empty())
                        .any(|line| line.starts_with(b"parent "))
                    {
                        return Err(CheckoutError::ShallowParentMissing {
                            reference: reference.to_owned(),
                        });
                    }
                    empty_tree(root)?
                }
                [one] => (*one).to_owned(),
                _ => {
                    return Err(CheckoutError::MergeCommitRequiresRange {
                        reference: reference.to_owned(),
                    });
                }
            };
            Ok((parent, id))
        }
    }
}

/// Read the Git mode and object ID for a literal tree path.
fn entry(root: &Path, oid: &str, path: &Path) -> Result<Option<TreeEntry>, CheckoutError> {
    let listing = output(
        git(root)
            .arg("--literal-pathspecs")
            .args(["ls-tree", "-z", oid, "--"])
            .arg(path),
    )?;
    if listing.is_empty() {
        return Ok(None);
    }
    // A path ending in '/' asks ls-tree to list the children, even with
    // literal pathspecs. Only the exact requested file may supply its bytes.
    let record = listing
        .strip_suffix(&[0])
        .ok_or(CheckoutError::GitTreeEntryUnterminated)?;
    let (found, parsed) = parse_tree_record(record)?;
    if found != path {
        return Err(CheckoutError::DifferentGitPath {
            path: path.to_path_buf(),
        });
    }
    match parsed {
        TreeEntry::Regular(_, _) | TreeEntry::Symlink(_) => Ok(Some(parsed)),
        TreeEntry::Unsupported => Err(CheckoutError::UnsupportedGitObject {
            oid: oid.to_owned(),
            path: path.to_path_buf(),
        }),
    }
}

/// Read the exact source bytes of a regular file recorded in a Git tree.
pub(super) fn blob(
    root: &Path,
    oid: &GitTreeId,
    path: &Path,
) -> Result<Option<Vec<u8>>, CheckoutError> {
    Ok(identified_blob(root, oid, path)?.map(|(_, bytes)| bytes))
}

/// Read a source's exact Git identity and its unfiltered contents together.
pub(super) fn identified_blob(
    root: &Path,
    oid: &GitTreeId,
    path: &Path,
) -> Result<Option<(GitBlobId, Vec<u8>)>, CheckoutError> {
    validate_relative_path(path)?;
    match entry(root, oid.as_inner(), path)? {
        None => Ok(None),
        Some(TreeEntry::Regular(_, hash)) => {
            let bytes = output(git(root).args(["cat-file", "blob", hash.as_inner()]))?;
            Ok(Some((hash, bytes)))
        }
        Some(TreeEntry::Symlink(_) | TreeEntry::Unsupported) => {
            Err(CheckoutError::UnsupportedGitObject {
                oid: oid.to_string(),
                path: path.to_path_buf(),
            })
        }
    }
}

/// Determine whether an ambiguous metadata event left the captured file or symlink intact.
pub(super) fn same_input(
    root: &Path,
    tree: &GitTreeId,
    path: &Path,
    expected: Option<&[u8]>,
) -> Result<bool, CheckoutError> {
    let Some(recorded) = entry(root, tree.as_inner(), path)? else {
        return Ok(false);
    };
    let file = root.join(path);
    let metadata = fs::symlink_metadata(&file)?;
    let mut checked_dirs = HashSet::new();
    if !parent_is_canonical(root, path, &mut checked_dirs)? {
        return Ok(false);
    }
    match recorded {
        TreeEntry::Regular(mode, hash) => {
            if !metadata.is_file()
                || mode != GitFileMode::from_unix_mode(metadata.permissions().mode())
            {
                return Ok(false);
            }
            let bytes = fs::read(&file)?;
            match expected {
                Some(mutated) => Ok(bytes == mutated),
                None => Ok(bytes == output(git(root).args(["cat-file", "blob", hash.as_inner()]))?),
            }
        }
        TreeEntry::Symlink(hash) => {
            if expected.is_some() || !metadata.file_type().is_symlink() {
                return Ok(false);
            }
            let target = fs::read_link(&file)?.into_os_string().into_vec();
            Ok(target == output(git(root).args(["cat-file", "blob", hash.as_inner()]))?)
        }
        TreeEntry::Unsupported => Ok(false),
    }
}

/// Decode a Git diff entry's endpoint bytes into a non-empty [`DiffContent`].
pub(super) fn decode_diff_content(
    path: &Path,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
) -> Result<DiffContent, CheckoutError> {
    DiffContent::try_new(before, after).ok_or_else(|| CheckoutError::EmptyDiffEntry {
        path: path.to_owned(),
    })
}

/// Return committed and actual working bytes separately for each selected path.
pub(super) fn compare<'checkout>(
    inputs: &'checkout InputPaths,
    tree: &'checkout GitTreeId,
    blobs: &'checkout BlobStore,
    selector: Option<&str>,
) -> Result<super::Comparison<'checkout>, CheckoutError> {
    let root = &inputs.root;
    let tree_str = tree.as_inner().as_str();
    let (before, after) = sides(root, tree_str, selector)?;
    let before_tree = TreeCache::new(root, before.clone());
    let after_tree = TreeCache::new(root, after.clone());
    let working_tree = (tree_str != after).then(|| TreeCache::new(root, tree_str.to_owned()));
    let names = output(git(root).args([
        "diff",
        "--no-ext-diff",
        "--no-renames",
        "--name-only",
        "-z",
        &before,
        &after,
        "--",
    ]))?;
    let mut changes = Vec::new();
    for path in paths(&names) {
        if inputs.optional(path) {
            continue;
        }
        let after_source = after_tree.blob(blobs, path)?;
        let working = match &working_tree {
            None => after_source.clone(),
            Some(working_cache) => working_cache.blob(blobs, path)?,
        };
        let before_source = before_tree.blob(blobs, path)?;
        let content = decode_diff_content(path, before_source, after_source)?;
        changes.push(Change {
            path: path.to_owned(),
            content,
            working,
        });
    }
    if changes.is_empty() {
        return Err(CheckoutError::EmptyDiff {
            after,
            before,
            selection: selector.unwrap_or("HEAD versus working source").to_owned(),
        });
    }
    Ok(super::Comparison {
        before_tree,
        after_tree,
        working_tree,
        blobs,
        changes,
    })
}

/// Allow a newly persisted proptest counterexample while retaining every initial seed.
pub(super) fn validate_outputs(
    inputs: &InputPaths,
    before: &GitTreeId,
    after: &GitTreeId,
) -> Result<(), CheckoutFailure> {
    let incomplete = |err: CheckoutError| CheckoutFailure::Incomplete(err.to_string());
    let names = output(git(&inputs.root).args([
        "diff",
        "--no-ext-diff",
        "--no-renames",
        "--name-only",
        "-z",
        before.as_inner(),
        after.as_inner(),
        "--",
    ]))
    .map_err(incomplete)?;
    for path in paths(&names) {
        if !inputs.seeds.contains(path) {
            return Err(CheckoutFailure::Superseded(format!(
                "superseded: {} differs between {before} and {after}",
                path.display()
            )));
        }
        let retained = match (
            entry(&inputs.root, before.as_inner(), path).map_err(incomplete)?,
            entry(&inputs.root, after.as_inner(), path).map_err(incomplete)?,
        ) {
            (None, Some(TreeEntry::Regular(GitFileMode::Executable, _))) => {
                return Err(CheckoutFailure::Superseded(format!(
                    "superseded: new regression seed is executable at {}",
                    path.display()
                )));
            }
            (None, Some(TreeEntry::Regular(GitFileMode::Regular, _))) => true,
            (
                Some(TreeEntry::Regular(before_mode, original)),
                Some(TreeEntry::Regular(after_mode, persisted)),
            ) => {
                if before_mode != after_mode {
                    return Err(CheckoutFailure::Superseded(format!(
                        "superseded: executable mode of regression seeds changed at {}",
                        path.display()
                    )));
                }
                let contents = |oid: &GitBlobId| {
                    output(git(&inputs.root).args(["cat-file", "blob", oid.as_inner()]))
                        .map_err(incomplete)
                };
                contents(&persisted)?.starts_with(&contents(&original)?)
            }
            _ => false,
        };
        if !retained {
            return Err(CheckoutFailure::Superseded(format!(
                "superseded: previously recorded regression seeds were removed from {}",
                path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "identify unexpected fixture setup and Git outcomes"
    )]
    use super::super::CheckoutError;
    use super::super::test_support::{Fixture, git};
    use super::{
        BlobStore, GitTreeId, blob, capture, compare, hash_objects_batch, root, same_input,
        validate_outputs,
    };
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::{Path, PathBuf};

    /// Report whether a `git cat-file --batch` reader process is currently open on `store`.
    pub(in crate::checkout) fn has_open_reader(store: &BlobStore) -> bool {
        store.batch.borrow().is_some()
    }

    /// Subprocess probe invoked via `--exact --ignored` by truncated `hash_objects_batch` tests.
    #[test]
    #[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
    fn assert_count_mismatch_from_truncated_git() {
        use std::env;
        let root = PathBuf::from(env::var_os("RTI_TEST_HASH_ROOT").expect("hash root"));
        let first_path = root.join(env::var_os("RTI_TEST_HASH_A").expect("hash a"));
        let second_path = root.join(env::var_os("RTI_TEST_HASH_B").expect("hash b"));
        let err = hash_objects_batch(&root, &[first_path, second_path])
            .expect_err("truncated git stdout must report count mismatch");
        assert!(matches!(
            err,
            CheckoutError::GitHashBatchCountMismatch {
                files: 2,
                hashes: 1,
            }
        ));
    }

    /// Subprocess probe invoked via `--exact --ignored` by blank-row `hash_objects_batch` tests.
    #[test]
    #[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
    fn assert_count_mismatch_from_blank_row_git() {
        use std::env;
        let root = PathBuf::from(env::var_os("RTI_TEST_HASH_ROOT").expect("hash root"));
        let first_path = root.join(env::var_os("RTI_TEST_HASH_A").expect("hash a"));
        let second_path = root.join(env::var_os("RTI_TEST_HASH_B").expect("hash b"));
        let err = hash_objects_batch(&root, &[first_path, second_path])
            .expect_err("blank row in equal-length git stdout must report count mismatch");
        assert!(matches!(
            err,
            CheckoutError::GitHashBatchCountMismatch {
                files: 2,
                hashes: 2,
            }
        ));
    }

    /// Subprocess probe invoked via `--exact --ignored` by invalid-UTF-8 `hash_objects_batch` tests.
    #[test]
    #[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
    fn assert_invalid_utf8_from_batch_git() {
        use std::env;
        let root = PathBuf::from(env::var_os("RTI_TEST_HASH_ROOT").expect("hash root"));
        let first_path = root.join(env::var_os("RTI_TEST_HASH_A").expect("hash a"));
        let second_path = root.join(env::var_os("RTI_TEST_HASH_B").expect("hash b"));
        let err = hash_objects_batch(&root, &[first_path, second_path])
            .expect_err("invalid utf-8 git stdout must fail");
        assert!(matches!(err, CheckoutError::Utf8(_)));
    }

    /// Subprocess probe invoked via `--exact --ignored` by malformed-OID `hash_objects_batch` tests.
    #[test]
    #[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
    fn assert_malformed_oid_from_batch_git() {
        use std::env;
        let root = PathBuf::from(env::var_os("RTI_TEST_HASH_ROOT").expect("hash root"));
        let first_path = root.join(env::var_os("RTI_TEST_HASH_A").expect("hash a"));
        let second_path = root.join(env::var_os("RTI_TEST_HASH_B").expect("hash b"));
        let err = hash_objects_batch(&root, &[first_path, second_path])
            .expect_err("malformed oid git stdout must fail");
        assert!(matches!(err, CheckoutError::GitBlobId(_)));
    }

    /// Subprocess probe invoked via `--exact --ignored` by missing-`git` `hash_objects_batch` tests.
    #[test]
    #[ignore = "subprocess helper invoked explicitly via --exact --ignored"]
    fn assert_spawn_failure_when_git_missing() {
        use std::env;
        use std::io::ErrorKind;
        let root = PathBuf::from(env::var_os("RTI_TEST_HASH_ROOT").expect("hash root"));
        let first_path = root.join(env::var_os("RTI_TEST_HASH_A").expect("hash a"));
        let err = hash_objects_batch(&root, &[first_path])
            .expect_err("missing git executable must fail spawn with io NotFound");
        assert!(matches!(
            err,
            CheckoutError::Io(io_err) if io_err.kind() == ErrorKind::NotFound
        ));
    }

    /// Root discovery honors the supplied directory, keeping literal path bytes.
    pub(super) fn roots(name: &str) {
        let fixture = Fixture::create();
        let nested = fixture.paths.root.join(name);
        fs::create_dir_all(&nested).expect("nested root");
        assert_eq!(
            root(&nested).expect("discover checkout"),
            fixture.paths.root
        );
        root(&nested.join("missing")).expect_err("unknown start directory");
    }

    /// Capture raw working contents and execute bits without touching the user's index.
    pub(super) fn snapshot(name: &str, bytes: &[u8]) {
        let fixture = Fixture::create();
        fixture.write(name, b"staged");
        fixture.commit();
        fixture.write(name, bytes);
        fixture.write("new file", b"working");
        let seeds = "proptest-regressions/lib.txt";
        fixture.write(seeds, b"replay");
        fixture.write("target/report", b"output");
        let staged = git(&fixture.paths.root, &["write-tree"]);
        let mut observed = Vec::new();
        let tree = capture(&fixture.paths, |path, _| observed.push(path.to_owned()))
            .expect("working capture");
        assert_eq!(git(&fixture.paths.root, &["write-tree"]), staged);
        assert_ne!(tree.as_inner(), &staged);
        assert!(observed.contains(&PathBuf::from(name)));
        assert_eq!(
            blob(&fixture.paths.root, &tree, Path::new(name))
                .expect("tracked bytes")
                .as_deref(),
            Some(bytes)
        );
        assert_eq!(
            blob(&fixture.paths.root, &tree, Path::new("new file"))
                .expect("untracked bytes")
                .as_deref(),
            Some(b"working".as_slice())
        );
        assert_eq!(
            blob(&fixture.paths.root, &tree, Path::new(seeds))
                .expect("seed bytes")
                .as_deref(),
            Some(b"replay".as_slice())
        );
        assert!(
            blob(&fixture.paths.root, &tree, Path::new("target/report"))
                .expect("target excluded")
                .is_none()
        );
        let path = fixture.paths.root.join(name);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("executable");
        let executable = capture(&fixture.paths, |_, _| ()).expect("capture mode");
        assert_ne!(executable, tree);
        assert!(
            git(
                &fixture.paths.root,
                &["ls-tree", tree.as_inner(), "--", name]
            )
            .starts_with("100644 blob ")
        );
        assert!(
            git(
                &fixture.paths.root,
                &["ls-tree", executable.as_inner(), "--", name]
            )
            .starts_with("100755 blob ")
        );
        fs::remove_file(&path).expect("remove tracked file");
        let removed = capture(&fixture.paths, |_, _| ()).expect("capture deletion");
        assert!(
            blob(&fixture.paths.root, &removed, Path::new(name))
                .expect("removed input")
                .is_none()
        );
        fixture.write("blocked/inside", b"regular nested file");
        git(&fixture.paths.root, &["add", "blocked/inside"]);
        fs::remove_dir_all(fixture.paths.root.join("blocked")).expect("remove nested tree");
        fixture.write("blocked", b"no longer a directory");
        capture(&fixture.paths, |_, _| ())
            .expect_err("an unreadable indexed path is distinct from a deletion");
        fs::remove_file(fixture.paths.root.join("blocked")).expect("remove blocking file");
        let nested = "submodule";
        fs::create_dir_all(fixture.paths.root.join(nested)).expect("nested checkout directory");
        let head = git(&fixture.paths.root, &["rev-parse", "HEAD"]);
        git(
            &fixture.paths.root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},{nested}"),
            ],
        );
        assert!(matches!(
            capture(&fixture.paths, |_, _| ()).expect_err("directories are unsupported inputs"),
            CheckoutError::UnsupportedSourcePath { path: found } if found == Path::new(nested)
        ));
        git(
            &fixture.paths.root,
            &["update-index", "--force-remove", "--", nested],
        );
        snapshot_symlinks(name);
    }

    /// Exercise tracked Git symlink capture, source-blob rejection, `same_input`, and symlinked parents.
    fn snapshot_symlinks(name: &str) {
        let fixture = Fixture::create();
        let path = fixture.paths.root.join(name);
        symlink("new file", &path).expect("tracked symlink");
        let with_link = capture(&fixture.paths, |_, _| ()).expect("capture symlink");
        assert!(
            git(
                &fixture.paths.root,
                &["ls-tree", with_link.as_inner(), "--", name]
            )
            .starts_with("120000 blob ")
        );
        fixture.commit();
        assert_eq!(
            with_link.as_inner(),
            &git(&fixture.paths.root, &["show", "-s", "--format=%T", "HEAD"])
        );
        assert!(matches!(
            blob(&fixture.paths.root, &with_link, Path::new(name))
                .expect_err("symlinks are not readable source files"),
            CheckoutError::UnsupportedGitObject { oid, path: found }
                if oid == with_link.as_inner().as_str() && found == Path::new(name)
        ));
        assert!(
            same_input(&fixture.paths.root, &with_link, Path::new(name), None)
                .expect("unchanged symlink")
        );
        assert!(
            !same_input(
                &fixture.paths.root,
                &with_link,
                Path::new(name),
                Some(b"new file")
            )
            .expect("symlink cannot be an active mutated file")
        );
        fs::remove_file(&path).expect("remove symlink");
        symlink("other target", &path).expect("retargeted symlink");
        assert!(
            !same_input(&fixture.paths.root, &with_link, Path::new(name), None)
                .expect("retargeted symlink")
        );
        fs::remove_file(&path).expect("remove retargeted symlink");
        fs::create_dir_all(fixture.paths.root.join("real_dir")).expect("real dir");
        fixture.write("real_dir/leaf", b"leaf");
        git(&fixture.paths.root, &["add", "real_dir/leaf"]);
        fs::rename(
            fixture.paths.root.join("real_dir"),
            fixture.paths.root.join("moved_dir"),
        )
        .expect("move dir");
        symlink("moved_dir", fixture.paths.root.join("real_dir")).expect("symlinked parent");
        assert!(matches!(
            capture(&fixture.paths, |_, _| ())
                .expect_err("reject file beneath symlinked parent directory"),
            CheckoutError::UnsupportedSourcePath { path: found }
                if found == Path::new("real_dir/leaf")
        ));
    }

    /// File lookup preserves content and rejects paths that name unsupported objects.
    pub(super) fn lookup(name: &str, bytes: &[u8]) {
        let fixture = Fixture::create();
        let path = format!("nested/{name}");
        fixture.write(&path, bytes);
        fixture.write("nested/another child", b"sibling");
        fixture.commit();
        let head = GitTreeId::try_new(git(&fixture.paths.root, &["rev-parse", "HEAD^{tree}"]))
            .expect("canonical HEAD tree ID");
        let missing_tree =
            GitTreeId::try_new("0".repeat(head.as_inner().len())).expect("canonical missing tree");
        for invalid in [
            Path::new(""),
            Path::new("../unrelated"),
            fixture.paths.root.as_path(),
        ] {
            assert!(matches!(
                blob(&fixture.paths.root, &head, invalid).expect_err("invalid source path"),
                CheckoutError::ExpectedRelativeFile { path: found } if found == invalid
            ));
        }
        let result = blob(&fixture.paths.root, &head, Path::new(&path)).expect("file in tree");
        assert_eq!(result.as_deref(), Some(bytes));
        assert_eq!(
            blob(&fixture.paths.root, &head, Path::new("absent")).expect("missing lookup"),
            None
        );
        assert!(matches!(
            blob(&fixture.paths.root, &head, Path::new("nested"))
                .expect_err("directory is not source"),
            CheckoutError::UnsupportedGitObject { oid, path: found }
                if oid == head.as_inner().as_str() && found == Path::new("nested")
        ));
        assert!(matches!(
            blob(&fixture.paths.root, &head, Path::new("nested/"))
                .expect_err("a directory cannot supply the contents of its first child"),
            CheckoutError::DifferentGitPath { path: found } if found == Path::new("nested/")
        ));
        let original = git(&fixture.paths.root, &["rev-parse", &format!("HEAD:{path}")]);
        let replacement = git(&fixture.paths.root, &["rev-parse", "HEAD:Cargo.toml"]);
        git(&fixture.paths.root, &["replace", &original, &replacement]);
        assert_eq!(
            blob(&fixture.paths.root, &head, Path::new(&path))
                .expect("unreplaced bytes")
                .as_deref(),
            Some(bytes)
        );
        blob(&fixture.paths.root, &missing_tree, Path::new(&path))
            .expect_err("invalid Git reference");
    }

    /// Compare bytes, executable permission, file kind, and the traversed path.
    pub(super) fn identical(name: &str, bytes: &[u8]) {
        let fixture = Fixture::create();
        let path = format!("nested/{name}");
        fixture.write(&path, bytes);
        fixture.commit();
        let root = &fixture.paths.root;
        let head =
            GitTreeId::try_new(git(root, &["rev-parse", "HEAD^{tree}"])).expect("HEAD tree ID");
        let check = || same_input(root, &head, Path::new(&path), None).expect("compare input");
        assert!(check());
        let mut different = bytes.to_vec();
        different.push(0xff);
        fixture.write(&path, &different);
        assert!(!check());
        assert!(
            same_input(root, &head, Path::new(&path), Some(&different)).expect("authorized mutant")
        );
        assert!(
            !same_input(root, &head, Path::new(&path), Some(bytes))
                .expect("different active bytes")
        );
        fixture.write(&path, bytes);
        assert!(!same_input(root, &head, Path::new("missing"), None).expect("missing input"));
        let file = root.join(&path);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755))
            .expect("change executable bit");
        assert!(!check());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))
            .expect("reset executable bit");
        assert!(check());
        fs::rename(root.join("nested"), root.join("other")).expect("rename directory");
        symlink("other", root.join("nested")).expect("alias directory");
        assert!(!check());
        fs::remove_file(root.join("nested")).expect("remove alias");
        fs::rename(root.join("other"), root.join("nested")).expect("restore directory");
        fs::remove_file(&file).expect("remove source");
        fs::create_dir_all(&file).expect("replace with directory");
        assert!(!check());
    }

    /// Compare an unborn tree, a root commit, a selected range, and the working checkout independently.
    pub(super) fn comparisons(name: &str, bytes: &[u8]) {
        let fixture = Fixture::create();
        let root = &fixture.paths.root;
        fixture.write(name, b"one");
        let original = capture(&fixture.paths, |_, _| ()).expect("capture unborn tree");
        let blobs = BlobStore::default();
        let change = |selector: Option<&str>| {
            compare(&fixture.paths, &original, &blobs, selector)
                .map(|comparison| comparison.changes)
        };
        assert!(
            change(None)
                .expect("unborn diff")
                .iter()
                .any(|entry| entry.path == Path::new(name) && entry.content.before().is_none())
        );
        fixture.commit();
        assert!(matches!(
            change(None).expect_err("empty checkout"),
            CheckoutError::EmptyDiff {
                after,
                before,
                selection,
            } if !after.is_empty() && !before.is_empty() && selection == "HEAD versus working source"
        ));
        assert!(
            change(Some("HEAD"))
                .expect("root commit")
                .iter()
                .any(|entry| entry.path == Path::new(name)
                    && entry.content.after() == Some(b"one".as_slice()))
        );
        fixture.write(name, b"two");
        fixture.commit();
        fixture.write(name, bytes);
        let working = capture(&fixture.paths, |_, _| ()).expect("dirty snapshot");
        assert!(blobs.batch.borrow().is_some());
        blobs.close();
        assert!(blobs.batch.borrow().is_none());
        let latest = compare(&fixture.paths, &working, &blobs, Some("HEAD"))
            .expect("single-parent commit")
            .changes;
        assert_eq!(latest.len(), 1);
        assert_eq!(
            latest.first().expect("one selected path").content.before(),
            Some(b"one".as_slice())
        );
        let historical = compare(&fixture.paths, &working, &blobs, Some("HEAD^..HEAD"))
            .expect("two commit range")
            .changes;
        assert_eq!(historical.len(), 1);
        let entry = historical.first().expect("selected change");
        assert_eq!(entry.path, Path::new(name));
        assert_eq!(entry.content.before(), Some(b"one".as_slice()));
        assert_eq!(entry.content.after(), Some(b"two".as_slice()));
        assert_eq!(entry.working.as_deref(), Some(bytes));
        let open_ended = compare(&fixture.paths, &working, &blobs, Some("HEAD^.."))
            .expect("open-ended range to working tree")
            .changes;
        assert_eq!(open_ended.len(), 1);
        let open_entry = open_ended.first().expect("open-ended change");
        assert_eq!(open_entry.path, Path::new(name));
        assert_eq!(open_entry.content.before(), Some(b"one".as_slice()));
        assert_eq!(open_entry.content.after(), Some(bytes));
        assert_eq!(open_entry.working.as_deref(), Some(bytes));
        symlink("target-a", root.join("retargeted-link")).expect("initial symlink");
        fixture.commit();
        let before_link = git(root, &["rev-parse", "HEAD"]);
        fs::remove_file(root.join("retargeted-link")).expect("remove initial symlink");
        symlink("target-b", root.join("retargeted-link")).expect("retargeted symlink");
        fixture.commit();
        let after_link = git(root, &["rev-parse", "HEAD"]);
        assert_ne!(before_link, after_link);
        let link_range = format!("{before_link}..{after_link}");
        assert!(matches!(
            compare(&fixture.paths, &working, &blobs, Some(&link_range))
                .expect_err("retargeted symlink must fail on right-hand after tree first"),
            CheckoutError::UnsupportedGitObject { oid, path }
                if oid == after_link && path == Path::new("retargeted-link")
        ));
        comparison_errors(root, change);
    }

    /// Reject invalid comparison range syntax, ambiguous merges, and missing shallow parents.
    fn comparison_errors(
        root: &Path,
        change: impl Fn(Option<&str>) -> Result<Vec<super::Change>, CheckoutError>,
    ) {
        for invalid in ["..HEAD", "HEAD...HEAD", "HEAD..HEAD..HEAD"] {
            assert!(
                matches!(
                    change(Some(invalid)).expect_err("invalid range syntax"),
                    CheckoutError::ComparisonRangeInvalid
                ),
                "{invalid}"
            );
        }
        let head = git(root, &["rev-parse", "HEAD"]);
        let earlier = git(root, &["rev-parse", "HEAD^"]);
        let merge = git(
            root,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                &head,
                "-p",
                &earlier,
                "-m",
                "merge fixture",
            ],
        );
        assert!(matches!(
            change(Some(&merge)).expect_err("ambiguous merge"),
            CheckoutError::MergeCommitRequiresRange { reference } if reference == merge
        ));
        fs::write(root.join(".git/shallow"), format!("{head}\n")).expect("shallow history");
        assert!(matches!(
            change(Some("HEAD")).expect_err("missing shallow parent"),
            CheckoutError::ShallowParentMissing { reference } if reference == "HEAD"
        ));
    }

    /// Only a preserved or appended regression seed can change in the final working tree.
    pub(super) fn outputs(name: &str, bytes: &[u8]) {
        use super::CheckoutFailure::{Incomplete, Superseded};
        let fixture = Fixture::create();
        let seed = "proptest-regressions/lib.txt";
        let snap = || capture(&fixture.paths, |_, _| ()).expect("snapshot");
        let missing_before = GitTreeId::try_new("0".repeat(40)).expect("missing tree ID");
        let missing_after = GitTreeId::try_new("1".repeat(40)).expect("other missing tree ID");
        assert!(matches!(
            validate_outputs(&fixture.paths, &missing_before, &missing_after),
            Err(Incomplete(_))
        ));
        fixture.write(name, bytes);
        let empty = snap();
        fixture.write(seed, b"first");
        let initial = snap();
        fixture.write(seed, b"first\nsecond");
        let appended = snap();
        validate_outputs(&fixture.paths, &empty, &initial).expect("new seed");
        validate_outputs(&fixture.paths, &initial, &appended).expect("appended seed");
        assert!(
            matches!(validate_outputs(&fixture.paths, &appended, &initial), Err(Superseded(detail)) if detail.contains("regression seeds")),
            "truncated seed"
        );
        assert!(
            matches!(validate_outputs(&fixture.paths, &appended, &empty), Err(Superseded(detail)) if detail.contains("regression seeds")),
            "deleted seed"
        );
        let file = fixture.paths.root.join(seed);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755))
            .expect("make seed executable");
        let executable = snap();
        assert!(
            matches!(validate_outputs(&fixture.paths, &empty, &executable), Err(Superseded(detail)) if detail.contains("is executable")),
            "new executable seed"
        );
        assert!(
            matches!(validate_outputs(&fixture.paths, &initial, &executable), Err(Superseded(detail)) if detail.contains("executable mode")),
            "mode change accompanying an append"
        );
        assert!(
            matches!(validate_outputs(&fixture.paths, &appended, &executable), Err(Superseded(detail)) if detail.contains("executable mode")),
            "only mode changed"
        );
        fixture.write(seed, b"first\nsecond\nthird");
        validate_outputs(&fixture.paths, &executable, &snap()).expect("append to executable seed");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))
            .expect("private regular seed");
        validate_outputs(&fixture.paths, &initial, &snap())
            .expect("owner permissions outside Git mode");
        fixture.write("other input", b"new");
        assert!(
            matches!(validate_outputs(&fixture.paths, &initial, &snap()), Err(Superseded(detail)) if detail.contains("other input")),
            "unexpected source delta"
        );
    }
}

#[cfg(test)]
mod tests {
    /// Exercise root through its Git and filesystem boundary.
    mod root {
        /// Fixed witness for root.
        #[test]
        fn resolves_nested_directories() {
            super::super::test_support::roots("item [one]");
        }
    }

    /// Exercise capture through its Git and filesystem boundary.
    mod capture {
        /// Fixed witness for capture.
        #[test]
        fn captures_actual_working_source() {
            super::super::test_support::snapshot("item [one]", b"\0raw\r\n");
        }
    }

    /// Exercise blob through its Git and filesystem boundary.
    mod blob {
        /// Fixed witness for blob.
        #[test]
        fn preserves_literal_regular_file_bytes() {
            super::super::test_support::lookup("item [one]", b"\0raw\r\n");
        }
    }

    mod identified_blob {
        #[test]
        fn retains_captured_identity_and_bytes() {
            use crate::checkout::test_support::captured_blob;
            captured_blob("model", b"captured\0bytes");
        }
    }

    /// Exercise `same_input` through its Git and filesystem boundary.
    mod same_input {
        /// Fixed witness for `same_input`.
        #[test]
        fn requires_the_same_source_and_mode() {
            super::super::test_support::identical("item [one]", b"\0raw\r\n");
        }
    }

    /// Exercise compare through its Git and filesystem boundary.
    mod compare {
        /// Fixed witness for compare.
        #[test]
        fn separates_selected_and_working_contents() {
            super::super::test_support::comparisons("item [one]", b"\0raw\r\n");
        }
    }

    /// Exercise `decode_diff_content` across every endpoint pair and the empty error case.
    mod decode_diff_content {
        #![expect(
            clippy::expect_used,
            reason = "non-empty endpoint pairs must decode cleanly"
        )]
        use super::super::{CheckoutError, DiffContent, decode_diff_content};
        use std::path::Path;

        #[test]
        fn decodes_non_empty_pairs_and_rejects_empty_diff_entry() {
            let path = Path::new("src/lib.rs");
            assert_eq!(
                decode_diff_content(path, None, Some(b"new".to_vec())).expect("added"),
                DiffContent::Added {
                    after: b"new".to_vec(),
                }
            );
            assert_eq!(
                decode_diff_content(path, Some(b"old".to_vec()), None).expect("deleted"),
                DiffContent::Deleted {
                    before: b"old".to_vec(),
                }
            );
            assert_eq!(
                decode_diff_content(path, Some(b"old".to_vec()), Some(b"new".to_vec()))
                    .expect("modified"),
                DiffContent::Modified {
                    before: b"old".to_vec(),
                    after: b"new".to_vec(),
                }
            );
            assert!(matches!(
                decode_diff_content(path, None, None).expect_err("empty diff entry"),
                CheckoutError::EmptyDiffEntry { path: rejected } if rejected == path
            ));
        }
    }

    /// Exercise `validate_outputs` through its Git and filesystem boundary.
    mod validate_outputs {
        /// Fixed witness for `validate_outputs`.
        #[test]
        fn allows_only_preserved_seed_history() {
            super::super::test_support::outputs("item [one]", b"\0raw\r\n");
        }
    }

    mod batch_reader {
        mod drop {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup, BatchReader spawn, and pid check must succeed"
            )]
            use super::super::super::{BatchReader, CheckoutError, GitBlobId, capture, git};
            use crate::checkout::test_support::Fixture;
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::io::Write as _;
            use std::process::{Command, Stdio};
            use std::sync::mpsc;
            use std::thread;
            use std::time::Duration;

            #[test]
            fn kills_and_reaps_child_when_stdin_or_stdout_pipe_is_missing() {
                let missing_stdin = Command::new("/bin/sleep")
                    .arg("30")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn sleep without stdin pipe");
                let missing_stdin_pid =
                    Pid::from_raw(i32::try_from(missing_stdin.id()).expect("pid fits i32"))
                        .expect("non-zero pid");
                assert!(matches!(
                    BatchReader::from_child(missing_stdin),
                    Err(CheckoutError::BatchStdinMissing)
                ));
                assert_eq!(test_kill_process(missing_stdin_pid), Err(Errno::SRCH));

                let missing_stdout = Command::new("/bin/sleep")
                    .arg("30")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn sleep without stdout pipe");
                let missing_stdout_pid =
                    Pid::from_raw(i32::try_from(missing_stdout.id()).expect("pid fits i32"))
                        .expect("non-zero pid");
                assert!(matches!(
                    BatchReader::from_child(missing_stdout),
                    Err(CheckoutError::BatchStdoutMissing)
                ));
                assert_eq!(test_kill_process(missing_stdout_pid), Err(Errno::SRCH));
            }

            #[test]
            fn reaps_git_cat_file_child_process_on_drop() {
                let fixture = Fixture::create();
                let _tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let reader = BatchReader::spawn(&fixture.paths.root).expect("spawn batch reader");
                let raw_pid = i32::try_from(reader.child.id()).expect("pid fits i32");
                let pid = Pid::from_raw(raw_pid).expect("non-zero pid");
                assert_eq!(test_kill_process(pid), Ok(()));
                drop(reader);
                assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
            }

            #[test]
            fn closes_stdout_before_waiting_when_large_unread_payload_remains() {
                const PAYLOAD_BYTES: usize = 256 * 1024;

                let fixture = Fixture::create();
                let _tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let mut hash_child = git(&fixture.paths.root)
                    .args(["hash-object", "--literally", "-t", "tag", "-w", "--stdin"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("spawn git hash-object");
                let mut stdin = hash_child.stdin.take().expect("hash-object stdin");
                stdin
                    .write_all(&vec![b'x'; PAYLOAD_BYTES])
                    .expect("write oversized non-blob tag payload");
                drop(stdin);
                let out = hash_child.wait_with_output().expect("reap hash-object");
                assert!(out.status.success(), "hash-object failed");
                let oid_str = String::from_utf8(out.stdout)
                    .expect("utf8 oid")
                    .trim()
                    .to_owned();
                let oid = GitBlobId::try_new(oid_str).expect("valid oid");

                let mut reader =
                    BatchReader::spawn(&fixture.paths.root).expect("spawn batch reader");
                let raw_pid = i32::try_from(reader.child.id()).expect("pid fits i32");
                let pid = Pid::from_raw(raw_pid).expect("non-zero pid");
                let err = reader
                    .read_blob(&oid)
                    .expect_err("non-blob tag object must fail header validation");
                assert!(matches!(
                    err,
                    CheckoutError::GitBlobHeader {
                        hash: _hash,
                        header: _header,
                    }
                ));
                let (tx, rx) = mpsc::channel();
                let dropper = thread::spawn(move || {
                    drop(reader);
                    let _sent = tx.send(());
                });
                assert!(
                    rx.recv_timeout(Duration::from_secs(5)).is_ok(),
                    "dropping BatchReader with >pipe-buffer unread stdout deadlocked",
                );
                dropper.join().expect("dropper thread");
                assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
            }
        }
    }

    mod blob_store {
        mod close {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup and blob lookup must succeed"
            )]
            use super::super::super::{BlobStore, TreeCache, capture};
            use crate::checkout::test_support::Fixture;
            use std::path::Path;

            #[test]
            fn closes_batch_process_while_preserving_cached_blobs() {
                let fixture = Fixture::create();
                fixture.write("src/note.txt", b"hello-blob");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                let store = BlobStore::default();
                assert_eq!(
                    cache.blob(&store, Path::new("src/note.txt")).expect("read"),
                    Some(b"hello-blob".to_vec())
                );
                assert!(store.batch.borrow().is_some());
                store.close();
                assert!(store.batch.borrow().is_none());
                assert_eq!(
                    cache
                        .blob(&store, Path::new("src/note.txt"))
                        .expect("cached read after close"),
                    Some(b"hello-blob".to_vec())
                );
                assert!(store.batch.borrow().is_none());
            }
        }
    }

    mod tree_cache {
        mod blob {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup and tree blob reads must succeed"
            )]
            use super::super::super::{BlobStore, CheckoutError, TreeCache, capture};
            use crate::checkout::test_support::Fixture;
            use crate::test_support::plain_git;
            use std::io::Write as _;
            use std::os::unix::fs::symlink;
            use std::path::Path;
            use std::process::Stdio;

            #[test]
            fn returns_regular_file_bytes_none_for_missing_and_error_for_symlink() {
                let fixture = Fixture::create();
                fixture.write("src/a.rs", b"pub fn a() {}\n");
                symlink("a.rs", fixture.paths.root.join("src/link.rs")).expect("symlink");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                let store = BlobStore::default();
                assert_eq!(
                    cache.blob(&store, Path::new("src/a.rs")).expect("a.rs"),
                    Some(b"pub fn a() {}\n".to_vec())
                );
                assert_eq!(
                    cache
                        .blob(&store, Path::new("src/missing.rs"))
                        .expect("missing"),
                    None
                );
                let err = cache
                    .blob(&store, Path::new("src/link.rs"))
                    .expect_err("symlink rejected");
                assert!(matches!(
                    err,
                    CheckoutError::UnsupportedGitObject { path, oid }
                        if path == Path::new("src/link.rs") && oid == *tree.as_inner()
                ));
            }

            #[test]
            fn rejects_invalid_relative_paths_and_unknown_tree_oid() {
                let fixture = Fixture::create();
                fixture.write("src/a.rs", b"pub fn a() {}\n");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                let store = BlobStore::default();
                for invalid in [Path::new(""), Path::new("../escape.rs")] {
                    let err = cache
                        .blob(&store, invalid)
                        .expect_err("invalid relative path must fail");
                    assert!(matches!(
                        err,
                        CheckoutError::ExpectedRelativeFile { path } if path == invalid
                    ));
                }
                let bad_cache = TreeCache::new(&fixture.paths.root, "0".repeat(40));
                let err = bad_cache
                    .blob(&store, Path::new("src/a.rs"))
                    .expect_err("non-existent tree oid must fail");
                assert!(matches!(
                    err,
                    CheckoutError::GitCommandFailed { command, stderr } if !command.is_empty() && !stderr.is_empty()
                ));

                let missing_oid = "1".repeat(40);
                let mut mktree = plain_git()
                    .current_dir(&fixture.paths.root)
                    .args(["mktree", "--missing"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("spawn mktree");
                writeln!(
                    mktree.stdin.take().expect("mktree stdin"),
                    "100644 blob {missing_oid}\tmissing.txt"
                )
                .expect("write mktree entry");
                let out = mktree.wait_with_output().expect("mktree output");
                assert!(out.status.success());
                let dangling_tree = String::from_utf8(out.stdout)
                    .expect("utf8")
                    .trim()
                    .to_owned();
                let dangling_cache = TreeCache::new(&fixture.paths.root, dangling_tree);
                let blob_err = dangling_cache
                    .blob(&store, Path::new("missing.txt"))
                    .expect_err("missing blob object must fail store.read");
                assert!(matches!(
                    blob_err,
                    CheckoutError::GitBlobHeader { hash, header }
                        if hash.as_inner() == &missing_oid && header.contains("missing")
                ));
            }
        }

        mod new {
            use super::super::super::TreeCache;
            use std::path::Path;

            #[test]
            fn initializes_empty_lazy_entries_for_bound_root_and_oid() {
                let root = Path::new("/repo");
                let cache = TreeCache::new(root, String::from("abc123"));
                assert_eq!(cache.root, root);
                assert_eq!(cache.oid, "abc123");
                assert!(cache.entries.get().is_none());
            }
        }

        mod oid {
            #![expect(
                clippy::expect_used,
                reason = "git fixture capture and blob read must succeed"
            )]
            use super::super::super::{BlobStore, TreeCache, capture};
            use crate::checkout::test_support::Fixture;
            use std::path::Path;

            #[test]
            fn returns_immutable_bound_oid_before_and_after_indexing() {
                let fixture = Fixture::create();
                fixture.write("src/x.txt", b"x");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let expected = tree.as_inner().to_owned();
                let cache = TreeCache::new(&fixture.paths.root, expected.clone());
                assert_eq!(cache.oid(), expected.as_str());
                let store = BlobStore::default();
                let _bytes = cache.blob(&store, Path::new("src/x.txt")).expect("blob");
                assert_eq!(cache.oid(), expected.as_str());
            }
        }

        mod regular_input_blob {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup and regular input validation must succeed"
            )]
            use super::super::super::{BlobStore, CheckoutError, GitBlobId, TreeCache, capture};
            use crate::checkout::test_support::Fixture;
            use crate::test_support::plain_git;
            use std::collections::HashSet;
            use std::fs;
            use std::io::{ErrorKind, Write as _};
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            use std::path::Path;
            use std::process::Stdio;

            #[test]
            fn returns_exact_oid_when_bytes_and_mode_match() {
                let fixture = Fixture::create();
                fixture.write("src/data.txt", b"hello\n");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                let store = BlobStore::default();
                let mut dirs = HashSet::new();
                let expected =
                    GitBlobId::try_new(String::from("ce013625030ba8dba906f756967f9e9ca394464a"))
                        .expect("valid oid");
                assert_eq!(
                    cache
                        .regular_input_blob(&store, Path::new("src/data.txt"), &mut dirs)
                        .expect("matching blob"),
                    Some(expected)
                );
            }

            #[test]
            fn returns_none_when_executable_mode_changes() {
                let fixture = Fixture::create();
                fixture.write("src/data.txt", b"hello\n");
                let exec_path = fixture.paths.root.join("src/tool.sh");
                fixture.write("src/tool.sh", b"hello\n");
                fs::set_permissions(&exec_path, fs::Permissions::from_mode(0o755))
                    .expect("chmod initial executable");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                let store = BlobStore::default();
                let mut dirs = HashSet::new();
                let expected =
                    GitBlobId::try_new(String::from("ce013625030ba8dba906f756967f9e9ca394464a"))
                        .expect("valid oid");
                assert_eq!(
                    cache
                        .regular_input_blob(&store, Path::new("src/tool.sh"), &mut dirs)
                        .expect("unchanged executable matches"),
                    Some(expected)
                );
                fs::set_permissions(&exec_path, fs::Permissions::from_mode(0o644))
                    .expect("clear executable bit");
                assert_eq!(
                    cache
                        .regular_input_blob(&store, Path::new("src/tool.sh"), &mut dirs)
                        .expect("cleared executable bit returns None"),
                    None
                );
                let file_path = fixture.paths.root.join("src/data.txt");
                fs::set_permissions(&file_path, fs::Permissions::from_mode(0o755))
                    .expect("chmod executable");
                assert_eq!(
                    cache
                        .regular_input_blob(&store, Path::new("src/data.txt"), &mut dirs)
                        .expect("mode mismatch returns None"),
                    None
                );
            }

            #[test]
            fn returns_none_when_replaced_with_symlink() {
                let fixture = Fixture::create();
                fixture.write("src/data.txt", b"hello\n");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                let store = BlobStore::default();
                let mut dirs = HashSet::new();
                let file_path = fixture.paths.root.join("src/data.txt");
                fixture.write("src/copy.txt", b"hello\n");
                fs::remove_file(&file_path).expect("remove original");
                symlink("copy.txt", &file_path).expect("replace with symlink");
                assert_eq!(
                    cache
                        .regular_input_blob(&store, Path::new("src/data.txt"), &mut dirs)
                        .expect("symlink replacing regular file returns None"),
                    None
                );
            }

            #[test]
            fn returns_none_when_parent_directory_is_symlinked() {
                let fixture = Fixture::create();
                fixture.write("src/sub/nested.txt", b"hello\n");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture nested");
                let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                let store = BlobStore::default();
                fixture.write("src/real_sub/nested.txt", b"hello\n");
                fs::remove_dir_all(fixture.paths.root.join("src/sub")).expect("remove dir");
                symlink("real_sub", fixture.paths.root.join("src/sub")).expect("symlink parent");
                let mut dirs = HashSet::new();
                assert_eq!(
                    cache
                        .regular_input_blob(&store, Path::new("src/sub/nested.txt"), &mut dirs)
                        .expect("symlinked parent dir returns None"),
                    None
                );
            }

            #[test]
            fn returns_none_when_file_bytes_change() {
                let fixture = Fixture::create();
                fixture.write("src/data.txt", b"hello\n");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                let store = BlobStore::default();
                let mut dirs = HashSet::new();
                fixture.write("src/data.txt", b"modified\n");
                assert_eq!(
                    cache
                        .regular_input_blob(&store, Path::new("src/data.txt"), &mut dirs)
                        .expect("modified blob"),
                    None
                );
            }

            #[test]
            fn returns_none_for_absent_or_symlink_captured_entries_and_errors_for_unknown_tree() {
                let fixture = Fixture::create();
                fixture.write("src/data.txt", b"hello\n");
                symlink("data.txt", fixture.paths.root.join("src/link.txt")).expect("symlink");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                let store = BlobStore::default();
                let mut dirs = HashSet::new();
                assert_eq!(
                    cache
                        .regular_input_blob(&store, Path::new("src/absent.txt"), &mut dirs)
                        .expect("absent entry returns None"),
                    None
                );
                assert_eq!(
                    cache
                        .regular_input_blob(&store, Path::new("src/link.txt"), &mut dirs)
                        .expect("symlink entry returns None"),
                    None
                );
                let bad_cache = TreeCache::new(&fixture.paths.root, "0".repeat(40));
                let err = bad_cache
                    .regular_input_blob(&store, Path::new("src/data.txt"), &mut dirs)
                    .expect_err("non-existent tree oid must fail");
                assert!(matches!(
                    err,
                    CheckoutError::GitCommandFailed { command, stderr } if !command.is_empty() && !stderr.is_empty()
                ));

                fs::remove_file(fixture.paths.root.join("src/data.txt")).expect("remove captured");
                let deleted_err = cache
                    .regular_input_blob(&store, Path::new("src/data.txt"), &mut dirs)
                    .expect_err("deleted captured file returns io NotFound");
                assert!(matches!(
                    deleted_err,
                    CheckoutError::Io(io_err) if io_err.kind() == ErrorKind::NotFound
                ));
            }

            #[test]
            fn errors_when_captured_regular_blob_object_is_missing() {
                let fixture = Fixture::create();
                fixture.write("dangling.txt", b"hello\n");
                let missing_oid = "1".repeat(40);
                let mut mktree = plain_git()
                    .current_dir(&fixture.paths.root)
                    .args(["mktree", "--missing"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("spawn mktree");
                writeln!(
                    mktree.stdin.take().expect("mktree stdin"),
                    "100644 blob {missing_oid}\tdangling.txt"
                )
                .expect("write mktree entry");
                let out = mktree.wait_with_output().expect("mktree output");
                assert!(out.status.success());
                let dangling_tree = String::from_utf8(out.stdout)
                    .expect("utf8")
                    .trim()
                    .to_owned();
                let cache = TreeCache::new(&fixture.paths.root, dangling_tree);
                let store = BlobStore::default();
                let mut dirs = HashSet::new();
                let err = cache
                    .regular_input_blob(&store, Path::new("dangling.txt"), &mut dirs)
                    .expect_err("missing captured blob must fail store.read");
                assert!(matches!(
                    err,
                    CheckoutError::GitBlobHeader { hash, header }
                        if hash.as_inner() == &missing_oid && header.contains("missing")
                ));
            }
        }

        mod symlink_input_matches {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup and symlink validation must succeed"
            )]
            use super::super::super::{BlobStore, CheckoutError, TreeCache, capture};
            use crate::checkout::test_support::Fixture;
            use crate::test_support::plain_git;
            use std::fs;
            use std::io::{ErrorKind, Write as _};
            use std::os::unix::fs::symlink;
            use std::path::Path;
            use std::process::Stdio;

            #[test]
            fn matches_captured_symlink_target_and_rejects_retargeted_link() {
                let fixture = Fixture::create();
                fixture.write("src/target.txt", b"body");
                let link_path = fixture.paths.root.join("src/link.txt");
                symlink("target.txt", &link_path).expect("create symlink");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                let store = BlobStore::default();
                assert!(
                    cache
                        .symlink_input_matches(&store, Path::new("src/link.txt"))
                        .expect("matching symlink")
                );
                assert!(
                    !cache
                        .symlink_input_matches(&store, Path::new("src/target.txt"))
                        .expect("regular file is not symlink")
                );
                fs::remove_file(&link_path).expect("remove old link");
                symlink("other.txt", &link_path).expect("retarget symlink");
                assert!(
                    !cache
                        .symlink_input_matches(&store, Path::new("src/link.txt"))
                        .expect("retargeted symlink")
                );
                fs::remove_file(&link_path).expect("remove retargeted link");
                fs::write(&link_path, b"target.txt").expect("replace symlink with regular file");
                assert!(
                    !cache
                        .symlink_input_matches(&store, Path::new("src/link.txt"))
                        .expect("regular file replacing symlink")
                );
                fs::remove_file(&link_path).expect("remove replaced symlink path");
                let missing_err = cache
                    .symlink_input_matches(&store, Path::new("src/link.txt"))
                    .expect_err("deleted captured symlink returns io NotFound");
                assert!(matches!(
                    missing_err,
                    CheckoutError::Io(io_err) if io_err.kind() == ErrorKind::NotFound
                ));
            }

            #[test]
            fn errors_for_non_existent_tree_oid() {
                let fixture = Fixture::create();
                let bad_cache = TreeCache::new(&fixture.paths.root, "0".repeat(40));
                let store = BlobStore::default();
                let err = bad_cache
                    .symlink_input_matches(&store, Path::new("src/link.txt"))
                    .expect_err("non-existent tree oid must fail");
                assert!(matches!(
                    err,
                    CheckoutError::GitCommandFailed { command, stderr } if !command.is_empty() && !stderr.is_empty()
                ));
            }

            #[test]
            fn errors_when_captured_symlink_blob_object_is_missing() {
                let fixture = Fixture::create();
                symlink("target.txt", fixture.paths.root.join("dangling_link")).expect("symlink");
                let missing_oid = "1".repeat(40);
                let mut mktree = plain_git()
                    .current_dir(&fixture.paths.root)
                    .args(["mktree", "--missing"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("spawn mktree");
                writeln!(
                    mktree.stdin.take().expect("mktree stdin"),
                    "120000 blob {missing_oid}\tdangling_link"
                )
                .expect("write mktree entry");
                let out = mktree.wait_with_output().expect("mktree output");
                assert!(out.status.success());
                let dangling_tree = String::from_utf8(out.stdout)
                    .expect("utf8")
                    .trim()
                    .to_owned();
                let cache = TreeCache::new(&fixture.paths.root, dangling_tree);
                let store = BlobStore::default();
                let err = cache
                    .symlink_input_matches(&store, Path::new("dangling_link"))
                    .expect_err("missing symlink blob must fail store.read");
                assert!(matches!(
                    err,
                    CheckoutError::GitBlobHeader { hash, header }
                        if hash.as_inner() == &missing_oid && header.contains("missing")
                ));
            }
        }
    }

    mod working_cache {
        mod identified_blob {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup and working cache lookup must succeed"
            )]
            use super::super::super::{
                BlobStore, CheckoutError, GitBlobId, GitTreeId, WorkingCache, capture,
            };
            use crate::checkout::test_support::Fixture;
            use crate::test_support::{plain_git, write_test_executable};
            use std::env;
            use std::io::Write as _;
            use std::os::unix::fs::symlink;
            use std::path::{Path, PathBuf};
            use std::process::{Command, Stdio};

            const MALFORMED_SELF_TEST: &str = "checkout::git::tests::working_cache::identified_blob::rejects_malformed_ls_tree_record";

            #[test]
            fn returns_exact_oid_and_bytes_none_when_absent_and_error_for_symlink() {
                let fixture = Fixture::create();
                fixture.write("src/cached.txt", b"hello\n");
                symlink("cached.txt", fixture.paths.root.join("src/link.txt")).expect("symlink");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let store = BlobStore::default();
                let cache = WorkingCache::default();
                let expected_oid =
                    GitBlobId::try_new(String::from("ce013625030ba8dba906f756967f9e9ca394464a"))
                        .expect("valid oid");
                let expected = Some((expected_oid, b"hello\n".to_vec()));
                assert_eq!(
                    cache
                        .identified_blob(
                            &fixture.paths.root,
                            &tree,
                            &store,
                            Path::new("src/cached.txt"),
                        )
                        .expect("first identified blob"),
                    expected
                );
                assert_eq!(
                    cache
                        .identified_blob(
                            &fixture.paths.root,
                            &tree,
                            &store,
                            Path::new("src/cached.txt"),
                        )
                        .expect("cached identified blob"),
                    expected
                );
                assert_eq!(
                    cache
                        .identified_blob(
                            &fixture.paths.root,
                            &tree,
                            &store,
                            Path::new("src/absent.txt"),
                        )
                        .expect("absent"),
                    None
                );
                let err = cache
                    .identified_blob(
                        &fixture.paths.root,
                        &tree,
                        &store,
                        Path::new("src/link.txt"),
                    )
                    .expect_err("symlink rejected");
                assert!(matches!(
                    err,
                    CheckoutError::UnsupportedGitObject { path, oid }
                        if path == Path::new("src/link.txt") && oid == *tree.as_inner()
                ));
            }

            #[test]
            fn rejects_invalid_relative_paths_and_unknown_tree_oid() {
                let fixture = Fixture::create();
                fixture.write("src/cached.txt", b"hello\n");
                let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                let store = BlobStore::default();
                let cache = WorkingCache::default();
                for invalid in [Path::new(""), Path::new("../escape.txt")] {
                    let err = cache
                        .identified_blob(&fixture.paths.root, &tree, &store, invalid)
                        .expect_err("invalid relative path must fail");
                    assert!(matches!(
                        err,
                        CheckoutError::ExpectedRelativeFile { path } if path == invalid
                    ));
                }
                let bad_tree = GitTreeId::try_new("0".repeat(40)).expect("valid zero tree");
                let err = cache
                    .identified_blob(
                        &fixture.paths.root,
                        &bad_tree,
                        &store,
                        Path::new("src/cached.txt"),
                    )
                    .expect_err("non-existent tree oid must fail");
                assert!(matches!(
                    err,
                    CheckoutError::GitCommandFailed { command, stderr } if !command.is_empty() && !stderr.is_empty()
                ));

                let missing_oid = "1".repeat(40);
                let mut mktree = plain_git()
                    .current_dir(&fixture.paths.root)
                    .args(["mktree", "--missing"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("spawn mktree");
                writeln!(
                    mktree.stdin.take().expect("mktree stdin"),
                    "100644 blob {missing_oid}\tmissing.txt"
                )
                .expect("write mktree entry");
                let out = mktree.wait_with_output().expect("mktree output");
                assert!(out.status.success());
                let dangling_tree = GitTreeId::try_new(
                    String::from_utf8(out.stdout)
                        .expect("utf8")
                        .trim()
                        .to_owned(),
                )
                .expect("valid dangling tree");
                let dangling_cache = WorkingCache::default();
                let blob_err = dangling_cache
                    .identified_blob(
                        &fixture.paths.root,
                        &dangling_tree,
                        &store,
                        Path::new("missing.txt"),
                    )
                    .expect_err("missing blob object must fail store.read");
                assert!(matches!(
                    blob_err,
                    CheckoutError::GitBlobHeader { hash, header }
                        if hash.as_inner() == &missing_oid && header.contains("missing")
                ));
            }

            #[test]
            fn rejects_malformed_ls_tree_record() {
                if let Some(root) = env::var_os("RTI_TEST_WC_MALFORMED_ROOT") {
                    let root_path = PathBuf::from(root);
                    let tree = GitTreeId::try_new("1".repeat(40)).expect("valid tree id");
                    let store = BlobStore::default();
                    let cache = WorkingCache::default();
                    let err = cache
                        .identified_blob(&root_path, &tree, &store, Path::new("src/cached.txt"))
                        .expect_err("malformed ls-tree record must fail parse_tree_record");
                    assert!(matches!(err, CheckoutError::GitTreePathMissing));
                    return;
                }
                let dir = tempfile::tempdir().expect("tempdir");
                write_test_executable(
                    &dir.path().join("git"),
                    "#!/bin/sh\nprintf 'malformed-record-without-tab\\0'\n",
                )
                .expect("write fake git");
                let out = Command::new(env::current_exe().expect("test binary"))
                    .args(["--exact", MALFORMED_SELF_TEST])
                    .env("PATH", dir.path())
                    .env("RTI_TEST_WC_MALFORMED_ROOT", dir.path())
                    .output()
                    .expect("run malformed ls-tree probe");
                assert!(
                    out.status.success(),
                    "malformed ls-tree probe failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }
        }
    }

    mod hash_object {
        #![expect(
            clippy::expect_used,
            reason = "git fixture setup and blob hashing must succeed"
        )]
        use super::super::{CheckoutError, hash_object};
        use crate::checkout::test_support::Fixture;
        use crate::test_support::write_test_executable;
        use std::env;
        use std::path::PathBuf;
        use std::process::Command;

        const SELF_TEST: &str = "checkout::git::tests::hash_object::rejects_empty_invalid_utf8_and_malformed_oid_stdout_from_git";

        #[test]
        fn computes_exact_known_empty_and_nonempty_git_blob_oids() {
            let fixture = Fixture::create();
            fixture.write("empty.txt", b"");
            fixture.write("hello.txt", b"hello\n");
            let empty_oid = hash_object(&fixture.paths.root, &fixture.paths.root.join("empty.txt"))
                .expect("empty hash");
            assert_eq!(
                empty_oid.as_inner(),
                "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
            );
            let hello_oid = hash_object(&fixture.paths.root, &fixture.paths.root.join("hello.txt"))
                .expect("hello hash");
            assert_eq!(
                hello_oid.as_inner(),
                "ce013625030ba8dba906f756967f9e9ca394464a"
            );
            let missing_err =
                hash_object(&fixture.paths.root, &fixture.paths.root.join("missing.txt"))
                    .expect_err("nonexistent file fails git hash-object");
            assert!(matches!(
                missing_err,
                CheckoutError::GitCommandFailed { command, stderr }
                    if !command.is_empty() && !stderr.is_empty()
            ));
        }

        #[test]
        fn rejects_empty_invalid_utf8_and_malformed_oid_stdout_from_git() {
            if let Ok(mode) = env::var("RTI_TEST_HASH_OBJECT_MODE") {
                let root = PathBuf::from(env::var_os("RTI_TEST_HASH_OBJECT_ROOT").expect("root"));
                let file = PathBuf::from(env::var_os("RTI_TEST_HASH_OBJECT_FILE").expect("file"));
                let err = hash_object(&root, &file).expect_err("bad git stdout must fail");
                match mode.as_str() {
                    "empty" => {
                        assert!(
                            matches!(err, CheckoutError::GitHashEmpty { path } if path == file)
                        );
                    }
                    "utf8" => assert!(matches!(err, CheckoutError::Utf8(_))),
                    "malformed" => assert!(matches!(err, CheckoutError::GitBlobId(_))),
                    other => assert_eq!(other, "empty|utf8|malformed"),
                }
                return;
            }
            for (mode, script) in [
                ("empty", "#!/bin/sh\nexit 0\n"),
                ("utf8", "#!/bin/sh\nprintf '\\377\\n'\n"),
                ("malformed", "#!/bin/sh\nprintf 'not-a-valid-oid\\n'\n"),
            ] {
                let dir = tempfile::tempdir().expect("tempdir");
                write_test_executable(&dir.path().join("git"), script).expect("write fake git");
                let target = dir.path().join("sample.txt");
                let out = Command::new(env::current_exe().expect("test binary"))
                    .args(["--exact", SELF_TEST])
                    .env("PATH", dir.path())
                    .env("RTI_TEST_HASH_OBJECT_MODE", mode)
                    .env("RTI_TEST_HASH_OBJECT_ROOT", dir.path())
                    .env("RTI_TEST_HASH_OBJECT_FILE", &target)
                    .output()
                    .expect("run hash_object subprocess probe");
                assert!(
                    out.status.success(),
                    "hash_object {mode} probe failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }
        }
    }

    mod nested_target_dirs {
        #![expect(
            clippy::expect_used,
            reason = "git fixture setup and nested target discovery must succeed"
        )]
        use super::super::{CheckoutError, nested_target_dirs};
        use crate::checkout::test_support::Fixture;
        use std::collections::BTreeSet;
        use std::fs;
        use std::path::PathBuf;

        #[test]
        fn discovers_exact_nested_target_dirs_and_excludes_non_ignored_target_subtree() {
            let fixture = Fixture::create();
            fixture.write(".gitignore", b"");
            fixture.write("Cargo.toml", b"[workspace]\n");
            fixture.write("crates/sub/Cargo.toml", b"[package]\nname = \"sub\"\n");
            fixture.write("target/tmp/Cargo.toml", b"[package]\nname = \"ignored\"\n");
            let dirs = nested_target_dirs(&fixture.paths.root).expect("nested targets");
            assert_eq!(dirs, BTreeSet::from([PathBuf::from("crates/sub/target")]));

            let non_git = tempfile::tempdir().expect("non-git dir");
            fs::write(non_git.path().join(".git"), b"gitdir: /nonexistent\n")
                .expect("write invalid gitdir marker");
            let err = nested_target_dirs(non_git.path()).expect_err("non-git dir must fail");
            assert!(matches!(
                err,
                CheckoutError::GitCommandFailed { command, stderr }
                    if !command.is_empty() && !stderr.is_empty()
            ));
        }
    }

    mod hash_objects_batch {
        #![expect(
            clippy::expect_used,
            reason = "git fixture setup and batch blob hashing must succeed"
        )]
        use super::super::{CheckoutError, git, hash_objects_batch};
        use crate::checkout::test_support::Fixture;
        use crate::test_support::write_test_executable;
        use std::env;
        use std::process::Command;

        const MISMATCH_PROBE: &str =
            "checkout::git::test_support::assert_count_mismatch_from_truncated_git";
        const BLANK_ROW_PROBE: &str =
            "checkout::git::test_support::assert_count_mismatch_from_blank_row_git";
        const UTF8_PROBE: &str = "checkout::git::test_support::assert_invalid_utf8_from_batch_git";
        const MALFORMED_OID_PROBE: &str =
            "checkout::git::test_support::assert_malformed_oid_from_batch_git";
        const SPAWN_PROBE: &str =
            "checkout::git::test_support::assert_spawn_failure_when_git_missing";

        #[test]
        fn returns_empty_vec_for_empty_slice() {
            let fixture = Fixture::create();
            assert_eq!(
                hash_objects_batch(&fixture.paths.root, &[]).expect("empty"),
                Vec::new()
            );
        }

        #[test]
        fn computes_exact_oids_for_plain_and_quoted_paths() {
            let fixture = Fixture::create();
            fixture.write("empty.txt", b"");
            fixture.write("hello.txt", b"hello\n");
            fixture.write("has\"quote.txt", b"hello\n");
            let files = vec![
                fixture.paths.root.join("empty.txt"),
                fixture.paths.root.join("hello.txt"),
            ];
            let batch = hash_objects_batch(&fixture.paths.root, &files).expect("batch");
            let oids: Vec<&str> = batch.iter().map(|oid| oid.as_inner().as_str()).collect();
            assert_eq!(
                oids,
                vec![
                    "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
                    "ce013625030ba8dba906f756967f9e9ca394464a",
                ]
            );
            let fallback = hash_objects_batch(
                &fixture.paths.root,
                &[fixture.paths.root.join("has\"quote.txt")],
            )
            .expect("quoted path fallback");
            let fallback_oids: Vec<&str> =
                fallback.iter().map(|oid| oid.as_inner().as_str()).collect();
            assert_eq!(
                fallback_oids,
                vec!["ce013625030ba8dba906f756967f9e9ca394464a"]
            );
        }

        #[test]
        fn fails_via_stdin_paths_for_missing_plain_path() {
            let fixture = Fixture::create();
            let plain_err = hash_objects_batch(
                &fixture.paths.root,
                &[fixture.paths.root.join("missing.txt")],
            )
            .expect_err("missing plain path fails via stdin-paths");
            assert!(matches!(
                plain_err,
                CheckoutError::GitHashBatchFailed { stderr } if !stderr.is_empty()
            ));
        }

        #[test]
        fn falls_back_to_single_hash_object_for_special_missing_paths() {
            let fixture = Fixture::create();
            for special in ["miss\n.txt", "miss\r.txt", "miss\".txt", "miss\\.txt"] {
                let target = fixture.paths.root.join(special);
                let expected_cmd = format!(
                    "{:?}",
                    git(&fixture.paths.root)
                        .args(["hash-object", "--"])
                        .arg(&target)
                );
                let err = hash_objects_batch(&fixture.paths.root, &[target])
                    .expect_err("missing special path falls back to single git hash-object");
                assert!(matches!(
                    err,
                    CheckoutError::GitCommandFailed { command, stderr }
                        if command == expected_cmd && !stderr.is_empty()
                ));
            }
        }

        #[test]
        fn reports_count_mismatch_when_git_returns_fewer_hashes() {
            let exe = env::current_exe().expect("test binary");
            let dir = tempfile::tempdir().expect("tempdir");
            let fake_git = dir.path().join("git");
            write_test_executable(
                &fake_git,
                "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'ce013625030ba8dba906f756967f9e9ca394464a\\n'\n",
            )
            .expect("write fake git");
            let out = Command::new(&exe)
                .args(["--exact", MISMATCH_PROBE, "--ignored"])
                .env("PATH", dir.path())
                .env("RTI_TEST_HASH_ROOT", dir.path())
                .env("RTI_TEST_HASH_A", "first.txt")
                .env("RTI_TEST_HASH_B", "second.txt")
                .output()
                .expect("run count mismatch probe");
            assert!(
                out.status.success(),
                "mismatch probe failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        }

        #[test]
        fn reports_count_mismatch_when_git_returns_blank_row_of_equal_length() {
            let exe = env::current_exe().expect("test binary");
            let dir = tempfile::tempdir().expect("tempdir");
            let fake_git = dir.path().join("git");
            write_test_executable(
                &fake_git,
                "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'ce013625030ba8dba906f756967f9e9ca394464a\\n\\n'\n",
            )
            .expect("write fake git");
            let out = Command::new(&exe)
                .args(["--exact", BLANK_ROW_PROBE, "--ignored"])
                .env("PATH", dir.path())
                .env("RTI_TEST_HASH_ROOT", dir.path())
                .env("RTI_TEST_HASH_A", "first.txt")
                .env("RTI_TEST_HASH_B", "second.txt")
                .output()
                .expect("run blank row probe");
            assert!(
                out.status.success(),
                "blank row probe failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        }

        #[test]
        fn rejects_invalid_utf8_and_malformed_oid_in_exact_count_batch_output() {
            let exe = env::current_exe().expect("test binary");
            for (probe, script) in [
                (
                    UTF8_PROBE,
                    "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'ce013625030ba8dba906f756967f9e9ca394464a\\n\\377\\n'\n",
                ),
                (
                    MALFORMED_OID_PROBE,
                    "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'ce013625030ba8dba906f756967f9e9ca394464a\\nnot-a-valid-oid\\n'\n",
                ),
            ] {
                let dir = tempfile::tempdir().expect("tempdir");
                write_test_executable(&dir.path().join("git"), script).expect("write fake git");
                let out = Command::new(&exe)
                    .args(["--exact", probe, "--ignored"])
                    .env("PATH", dir.path())
                    .env("RTI_TEST_HASH_ROOT", dir.path())
                    .env("RTI_TEST_HASH_A", "first.txt")
                    .env("RTI_TEST_HASH_B", "second.txt")
                    .output()
                    .expect("run batch error probe");
                assert!(
                    out.status.success(),
                    "{probe} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }
        }

        #[test]
        fn reports_io_not_found_when_git_binary_is_absent() {
            let empty_path = tempfile::tempdir().expect("empty path dir");
            let out = Command::new(env::current_exe().expect("test binary"))
                .args(["--exact", SPAWN_PROBE, "--ignored"])
                .env("PATH", empty_path.path())
                .env("RTI_TEST_HASH_ROOT", empty_path.path())
                .env("RTI_TEST_HASH_A", "first.txt")
                .output()
                .expect("run missing git probe");
            assert!(
                out.status.success(),
                "missing git probe failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        }
    }
}

#[cfg(test)]
mod proptests {
    /// Exercise root through its Git and filesystem boundary.
    mod root {
        use crate::checkout::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases(3))]
            #[test] fn resolves_nested_directories(name in "item_[a-z ]{0,8}") {
                super::super::test_support::roots(&name);
            }
        }
    }

    /// Exercise capture through its Git and filesystem boundary.
    mod capture {
        use crate::checkout::test_support::cases;
        use proptest::{collection::vec, num::u8::ANY};
        proptest::proptest! {
            #![proptest_config(cases(3))]
            #[test] fn captures_actual_working_source(name in "item_[a-z ]{0,8}", bytes in vec(ANY,0..12)) {
                super::super::test_support::snapshot(&name,&bytes);
            }
        }
    }

    /// Exercise blob through its Git and filesystem boundary.
    mod blob {
        use crate::checkout::test_support::cases;
        use proptest::{collection::vec, num::u8::ANY};
        proptest::proptest! {
            #![proptest_config(cases(3))]
            #[test] fn preserves_literal_regular_file_bytes(name in "item_[a-z ]{0,8}", bytes in vec(ANY,0..12)) {
                super::super::test_support::lookup(&name,&bytes);
            }
        }
    }

    mod identified_blob {
        use crate::checkout::test_support::{captured_blob, cases};
        use proptest::{collection::vec, num::u8::ANY};
        proptest::proptest! {
            #![proptest_config(cases(3))]
            #[test]
            fn retains_captured_identity_and_bytes(name in "source_[a-z]{1,6}", source in vec(ANY, 0..24)) {
                captured_blob(&name, &source);
            }
        }
    }

    /// Exercise `same_input` through its Git and filesystem boundary.
    mod same_input {
        use crate::checkout::test_support::cases;
        use proptest::{collection::vec, num::u8::ANY};
        proptest::proptest! {
            #![proptest_config(cases(3))]
            #[test] fn requires_the_same_source_and_mode(name in "item_[a-z ]{0,8}", bytes in vec(ANY,0..12)) {
                super::super::test_support::identical(&name,&bytes);
            }
        }
    }

    /// Exercise compare through its Git and filesystem boundary.
    mod compare {
        use crate::checkout::test_support::cases;
        use proptest::{collection::vec, num::u8::ANY};
        proptest::proptest! {
            #![proptest_config(cases(3))]
            #[test] fn separates_selected_and_working_contents(name in "item_[a-z ]{0,8}", bytes in vec(ANY,0..12)) {
                super::super::test_support::comparisons(&name,&bytes);
            }
        }
    }

    /// Property tests for `decode_diff_content`.
    mod decode_diff_content {
        use super::super::{CheckoutError, decode_diff_content};
        use crate::checkout::test_support::cases;
        use proptest::{collection::vec, num::u8::ANY, option, prelude::*};
        use std::path::PathBuf;

        proptest! {
            #![proptest_config(cases(32))]
            #[test]
            fn rejects_only_missing_endpoints_and_preserves_bytes(
                rel in "[a-z]{1,8}/[a-z]{1,8}\\.rs",
                before in option::of(vec(ANY, 0..16)),
                after in option::of(vec(ANY, 0..16)),
            ) {
                let path = PathBuf::from(&rel);
                match decode_diff_content(&path, before.clone(), after.clone()) {
                    Ok(content) => {
                        prop_assert_eq!(content.before(), before.as_deref());
                        prop_assert_eq!(content.after(), after.as_deref());
                    }
                    Err(CheckoutError::EmptyDiffEntry { path: rejected }) => {
                        prop_assert!(before.is_none() && after.is_none());
                        prop_assert_eq!(rejected, path);
                    }
                    Err(other) => {
                        return Err(TestCaseError::fail(format!(
                            "unexpected error decoding diff content: {other}"
                        )));
                    }
                }
            }
        }
    }

    /// Exercise `validate_outputs` through its Git and filesystem boundary.
    mod validate_outputs {
        use crate::checkout::test_support::cases;
        use proptest::{collection::vec, num::u8::ANY};
        proptest::proptest! {
            #![proptest_config(cases(3))]
            #[test] fn allows_only_preserved_seed_history(name in "item_[a-z ]{0,8}", bytes in vec(ANY,0..12)) {
                super::super::test_support::outputs(&name,&bytes);
            }
        }
    }

    mod batch_reader {
        mod drop {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup, BatchReader lifecycle, and pid check must succeed"
            )]
            use super::super::super::{BatchReader, CheckoutError, GitBlobId, capture, git};
            use crate::checkout::test_support::{Fixture, cases};
            use proptest::prelude::*;
            use rustix::io::Errno;
            use rustix::process::{Pid, test_kill_process};
            use std::io::Write as _;
            use std::process::{Command, Stdio};
            use std::sync::mpsc;
            use std::thread;
            use std::time::Duration;

            const MIN_PAYLOAD_KB: usize = 192;
            const MAX_PAYLOAD_KB: usize = 288;
            const MIN_SLEEP_SECS: u8 = 20;
            const MAX_SLEEP_SECS: u8 = 40;

            proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn kills_and_reaps_child_across_missing_pipe_variants(
                    sleep_secs in MIN_SLEEP_SECS..=MAX_SLEEP_SECS,
                ) {
                    let arg = sleep_secs.to_string();
                    for drop_stdin in [true, false] {
                        let child = Command::new("/bin/sleep")
                            .arg(&arg)
                            .stdin(if drop_stdin { Stdio::null() } else { Stdio::piped() })
                            .stdout(if drop_stdin { Stdio::piped() } else { Stdio::null() })
                            .stderr(Stdio::null())
                            .spawn()
                            .expect("spawn sleep with missing pipe");
                        let pid = Pid::from_raw(i32::try_from(child.id()).expect("pid fits i32"))
                            .expect("non-zero pid");
                        let result = BatchReader::from_child(child);
                        if drop_stdin {
                            prop_assert!(matches!(result, Err(CheckoutError::BatchStdinMissing)));
                        } else {
                            prop_assert!(matches!(result, Err(CheckoutError::BatchStdoutMissing)));
                        }
                        prop_assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
                    }
                }

                #[test]
                fn reaps_child_process_after_drop_in_fresh_checkout(
                    stem in "[a-z]{2,8}",
                    payload_kb in MIN_PAYLOAD_KB..=MAX_PAYLOAD_KB,
                ) {
                    let fixture = Fixture::create();
                    fixture.write(&format!("{stem}.txt"), b"seed");
                    let _tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let reader = BatchReader::spawn(&fixture.paths.root).expect("spawn");
                    let raw_pid = i32::try_from(reader.child.id()).expect("pid fits i32");
                    let pid = Pid::from_raw(raw_pid).expect("non-zero pid");
                    prop_assert_eq!(test_kill_process(pid), Ok(()));
                    drop(reader);
                    prop_assert_eq!(test_kill_process(pid), Err(Errno::SRCH));

                    let mut hash_child = git(&fixture.paths.root)
                        .args(["hash-object", "--literally", "-t", "tag", "-w", "--stdin"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .expect("spawn git hash-object");
                    let mut stdin = hash_child.stdin.take().expect("hash-object stdin");
                    stdin
                        .write_all(&vec![
                            b'y';
                            payload_kb
                                .checked_mul(1024)
                                .expect("payload size fits usize")
                        ])
                        .expect("write oversized tag payload");
                    drop(stdin);
                    let out = hash_child.wait_with_output().expect("reap hash-object");
                    prop_assert!(out.status.success());
                    let oid = GitBlobId::try_new(
                        String::from_utf8(out.stdout).expect("utf8 oid").trim().to_owned(),
                    )
                    .expect("valid oid");

                    let mut blocked = BatchReader::spawn(&fixture.paths.root).expect("spawn");
                    let blocked_pid = Pid::from_raw(
                        i32::try_from(blocked.child.id()).expect("pid fits i32"),
                    )
                    .expect("non-zero pid");
                    let header_rejected = matches!(
                        blocked.read_blob(&oid),
                        Err(CheckoutError::GitBlobHeader {
                            hash: _hash,
                            header: _header,
                        })
                    );
                    prop_assert!(header_rejected);
                    let (tx, rx) = mpsc::channel();
                    let dropper = thread::spawn(move || {
                        drop(blocked);
                        let _sent = tx.send(());
                    });
                    prop_assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
                    dropper.join().expect("dropper thread");
                    prop_assert_eq!(test_kill_process(blocked_pid), Err(Errno::SRCH));
                }
            }
        }
    }

    mod blob_store {
        mod close {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup and blob store lookup must succeed"
            )]
            use super::super::super::{BlobStore, TreeCache, capture};
            use crate::checkout::test_support::{Fixture, cases};
            use proptest::prelude::*;
            use std::path::Path;

            proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn clears_batch_handle_and_keeps_cached_bytes(payload in "[a-z0-9]{1,16}") {
                    let fixture = Fixture::create();
                    fixture.write("src/p.txt", payload.as_bytes());
                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                    let store = BlobStore::default();
                    prop_assert_eq!(
                        cache.blob(&store, Path::new("src/p.txt")).expect("read"),
                        Some(payload.as_bytes().to_vec())
                    );
                    prop_assert!(store.batch.borrow().is_some());
                    store.close();
                    prop_assert!(store.batch.borrow().is_none());
                    prop_assert_eq!(
                        cache.blob(&store, Path::new("src/p.txt")).expect("cached"),
                        Some(payload.into_bytes())
                    );
                    prop_assert!(store.batch.borrow().is_none());
                }
            }
        }
    }

    mod tree_cache {
        mod blob {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup and TreeCache::blob must succeed"
            )]
            use super::super::super::{BlobStore, CheckoutError, TreeCache, capture};
            use crate::checkout::test_support::{Fixture, cases};
            use crate::test_support::plain_git;
            use proptest::prelude::*;
            use std::io::Write as _;
            use std::os::unix::fs::symlink;
            use std::path::PathBuf;
            use std::process::Stdio;

            proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn reads_exact_captured_bytes_and_rejects_symlinks(
                    stem in "[a-z]{2,8}",
                    body in "[a-z0-9]{0,20}",
                ) {
                    let fixture = Fixture::create();
                    let rel = PathBuf::from(format!("src/{stem}.txt"));
                    let link_rel = PathBuf::from(format!("src/{stem}_link"));
                    fixture.write(&format!("src/{stem}.txt"), body.as_bytes());
                    symlink(format!("{stem}.txt"), fixture.paths.root.join(&link_rel))
                        .expect("symlink");
                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                    let store = BlobStore::default();
                    prop_assert_eq!(cache.blob(&store, &rel).expect("blob"), Some(body.into_bytes()));
                    prop_assert_eq!(
                        cache
                            .blob(&store, &PathBuf::from(format!("src/{stem}_absent.txt")))
                            .expect("absent"),
                        None
                    );
                    let err = cache.blob(&store, &link_rel).expect_err("symlink rejected");
                    let matched = matches!(
                        err,
                        CheckoutError::UnsupportedGitObject { path, oid }
                            if path == link_rel && oid == *tree.as_inner()
                    );
                    prop_assert!(matched);
                }

                #[test]
                fn rejects_invalid_relative_paths_and_unknown_tree_oid(
                    stem in "[a-z]{2,8}",
                ) {
                    let fixture = Fixture::create();
                    let rel = PathBuf::from(format!("src/{stem}.txt"));
                    fixture.write(&format!("src/{stem}.txt"), b"ok");
                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                    let store = BlobStore::default();
                    let escaped = PathBuf::from(format!("../{stem}.txt"));
                    for invalid in [PathBuf::new(), escaped] {
                        let err = cache
                            .blob(&store, &invalid)
                            .expect_err("invalid path must fail");
                        let matched = matches!(
                            err,
                            CheckoutError::ExpectedRelativeFile { path } if path == invalid
                        );
                        prop_assert!(matched);
                    }
                    let bad_cache = TreeCache::new(&fixture.paths.root, "0".repeat(40));
                    let err = bad_cache
                        .blob(&store, &rel)
                        .expect_err("unknown tree oid must fail");
                    let matched = matches!(
                        err,
                        CheckoutError::GitCommandFailed { command, stderr } if !command.is_empty() && !stderr.is_empty()
                    );
                    prop_assert!(matched);

                    let missing_oid = "1".repeat(40);
                    let mut mktree = plain_git()
                        .current_dir(&fixture.paths.root)
                        .args(["mktree", "--missing"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .spawn()
                        .expect("spawn mktree");
                    writeln!(
                        mktree.stdin.take().expect("mktree stdin"),
                        "100644 blob {missing_oid}\t{stem}_missing.txt"
                    )
                    .expect("write mktree entry");
                    let out = mktree.wait_with_output().expect("mktree output");
                    prop_assert!(out.status.success());
                    let dangling_tree = String::from_utf8(out.stdout)
                        .expect("utf8")
                        .trim()
                        .to_owned();
                    let dangling_cache = TreeCache::new(&fixture.paths.root, dangling_tree);
                    let blob_err = dangling_cache
                        .blob(&store, &PathBuf::from(format!("{stem}_missing.txt")))
                        .expect_err("missing blob object must fail store.read");
                    let is_header_err = matches!(
                        blob_err,
                        CheckoutError::GitBlobHeader { hash, header }
                        if hash.as_inner() == &missing_oid && header.contains("missing")
                    );
                    prop_assert!(is_header_err);
                }
            }
        }

        mod new {
            use super::super::super::TreeCache;
            use crate::checkout::test_support::cases;
            use proptest::prelude::*;
            use std::path::PathBuf;

            proptest! {
                #![proptest_config(cases(16))]
                #[test]
                fn stores_root_and_oid_with_uninitialized_entries(
                    dir in "[a-z]{2,8}",
                    oid in "[0-9a-f]{40}",
                ) {
                    let root = PathBuf::from(format!("/{dir}"));
                    let cache = TreeCache::new(&root, oid.clone());
                    prop_assert_eq!(cache.root, root.as_path());
                    prop_assert_eq!(cache.oid.as_str(), oid.as_str());
                    prop_assert!(cache.entries.get().is_none());
                }
            }
        }

        mod oid {
            use super::super::super::TreeCache;
            use crate::checkout::test_support::cases;
            use proptest::prelude::*;
            use std::path::Path;

            proptest! {
                #![proptest_config(cases(16))]
                #[test]
                fn returns_exact_bound_oid(oid in "[0-9a-f]{40}") {
                    let cache = TreeCache::new(Path::new("/repo"), oid.clone());
                    prop_assert_eq!(cache.oid(), oid.as_str());
                }
            }
        }

        mod regular_input_blob {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup and regular input check must succeed"
            )]
            use super::super::super::{BlobStore, CheckoutError, GitBlobId, TreeCache, capture};
            use crate::checkout::test_support::{Fixture, cases};
            use crate::test_support::plain_git;
            use proptest::prelude::*;
            use std::collections::HashSet;
            use std::fs;
            use std::io::{ErrorKind, Write as _};
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            use std::path::{Path, PathBuf};
            use std::process::Stdio;

            proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn returns_exact_git_oid_when_unchanged(body in "[a-z0-9]{1,16}") {
                    let fixture = Fixture::create();
                    let rel = PathBuf::from("src/input.txt");
                    let full = fixture.paths.root.join(&rel);
                    fixture.write("src/input.txt", body.as_bytes());
                    let out = plain_git()
                        .current_dir(&fixture.paths.root)
                        .args(["hash-object", "--"])
                        .arg(&full)
                        .output()
                        .expect("plain git hash-object");
                    prop_assert!(out.status.success());
                    let expected = GitBlobId::try_new(
                        String::from_utf8(out.stdout).expect("utf8").trim().to_owned(),
                    )
                    .expect("valid oid");

                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                    let store = BlobStore::default();
                    let mut dirs = HashSet::new();
                    prop_assert_eq!(
                        cache.regular_input_blob(&store, &rel, &mut dirs).expect("unchanged"),
                        Some(expected)
                    );
                }

                #[test]
                fn returns_none_when_executable_mode_changes(body in "[a-z0-9]{1,16}") {
                    let fixture = Fixture::create();
                    let rel = PathBuf::from("src/input.txt");
                    let full = fixture.paths.root.join(&rel);
                    fixture.write("src/input.txt", body.as_bytes());
                    let exec_rel = PathBuf::from("src/exec.sh");
                    let exec_full = fixture.paths.root.join(&exec_rel);
                    fixture.write("src/exec.sh", body.as_bytes());
                    fs::set_permissions(&exec_full, fs::Permissions::from_mode(0o755))
                        .expect("chmod initial executable");
                    let out = plain_git()
                        .current_dir(&fixture.paths.root)
                        .args(["hash-object", "--"])
                        .arg(&exec_full)
                        .output()
                        .expect("plain git hash-object");
                    prop_assert!(out.status.success());
                    let expected = GitBlobId::try_new(
                        String::from_utf8(out.stdout).expect("utf8").trim().to_owned(),
                    )
                    .expect("valid oid");

                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                    let store = BlobStore::default();
                    let mut dirs = HashSet::new();
                    prop_assert_eq!(
                        cache.regular_input_blob(&store, &exec_rel, &mut dirs).expect("unchanged exec"),
                        Some(expected)
                    );
                    fs::set_permissions(&exec_full, fs::Permissions::from_mode(0o644))
                        .expect("clear executable bit");
                    prop_assert_eq!(
                        cache.regular_input_blob(&store, &exec_rel, &mut dirs).expect("cleared exec"),
                        None
                    );
                    fs::set_permissions(&full, fs::Permissions::from_mode(0o755))
                        .expect("chmod executable");
                    prop_assert_eq!(
                        cache.regular_input_blob(&store, &rel, &mut dirs).expect("mode changed"),
                        None
                    );
                }

                #[test]
                fn returns_none_when_replaced_with_symlink(body in "[a-z0-9]{1,16}") {
                    let fixture = Fixture::create();
                    let rel = PathBuf::from("src/input.txt");
                    let full = fixture.paths.root.join(&rel);
                    fixture.write("src/input.txt", body.as_bytes());
                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                    let store = BlobStore::default();
                    let mut dirs = HashSet::new();
                    fixture.write("src/copy.txt", body.as_bytes());
                    fs::remove_file(&full).expect("remove regular file");
                    symlink("copy.txt", &full).expect("replace with symlink");
                    prop_assert_eq!(
                        cache.regular_input_blob(&store, &rel, &mut dirs).expect("symlinked"),
                        None
                    );
                }

                #[test]
                fn returns_none_when_parent_dir_is_symlinked(body in "[a-z0-9]{1,16}") {
                    let fixture = Fixture::create();
                    fixture.write("src/sub/nested.txt", body.as_bytes());
                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture nested");
                    let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                    let store = BlobStore::default();
                    fixture.write("src/real_sub/nested.txt", body.as_bytes());
                    fs::remove_dir_all(fixture.paths.root.join("src/sub")).expect("remove dir");
                    symlink("real_sub", fixture.paths.root.join("src/sub")).expect("symlink dir");
                    let mut dirs = HashSet::new();
                    prop_assert_eq!(
                        cache
                            .regular_input_blob(&store, Path::new("src/sub/nested.txt"), &mut dirs)
                            .expect("symlinked parent dir"),
                        None
                    );
                }

                #[test]
                fn returns_none_after_byte_modification(body in "[a-z0-9]{1,16}") {
                    let fixture = Fixture::create();
                    let rel = PathBuf::from("src/input.txt");
                    fixture.write("src/input.txt", body.as_bytes());
                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                    let store = BlobStore::default();
                    let mut dirs = HashSet::new();
                    fixture.write("src/input.txt", format!("{body}!").as_bytes());
                    prop_assert_eq!(
                        cache.regular_input_blob(&store, &rel, &mut dirs).expect("changed"),
                        None
                    );
                }

                #[test]
                fn returns_none_for_absent_or_symlink_entries_and_errors_for_unknown_tree(
                    stem in "[a-z]{2,8}",
                ) {
                    let fixture = Fixture::create();
                    fixture.write("src/input.txt", b"data");
                    let link_rel = PathBuf::from(format!("src/{stem}_link"));
                    symlink("input.txt", fixture.paths.root.join(&link_rel)).expect("symlink");
                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                    let store = BlobStore::default();
                    let mut dirs = HashSet::new();
                    prop_assert_eq!(
                        cache
                            .regular_input_blob(
                                &store,
                                &PathBuf::from(format!("src/{stem}_missing.txt")),
                                &mut dirs,
                            )
                            .expect("absent"),
                        None
                    );
                    prop_assert_eq!(
                        cache
                            .regular_input_blob(&store, &link_rel, &mut dirs)
                            .expect("symlink"),
                        None
                    );
                    let bad_cache = TreeCache::new(&fixture.paths.root, "0".repeat(40));
                    let err = bad_cache
                        .regular_input_blob(&store, Path::new("src/input.txt"), &mut dirs)
                        .expect_err("unknown tree oid must fail");
                    let matched = matches!(
                        err,
                        CheckoutError::GitCommandFailed { command, stderr } if !command.is_empty() && !stderr.is_empty()
                    );
                    prop_assert!(matched);

                    fs::remove_file(fixture.paths.root.join("src/input.txt"))
                        .expect("remove captured file");
                    let deleted_err = cache
                        .regular_input_blob(&store, Path::new("src/input.txt"), &mut dirs)
                        .expect_err("deleted captured file returns io NotFound");
                    let is_not_found = matches!(
                        deleted_err,
                        CheckoutError::Io(io_err) if io_err.kind() == ErrorKind::NotFound
                    );
                    prop_assert!(is_not_found);
                }

                #[test]
                fn errors_when_captured_regular_blob_object_is_missing(stem in "[a-z]{2,8}") {
                    let fixture = Fixture::create();
                    let rel = PathBuf::from(format!("{stem}.txt"));
                    fixture.write(&format!("{stem}.txt"), b"hello\n");
                    let missing_oid = "1".repeat(40);
                    let mut mktree = plain_git()
                        .current_dir(&fixture.paths.root)
                        .args(["mktree", "--missing"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .spawn()
                        .expect("spawn mktree");
                    writeln!(
                        mktree.stdin.take().expect("mktree stdin"),
                        "100644 blob {missing_oid}\t{stem}.txt"
                    )
                    .expect("write mktree entry");
                    let out = mktree.wait_with_output().expect("mktree output");
                    prop_assert!(out.status.success());
                    let dangling_tree = String::from_utf8(out.stdout)
                        .expect("utf8")
                        .trim()
                        .to_owned();
                    let cache = TreeCache::new(&fixture.paths.root, dangling_tree);
                    let store = BlobStore::default();
                    let mut dirs = HashSet::new();
                    let err = cache
                        .regular_input_blob(&store, &rel, &mut dirs)
                        .expect_err("missing captured blob must fail store.read");
                    let is_header = matches!(
                        err,
                        CheckoutError::GitBlobHeader { hash, header }
                            if hash.as_inner() == &missing_oid && header.contains("missing")
                    );
                    prop_assert!(is_header);
                }
            }
        }

        mod symlink_input_matches {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup and symlink check must succeed"
            )]
            use super::super::super::{BlobStore, CheckoutError, TreeCache, capture};
            use crate::checkout::test_support::{Fixture, cases};
            use crate::test_support::plain_git;
            use proptest::prelude::*;
            use std::fs;
            use std::io::{ErrorKind, Write as _};
            use std::os::unix::fs::symlink;
            use std::path::PathBuf;
            use std::process::Stdio;

            proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn matches_captured_target_and_rejects_retarget(target in "[a-z]{2,8}\\.txt") {
                    let fixture = Fixture::create();
                    fixture.write(&format!("src/{target}"), b"body");
                    let link_path = fixture.paths.root.join("src/sym");
                    symlink(&target, &link_path).expect("symlink");
                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let cache = TreeCache::new(&fixture.paths.root, tree.as_inner().to_owned());
                    let store = BlobStore::default();
                    let sym_rel = PathBuf::from("src/sym");
                    let reg_rel = PathBuf::from(format!("src/{target}"));
                    prop_assert!(cache.symlink_input_matches(&store, &sym_rel).expect("match"));
                    prop_assert!(!cache.symlink_input_matches(&store, &reg_rel).expect("regular"));

                    fs::remove_file(&link_path).expect("remove old link");
                    symlink(format!("alt_{target}"), &link_path).expect("retarget");
                    prop_assert!(
                        !cache.symlink_input_matches(&store, &sym_rel).expect("retargeted")
                    );

                    fs::remove_file(&link_path).expect("remove retargeted link");
                    fs::write(&link_path, target.as_bytes())
                        .expect("replace symlink with regular file");
                    prop_assert!(
                        !cache
                            .symlink_input_matches(&store, &sym_rel)
                            .expect("regular file replacing symlink")
                    );

                    fs::remove_file(&link_path).expect("remove replaced symlink path");
                    let missing_err = cache
                        .symlink_input_matches(&store, &sym_rel)
                        .expect_err("deleted captured symlink returns io NotFound");
                    let is_not_found = matches!(
                        missing_err,
                        CheckoutError::Io(io_err) if io_err.kind() == ErrorKind::NotFound
                    );
                    prop_assert!(is_not_found);
                }

                #[test]
                fn errors_for_non_existent_tree_oid(stem in "[a-z]{2,8}") {
                    let fixture = Fixture::create();
                    let bad_cache = TreeCache::new(&fixture.paths.root, "0".repeat(40));
                    let store = BlobStore::default();
                    let err = bad_cache
                        .symlink_input_matches(&store, &PathBuf::from(format!("src/{stem}")))
                        .expect_err("unknown tree oid must fail");
                    let matched = matches!(
                        err,
                        CheckoutError::GitCommandFailed { command, stderr } if !command.is_empty() && !stderr.is_empty()
                    );
                    prop_assert!(matched);
                }

                #[test]
                fn errors_when_captured_symlink_blob_object_is_missing(stem in "[a-z]{2,8}") {
                    let fixture = Fixture::create();
                    let rel = PathBuf::from(format!("{stem}_link"));
                    symlink("target.txt", fixture.paths.root.join(&rel)).expect("symlink");
                    let missing_oid = "1".repeat(40);
                    let mut mktree = plain_git()
                        .current_dir(&fixture.paths.root)
                        .args(["mktree", "--missing"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .spawn()
                        .expect("spawn mktree");
                    writeln!(
                        mktree.stdin.take().expect("mktree stdin"),
                        "120000 blob {missing_oid}\t{stem}_link"
                    )
                    .expect("write mktree entry");
                    let out = mktree.wait_with_output().expect("mktree output");
                    prop_assert!(out.status.success());
                    let dangling_tree = String::from_utf8(out.stdout)
                        .expect("utf8")
                        .trim()
                        .to_owned();
                    let cache = TreeCache::new(&fixture.paths.root, dangling_tree);
                    let store = BlobStore::default();
                    let err = cache
                        .symlink_input_matches(&store, &rel)
                        .expect_err("missing symlink blob must fail store.read");
                    let is_header = matches!(
                        err,
                        CheckoutError::GitBlobHeader { hash, header }
                            if hash.as_inner() == &missing_oid && header.contains("missing")
                    );
                    prop_assert!(is_header);
                }
            }
        }
    }

    mod working_cache {
        mod identified_blob {
            #![expect(
                clippy::expect_used,
                reason = "git fixture setup and working cache lookup must succeed"
            )]
            use super::super::super::{
                BlobStore, CheckoutError, GitBlobId, GitTreeId, WorkingCache, capture,
            };
            use crate::checkout::test_support::{Fixture, cases};
            use crate::test_support::{plain_git, write_test_executable};
            use proptest::prelude::*;
            use std::env;
            use std::io::Write as _;
            use std::os::unix::fs::symlink;
            use std::path::{Path, PathBuf};
            use std::process::{Command, Stdio};

            const MALFORMED_SELF_TEST: &str = "checkout::git::tests::working_cache::identified_blob::rejects_malformed_ls_tree_record";

            proptest! {
                #![proptest_config(cases(2))]
                #[test]
                fn agrees_with_independent_git_hash_object_caches_and_rejects_symlinks(
                    body in "[a-z0-9]{0,20}",
                ) {
                    let fixture = Fixture::create();
                    let full = fixture.paths.root.join("src/w.txt");
                    fixture.write("src/w.txt", body.as_bytes());
                    symlink("w.txt", fixture.paths.root.join("src/sym.txt")).expect("symlink");
                    let out = plain_git()
                        .current_dir(&fixture.paths.root)
                        .args(["hash-object", "--"])
                        .arg(&full)
                        .output()
                        .expect("plain git hash-object");
                    prop_assert!(out.status.success());
                    let expected = GitBlobId::try_new(
                        String::from_utf8(out.stdout).expect("utf8").trim().to_owned(),
                    )
                    .expect("valid oid");
                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let store = BlobStore::default();
                    let cache = WorkingCache::default();
                    let expected_pair = Some((expected, body.into_bytes()));
                    prop_assert_eq!(
                        &cache
                            .identified_blob(&fixture.paths.root, &tree, &store, Path::new("src/w.txt"))
                            .expect("first lookup"),
                        &expected_pair
                    );
                    prop_assert_eq!(
                        &cache
                            .identified_blob(&fixture.paths.root, &tree, &store, Path::new("src/w.txt"))
                            .expect("cached lookup"),
                        &expected_pair
                    );
                    prop_assert_eq!(
                        cache
                            .identified_blob(
                                &fixture.paths.root,
                                &tree,
                                &store,
                                Path::new("src/absent.txt"),
                            )
                            .expect("absent lookup"),
                        None
                    );
                    let err = cache
                        .identified_blob(
                            &fixture.paths.root,
                            &tree,
                            &store,
                            Path::new("src/sym.txt"),
                        )
                        .expect_err("symlink rejected");
                    let is_unsupported = matches!(
                        err,
                        CheckoutError::UnsupportedGitObject { path, oid }
                            if path == Path::new("src/sym.txt") && oid == *tree.as_inner()
                    );
                    prop_assert!(is_unsupported);
                }

                #[test]
                fn rejects_invalid_relative_paths_and_unknown_tree_oid(
                    stem in "[a-z]{2,8}",
                ) {
                    let fixture = Fixture::create();
                    fixture.write("src/w.txt", b"ok");
                    let tree = capture(&fixture.paths, |_, _| ()).expect("capture");
                    let store = BlobStore::default();
                    let cache = WorkingCache::default();
                    let escaped = PathBuf::from(format!("../{stem}.txt"));
                    for invalid in [PathBuf::new(), escaped] {
                        let err = cache
                            .identified_blob(&fixture.paths.root, &tree, &store, &invalid)
                            .expect_err("invalid path must fail");
                        let matched = matches!(
                            err,
                            CheckoutError::ExpectedRelativeFile { path } if path == invalid
                        );
                        prop_assert!(matched);
                    }
                    let bad_tree = GitTreeId::try_new("0".repeat(40)).expect("valid zero tree");
                    let err = cache
                        .identified_blob(
                            &fixture.paths.root,
                            &bad_tree,
                            &store,
                            Path::new("src/w.txt"),
                        )
                        .expect_err("unknown tree oid must fail");
                    let matched = matches!(
                        err,
                        CheckoutError::GitCommandFailed { command, stderr } if !command.is_empty() && !stderr.is_empty()
                    );
                    prop_assert!(matched);

                    let missing_oid = "1".repeat(40);
                    let mut mktree = plain_git()
                        .current_dir(&fixture.paths.root)
                        .args(["mktree", "--missing"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .spawn()
                        .expect("spawn mktree");
                    writeln!(
                        mktree.stdin.take().expect("mktree stdin"),
                        "100644 blob {missing_oid}\t{stem}_missing.txt"
                    )
                    .expect("write mktree entry");
                    let out = mktree.wait_with_output().expect("mktree output");
                    prop_assert!(out.status.success());
                    let dangling_tree = GitTreeId::try_new(
                        String::from_utf8(out.stdout)
                            .expect("utf8")
                            .trim()
                            .to_owned(),
                    )
                    .expect("valid dangling tree");
                    let dangling_cache = WorkingCache::default();
                    let blob_err = dangling_cache
                        .identified_blob(
                            &fixture.paths.root,
                            &dangling_tree,
                            &store,
                            &PathBuf::from(format!("{stem}_missing.txt")),
                        )
                        .expect_err("missing blob object must fail store.read");
                    let is_header_err = matches!(
                        blob_err,
                        CheckoutError::GitBlobHeader { hash, header }
                        if hash.as_inner() == &missing_oid && header.contains("missing")
                    );
                    prop_assert!(is_header_err);
                }

                #[test]
                fn rejects_malformed_ls_tree_record(stem in "[a-z]{2,8}") {
                    let dir = tempfile::tempdir().expect("tempdir");
                    write_test_executable(
                        &dir.path().join("git"),
                        &format!("#!/bin/sh\nprintf '{stem}-no-tab\\0'\n"),
                    )
                    .expect("write fake git");
                    let out = Command::new(env::current_exe().expect("test binary"))
                        .args(["--exact", MALFORMED_SELF_TEST])
                        .env("PATH", dir.path())
                        .env("RTI_TEST_WC_MALFORMED_ROOT", dir.path())
                        .output()
                        .expect("run malformed ls-tree probe");
                    prop_assert!(
                        out.status.success(),
                        "malformed ls-tree probe failed: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
                }
            }
        }
    }

    mod hash_object {
        #![expect(
            clippy::expect_used,
            reason = "git fixture setup and hash_object must succeed"
        )]
        use super::super::{CheckoutError, hash_object};
        use crate::checkout::test_support::{Fixture, cases};
        use crate::test_support::{plain_git, write_test_executable};
        use proptest::prelude::*;
        use std::env;
        use std::process::Command;

        const SELF_TEST: &str = "checkout::git::tests::hash_object::rejects_empty_invalid_utf8_and_malformed_oid_stdout_from_git";

        proptest! {
            #![proptest_config(cases(3))]
            #[test]
            fn matches_independent_git_hash_object_and_changes_on_edit(body in "[a-z0-9]{0,24}") {
                let fixture = Fixture::create();
                let path = fixture.paths.root.join("a.txt");
                fixture.write("a.txt", body.as_bytes());
                let actual = hash_object(&fixture.paths.root, &path).expect("hash_object");
                let out = plain_git()
                    .current_dir(&fixture.paths.root)
                    .args(["hash-object", "--"])
                    .arg(&path)
                    .output()
                    .expect("plain git hash-object");
                prop_assert!(out.status.success());
                let expected = String::from_utf8(out.stdout).expect("utf8");
                prop_assert_eq!(actual.as_inner(), expected.trim());

                fixture.write("a.txt", format!("{body}!").as_bytes());
                let altered = hash_object(&fixture.paths.root, &path).expect("altered");
                prop_assert_ne!(altered, actual);

                let missing_err =
                    hash_object(&fixture.paths.root, &fixture.paths.root.join("missing.txt"))
                        .expect_err("nonexistent file fails git hash-object");
                let is_cmd_err = matches!(
                    missing_err,
                    CheckoutError::GitCommandFailed { command, stderr }
                        if !command.is_empty() && !stderr.is_empty()
                );
                prop_assert!(is_cmd_err);
            }

            #[test]
            fn rejects_empty_invalid_utf8_and_malformed_oid_stdout_from_git(stem in "[a-z]{2,8}") {
                for (mode, script) in [
                    ("empty", "#!/bin/sh\nexit 0\n"),
                    ("utf8", "#!/bin/sh\nprintf '\\377\\n'\n"),
                    ("malformed", "#!/bin/sh\nprintf 'not-a-valid-oid\\n'\n"),
                ] {
                    let dir = tempfile::tempdir().expect("tempdir");
                    write_test_executable(&dir.path().join("git"), script).expect("write fake git");
                    let target = dir.path().join(format!("{stem}.txt"));
                    let out = Command::new(env::current_exe().expect("test binary"))
                        .args(["--exact", SELF_TEST])
                        .env("PATH", dir.path())
                        .env("RTI_TEST_HASH_OBJECT_MODE", mode)
                        .env("RTI_TEST_HASH_OBJECT_ROOT", dir.path())
                        .env("RTI_TEST_HASH_OBJECT_FILE", &target)
                        .output()
                        .expect("run hash_object subprocess probe");
                    prop_assert!(
                        out.status.success(),
                        "hash_object {mode} probe failed: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
                }
            }
        }
    }

    mod nested_target_dirs {
        #![expect(
            clippy::expect_used,
            reason = "git fixture setup and nested target discovery must succeed"
        )]
        use super::super::{CheckoutError, nested_target_dirs};
        use crate::checkout::test_support::{Fixture, cases};
        use proptest::prelude::*;
        use std::collections::BTreeSet;
        use std::fs;
        use std::path::PathBuf;

        proptest! {
            #![proptest_config(cases(2))]
            #[test]
            fn returns_exact_nested_target_set_excluding_non_ignored_target_dir(
                pkg in "[a-z]{2,8}",
            ) {
                let fixture = Fixture::create();
                fixture.write(".gitignore", b"");
                fixture.write(&format!("pkgs/{pkg}/Cargo.toml"), b"[package]\n");
                fixture.write(&format!("target/{pkg}/Cargo.toml"), b"[package]\n");
                let dirs = nested_target_dirs(&fixture.paths.root).expect("nested");
                let expected = BTreeSet::from([PathBuf::from(format!("pkgs/{pkg}/target"))]);
                prop_assert_eq!(dirs, expected);

                let non_git = tempfile::tempdir().expect("non-git dir");
                fs::write(non_git.path().join(".git"), b"gitdir: /nonexistent\n")
                    .expect("write invalid gitdir marker");
                let err = nested_target_dirs(non_git.path()).expect_err("non-git dir must fail");
                let is_cmd_err = matches!(
                    err,
                    CheckoutError::GitCommandFailed { command, stderr }
                        if !command.is_empty() && !stderr.is_empty()
                );
                prop_assert!(is_cmd_err);
            }
        }
    }

    mod hash_objects_batch {
        #![expect(
            clippy::expect_used,
            reason = "git fixture setup and batch hashing must succeed"
        )]
        use super::super::{CheckoutError, git, hash_objects_batch};
        use crate::checkout::test_support::{Fixture, cases};
        use crate::test_support::{plain_git, write_test_executable};
        use proptest::prelude::*;
        use std::env;
        use std::process::Command;

        const MISMATCH_PROBE: &str =
            "checkout::git::test_support::assert_count_mismatch_from_truncated_git";
        const BLANK_ROW_PROBE: &str =
            "checkout::git::test_support::assert_count_mismatch_from_blank_row_git";
        const UTF8_PROBE: &str = "checkout::git::test_support::assert_invalid_utf8_from_batch_git";
        const MALFORMED_OID_PROBE: &str =
            "checkout::git::test_support::assert_malformed_oid_from_batch_git";
        const SPAWN_PROBE: &str =
            "checkout::git::test_support::assert_spawn_failure_when_git_missing";

        proptest! {
            #![proptest_config(cases(3))]
            #[test]
            fn agrees_with_independent_git_hash_object(
                first in "[a-z0-9]{0,16}",
                second in "[a-z0-9]{0,16}",
            ) {
                let fixture = Fixture::create();
                prop_assert_eq!(
                    hash_objects_batch(&fixture.paths.root, &[]).expect("empty batch"),
                    Vec::new()
                );
                let first_path = fixture.paths.root.join("first.txt");
                let second_path = fixture.paths.root.join("second.txt");
                fixture.write("first.txt", first.as_bytes());
                fixture.write("second.txt", second.as_bytes());
                let batch = hash_objects_batch(
                    &fixture.paths.root,
                    &[first_path.clone(), second_path.clone()],
                )
                .expect("batch");
                let mut expected = Vec::new();
                for path in [&first_path, &second_path] {
                    let out = plain_git()
                        .current_dir(&fixture.paths.root)
                        .args(["hash-object", "--"])
                        .arg(path)
                        .output()
                        .expect("plain git hash-object");
                    prop_assert!(out.status.success());
                    expected.push(String::from_utf8(out.stdout).expect("utf8").trim().to_owned());
                }
                let actual: Vec<String> =
                    batch.into_iter().map(|oid| oid.as_inner().to_owned()).collect();
                prop_assert_eq!(actual, expected);

                let missing_plain = hash_objects_batch(
                    &fixture.paths.root,
                    &[fixture.paths.root.join(format!("missing_{first}.txt"))],
                )
                .expect_err("missing plain path uses stdin-paths");
                let is_batch_err = matches!(
                    missing_plain,
                    CheckoutError::GitHashBatchFailed { stderr } if !stderr.is_empty()
                );
                prop_assert!(is_batch_err);

                for ch in ['\n', '\r', '"', '\\'] {
                    let special = fixture.paths.root.join(format!("missing_{first}{ch}.txt"));
                    let expected_cmd = format!(
                        "{:?}",
                        git(&fixture.paths.root)
                            .args(["hash-object", "--"])
                            .arg(&special)
                    );
                    let err = hash_objects_batch(&fixture.paths.root, &[special])
                        .expect_err("missing special path uses single fallback");
                    let is_single_err = matches!(
                        err,
                        CheckoutError::GitCommandFailed { command, stderr }
                            if command == expected_cmd && !stderr.is_empty()
                    );
                    prop_assert!(is_single_err);
                }
            }

            #[test]
            fn reports_count_mismatch_for_generated_paths_when_git_truncates_output(
                first_name in "a_[a-z]{1,6}\\.txt",
                second_name in "b_[a-z]{1,6}\\.txt",
            ) {
                let exe = env::current_exe().expect("test binary");
                let dir = tempfile::tempdir().expect("tempdir");
                let fake_git = dir.path().join("git");
                write_test_executable(
                    &fake_git,
                    "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'ce013625030ba8dba906f756967f9e9ca394464a\\n'\n",
                )
                .expect("write fake git");
                let out = Command::new(&exe)
                    .args(["--exact", MISMATCH_PROBE, "--ignored"])
                    .env("PATH", dir.path())
                    .env("RTI_TEST_HASH_ROOT", dir.path())
                    .env("RTI_TEST_HASH_A", &first_name)
                    .env("RTI_TEST_HASH_B", &second_name)
                    .output()
                    .expect("run count mismatch probe");
                prop_assert!(
                    out.status.success(),
                    "mismatch probe failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }

            #[test]
            fn reports_count_mismatch_for_generated_paths_when_git_emits_blank_row(
                first_name in "a_[a-z]{1,6}\\.txt",
                second_name in "b_[a-z]{1,6}\\.txt",
            ) {
                let exe = env::current_exe().expect("test binary");
                let dir = tempfile::tempdir().expect("tempdir");
                let fake_git = dir.path().join("git");
                write_test_executable(
                    &fake_git,
                    "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'ce013625030ba8dba906f756967f9e9ca394464a\\n\\n'\n",
                )
                .expect("write fake git");
                let out = Command::new(&exe)
                    .args(["--exact", BLANK_ROW_PROBE, "--ignored"])
                    .env("PATH", dir.path())
                    .env("RTI_TEST_HASH_ROOT", dir.path())
                    .env("RTI_TEST_HASH_A", &first_name)
                    .env("RTI_TEST_HASH_B", &second_name)
                    .output()
                    .expect("run blank row probe");
                prop_assert!(
                    out.status.success(),
                    "blank row probe failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }

            #[test]
            fn rejects_invalid_utf8_and_malformed_oid_for_generated_paths(
                first_name in "a_[a-z]{1,6}\\.txt",
                second_name in "b_[a-z]{1,6}\\.txt",
            ) {
                let exe = env::current_exe().expect("test binary");
                for (probe, script) in [
                    (
                        UTF8_PROBE,
                        "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'ce013625030ba8dba906f756967f9e9ca394464a\\n\\377\\n'\n",
                    ),
                    (
                        MALFORMED_OID_PROBE,
                        "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'ce013625030ba8dba906f756967f9e9ca394464a\\nnot-a-valid-oid\\n'\n",
                    ),
                ] {
                    let dir = tempfile::tempdir().expect("tempdir");
                    write_test_executable(&dir.path().join("git"), script)
                        .expect("write fake git");
                    let out = Command::new(&exe)
                        .args(["--exact", probe, "--ignored"])
                        .env("PATH", dir.path())
                        .env("RTI_TEST_HASH_ROOT", dir.path())
                        .env("RTI_TEST_HASH_A", &first_name)
                        .env("RTI_TEST_HASH_B", &second_name)
                        .output()
                        .expect("run batch error probe");
                    prop_assert!(
                        out.status.success(),
                        "{probe} failed: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
                }
            }

            #[test]
            fn reports_io_not_found_when_git_binary_is_absent(name in "a_[a-z]{1,6}\\.txt") {
                let empty_path = tempfile::tempdir().expect("empty path dir");
                let out = Command::new(env::current_exe().expect("test binary"))
                    .args(["--exact", SPAWN_PROBE, "--ignored"])
                    .env("PATH", empty_path.path())
                    .env("RTI_TEST_HASH_ROOT", empty_path.path())
                    .env("RTI_TEST_HASH_A", &name)
                    .output()
                    .expect("run missing git probe");
                prop_assert!(
                    out.status.success(),
                    "missing git probe failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                prop_assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            }
        }
    }
}
