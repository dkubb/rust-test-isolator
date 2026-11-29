//! Append-only event receipts from the supervisor and mutation workers.

#![cfg_attr(
    test,
    expect(
        clippy::self_named_module_files,
        reason = "the event implementation and its test directory share a module name"
    )
)]
#![expect(
    clippy::question_mark_used,
    reason = "journal errors propagate to the run without losing their I/O kind"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "journal operations follow the run lifecycle"
)]

extern crate alloc;

use crate::Journal;
use alloc::string::String;
use core::fmt::{self, Debug, Formatter};
use serde::Serialize;
use serde_json::Value;
use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Run header, always the first entry.
const START: &str = "run_started";
/// File path and source identity validated by this module.
#[derive(Clone, Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "only the public handle may name this private record"
)]
pub(super) struct Identity {
    /// File shared by this run and its subprocesses.
    path: PathBuf,
    /// Identity of the run directory.
    run: String,
    /// Content identity captured at the beginning of the run.
    working_tree: String,
}

impl Debug for Journal {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Journal")
            .field("path", &self.identity.path)
            .field("run", &self.identity.run)
            .field("working_tree", &self.identity.working_tree)
            .finish()
    }
}

/// On-disk representation of one completed activity.
#[derive(Debug, serde::Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    /// Contiguous ordinal assigned under the journal lock.
    sequence: u64,
    /// Wall clock time in milliseconds since the Unix epoch.
    unix_millis: u64,
    /// Identity of the run directory.
    run: String,
    /// Content identity captured at the beginning of the run.
    working_tree: String,
    /// Activity reported by the caller or a built-in lifecycle event.
    kind: String,
    /// Mutation ID for an activity scoped to a single mutation.
    mutant: Option<String>,
    /// Recorded inputs, observations or terminal results.
    details: Value,
}

/// Marks an inconsistent event stream or a malformed report.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[expect(
    clippy::missing_inline_in_public_items,
    reason = "file I/O dominates these public operations"
)]
impl Journal {
    /// Creates the journal in an existing run directory and records its source tree.
    ///
    /// # Errors
    /// Returns an error for an existing journal, an invalid identity or an I/O failure.
    pub fn create(run_dir: &Path, working_tree: &str) -> io::Result<Self> {
        if working_tree.trim().is_empty() {
            return Err(invalid("missing working tree"));
        }
        let journal = Self {
            identity: Identity {
                path: run_dir.join("events.jsonl"),
                run: run_dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.trim().is_empty())
                    .ok_or_else(|| invalid("run directory needs a nonempty UTF-8 name"))?
                    .to_owned(),
                working_tree: working_tree.to_owned(),
            },
        };
        if journal.identity.path.symlink_metadata().is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let mut header =
            tempfile::Builder::new().make_in(run_dir, |path| File::create_new(path))?;
        journal.append(header.as_file_mut(), 0, START, None, &Value::Null)?;
        header.as_file().sync_data()?;
        header.persist_noclobber(&journal.identity.path)?;
        Ok(journal)
    }

    /// Writes a single newline-terminated JSON record before releasing the caller’s lock.
    fn append(
        &self,
        file: &mut File,
        sequence: u64,
        kind: &str,
        mutant: Option<&str>,
        details: &Value,
    ) -> io::Result<()> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let entry = Entry {
            sequence,
            unix_millis: u64::try_from(elapsed.as_millis()).map_err(io::Error::other)?,
            run: self.identity.run.clone(),
            working_tree: self.identity.working_tree.clone(),
            kind: kind.to_owned(),
            mutant: mutant.map(str::to_owned),
            details: details.clone(),
        };
        let mut bytes = serde_json::to_vec(&entry)?;
        bytes.push(b'\n');
        file.write_all(&bytes)
    }
}

#[cfg(test)]
mod proptests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
