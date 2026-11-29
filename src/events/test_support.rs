//! Shared I/O boundary for public journal behavior checks.

#![expect(
    clippy::field_scoped_visibility_modifiers,
    reason = "only the two sibling test suites access the fixture"
)]
#![expect(
    clippy::indexing_slicing,
    reason = "the fixture constructs a JSON object before inserting its fields"
)]

use crate::Journal;
use serde_json::{Value, json};
use std::fs;
use std::io;
use tempfile::{TempDir, tempdir};

/// A fresh run with a single source identity.
pub(super) struct Run {
    /// Unique run directory.
    pub(super) dir: TempDir,
    /// Handle shared by the parent and worker.
    pub(super) log: Journal,
}

impl Run {
    /// Starts a fresh journal.
    pub(super) fn new(tree: &str) -> io::Result<Self> {
        let dir = tempdir()?;
        let log = Journal::create(dir.path(), tree)?;
        Ok(Self { dir, log })
    }

    /// Reads nonempty JSON records including the terminal event.
    pub(super) fn rows(&self) -> io::Result<Vec<Value>> {
        fs::read_to_string(self.dir.path().join("events.jsonl"))?
            .lines()
            .map(|row| serde_json::from_str(row).map_err(io::Error::other))
            .collect()
    }

    /// Replaces evidence with an explicitly damaged stream.
    pub(super) fn overwrite(&self, rows: &[Value], trailing: &str) -> io::Result<()> {
        let mut contents = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        contents.push_str(trailing);
        fs::write(self.dir.path().join("events.jsonl"), contents)
    }

    /// Supplies the receipts that a real supervisor and mutation runner each emit.
    pub(super) fn attest(&self, result: &Value) -> io::Result<()> {
        let id = result["id"].as_str();
        self.log.record("restored", id, &Value::Null)?;
        self.log.record("mutant_verdict", id, result)
    }
}

/// One completed mutant in the report.
pub(super) fn mutant(id: &str, evidence: Value, closed: bool) -> Value {
    let mut value = json!({"id":id, "closed":closed, "detail":"witness"});
    value["evidence"] = evidence;
    value
}
