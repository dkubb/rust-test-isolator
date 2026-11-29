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

/// Decode exactly one complete JSON Lines record while preserving underlying read errors.
fn decode_entry(line: &str) -> io::Result<Entry> {
    if !line.ends_with('\n') {
        return Err(invalid("truncated journal entry"));
    }
    let object: serde_json::Value = serde_json::from_str(line)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if object.get("mutant").is_none() {
        return Err(invalid("missing field `mutant`"));
    }
    serde_json::from_str(line).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Marks an inconsistent event stream or a malformed report.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Uses the directory name as the shared parent/child run identity.
fn run_name(directory: &Path) -> io::Result<&str> {
    directory
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| invalid("run directory needs a nonempty UTF-8 name"))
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
                run: run_name(run_dir)?.to_owned(),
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

    /// Joins an existing run, e.g. from a worker subprocess.
    ///
    /// # Errors
    /// Returns an error if the run header is missing, inconsistent or unreadable.
    pub fn open(run_dir: &Path, expected_tree: &str) -> io::Result<Self> {
        use std::io::{BufRead as _, BufReader};

        let run = run_name(run_dir)?;
        let path = run_dir.join("events.jsonl");
        let file = File::open(&path)?;
        file.lock_shared()?;
        let mut header = String::new();
        BufReader::new(&file).read_line(&mut header)?;
        let entry = decode_entry(&header)?;
        if entry.kind != START
            || entry.sequence != 0
            || entry.run != run
            || entry.working_tree.trim().is_empty()
            || entry.mutant.is_some()
            || !entry.details.is_null()
        {
            return Err(invalid("invalid run header"));
        }
        if entry.working_tree != expected_tree {
            return Err(invalid("journal source differs from the expected tree"));
        }
        Ok(Self {
            identity: Identity {
                path,
                run: entry.run,
                working_tree: entry.working_tree,
            },
        })
    }
    /// Appends a timestamped activity and any evidence collected.
    ///
    /// Checks the supplied receipt and the end of the journal. The producer records one
    /// restoration before each mutant verdict and emits each run-wide receipt once.
    ///
    /// # Errors
    /// Returns an error for reserved event names, completed runs or persistence failures.
    pub fn record(&self, kind: &str, mutant: Option<&str>, details: &Value) -> io::Result<()> {
        use serde::Deserialize as _;

        if kind.trim().is_empty() || matches!(kind, START | "mutant_result" | "run_finished") {
            return Err(invalid("invalid activity name"));
        }
        if mutant.is_some_and(|id| id.trim().is_empty()) {
            return Err(invalid("empty mutation identity"));
        }
        match kind {
            "restored" | "mutant_verdict" if mutant.is_none() => Err(invalid("missing mutant ID")),
            "mutant_verdict" => {
                if details.get("id").and_then(Value::as_str) != mutant {
                    return Err(invalid("mismatched oracle verdict"));
                }
                let supplied = details
                    .get("evidence")
                    .ok_or_else(|| invalid("missing oracle evidence"))?;
                let evidence = crate::CheckEvidence::deserialize(supplied)?;
                let (outcome, suites) = evidence.report_labels();
                if details
                    .get("outcome")
                    .is_some_and(|tag| tag.as_str() != Some(outcome))
                {
                    return Err(invalid("outcome label disagrees with oracle evidence"));
                }
                if details
                    .get("unit")
                    .map(crate::UnitOutcome::deserialize)
                    .transpose()?
                    .is_some_and(|unit| Some(unit) != suites.map(|(expected, _)| expected))
                {
                    return Err(invalid("unit label disagrees with oracle evidence"));
                }
                if details
                    .get("property")
                    .map(crate::PropertyOutcome::deserialize)
                    .transpose()?
                    .is_some_and(|property| Some(property) != suites.map(|(_, expected)| expected))
                {
                    return Err(invalid("property label disagrees with oracle evidence"));
                }
                if details
                    .get("closed")
                    .is_some_and(|claim| claim.as_bool() != Some(evidence.closed()))
                {
                    return Err(invalid("oracle closure disagrees with its evidence"));
                }
                match details.get("detail") {
                    Some(witness)
                        if witness.as_str().is_some_and(|text| !text.trim().is_empty()) =>
                    {
                        Ok(())
                    }
                    Some(witness)
                        if witness.as_object().is_some_and(|fields| !fields.is_empty()) =>
                    {
                        Ok(())
                    }
                    Some(witness)
                        if matches!(evidence, crate::CheckEvidence::Structure)
                            && witness.as_array().is_some_and(|diagnostics| {
                                !diagnostics.is_empty()
                                    && diagnostics.iter().all(|entry| {
                                        entry.as_object().is_some_and(|record| !record.is_empty())
                                    })
                            }) =>
                    {
                        Ok(())
                    }
                    _ => Err(invalid("missing oracle witness")),
                }
            }
            "source_superseded" | "foundation_passed" if mutant.is_some() => {
                Err(invalid("mutant-scoped run receipt"))
            }
            "source_superseded" if details.as_str().is_none_or(|text| text.trim().is_empty()) => {
                Err(invalid("missing supersession diagnostic"))
            }
            "foundation_passed" => {
                let checks = details
                    .as_array()
                    .filter(|checks| !checks.is_empty())
                    .ok_or_else(|| invalid("empty foundation receipt"))?;
                if checks
                    .iter()
                    .any(|check| check.as_str().is_none_or(|name| name.trim().is_empty()))
                {
                    return Err(invalid("invalid foundation check name"));
                }
                Ok(())
            }
            _ => Ok(()),
        }?;
        let (mut file, sequence) = self.writer()?;
        self.append(&mut file, sequence, kind, mutant, details)
    }

    /// Binds an entry to this run, source and physical header position.
    fn check_entry(&self, entry: &Entry, first: bool) -> io::Result<()> {
        let valid_activity = match (first, entry.kind.as_str()) {
            (true, START) => entry.mutant.is_none() && entry.details.is_null(),
            (true, _) | (_, START | "") => false,
            (_, _) => {
                !entry.kind.trim().is_empty()
                    && entry
                        .mutant
                        .as_deref()
                        .is_none_or(|id| !id.trim().is_empty())
            }
        };
        if first == (entry.sequence == 0)
            && entry.run == self.identity.run
            && entry.working_tree == self.identity.working_tree
            && valid_activity
        {
            Ok(())
        } else {
            Err(invalid("inconsistent journal sequence or identity"))
        }
    }

    /// Acquires the exclusive lock and reads the previous event under that lock.
    fn writer(&self) -> io::Result<(File, u64)> {
        use std::fs::OpenOptions;
        use std::io::{BufRead as _, BufReader, Seek as _};

        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&self.identity.path)?;
        file.lock()?;
        let length = file.metadata()?.len();
        let (offset, tail) = last_entry(&mut file, length)?;
        self.check_entry(&tail, offset == 0)?;
        if matches!(tail.kind.as_str(), "run_finished" | "mutant_result") {
            return Err(invalid("run already finishing or finished"));
        }
        if offset != 0 {
            let (previous_offset, previous) = last_entry(&mut file, offset)?;
            self.check_entry(&previous, previous_offset == 0)?;
            if matches!(previous.kind.as_str(), "run_finished" | "mutant_result")
                || tail.sequence != next(previous.sequence)?
            {
                return Err(invalid(
                    "journal tail follows a terminal or discontinuous record",
                ));
            }
            if previous_offset != 0 {
                file.rewind()?;
                let mut header = String::new();
                BufReader::new(&file).read_line(&mut header)?;
                self.check_entry(&decode_entry(&header)?, true)?;
            }
        }
        Ok((file, next(tail.sequence)?))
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

/// Advances the event sequence without wraparound.
fn next(sequence: u64) -> io::Result<u64> {
    sequence
        .checked_add(1)
        .ok_or_else(|| invalid("journal sequence exhausted"))
}

/// Return the last complete entry and its byte offset in the specified file prefix.
fn last_entry(file: &mut File, len: u64) -> io::Result<(u64, Entry)> {
    use core::num::NonZeroU64;
    use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};

    let mut end = len.checked_sub(1).ok_or_else(|| invalid("empty journal"))?;
    file.seek(SeekFrom::Start(end))?;
    let mut delimiter = [0];
    file.read_exact(&mut delimiter)?;
    if delimiter != *b"\n" {
        return Err(invalid("truncated journal entry"));
    }
    let mut buf = [0; 512];
    while let Some(remaining) = NonZeroU64::new(end) {
        let width = remaining.get().min(512);
        let start = end.abs_diff(width);
        file.seek(SeekFrom::Start(start))?;
        let block_len = usize::try_from(width).map_err(io::Error::other)?;
        let block = buf
            .get_mut(..block_len)
            .ok_or_else(|| invalid("invalid block length"))?;
        file.read_exact(block)?;
        if let Some(pos) = block.iter().rposition(|byte| *byte == b'\n') {
            let found = u64::try_from(pos).map_err(io::Error::other)?;
            end = start
                .checked_add(found)
                .and_then(|offset| offset.checked_add(1))
                .ok_or_else(|| invalid("offset overflow"))?;
            break;
        }
        end = start;
    }
    file.seek(SeekFrom::Start(end))?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line)?;
    Ok((end, decode_entry(&line)?))
}

#[cfg(test)]
mod proptests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
