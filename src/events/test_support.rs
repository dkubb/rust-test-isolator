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
use crate::checkout::GitTreeId;
use crate::mutation::MutantId;
use core::fmt::Write as _;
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

/// Derive a canonical [`GitTreeId`] from an existing tree ID or short fixture label.
#[expect(
    clippy::expect_used,
    reason = "40 lowercase hexadecimal digits always form a valid GitTreeId"
)]
pub(super) fn tree_id(label: &str) -> GitTreeId {
    if let Ok(parsed) = GitTreeId::try_new(label.to_owned()) {
        return parsed;
    }
    let mut hex = String::with_capacity(40);
    for byte in label.bytes().take(20) {
        let _written = write!(hex, "{byte:02x}");
    }
    while hex.len() < 40 {
        hex.push('0');
    }
    GitTreeId::try_new(hex).expect("canonical 40-hex fixture tree ID")
}

/// Construct a valid fixture [`MutantId`] from an ASCII alphanumeric/hyphen literal.
#[expect(
    clippy::expect_used,
    reason = "fixture mutant identifiers are valid ASCII alphanumeric/hyphen literals"
)]
pub(super) fn mutant_id(id: &str) -> MutantId {
    MutantId::try_new(id.to_owned()).expect("valid fixture mutant ID")
}

impl Run {
    /// Starts a fresh journal.
    pub(super) fn new(tree: &str) -> io::Result<Self> {
        let dir = tempdir()?;
        let log = Journal::create(dir.path(), &tree_id(tree))?;
        Ok(Self { dir, log })
    }

    /// Check the producer rejects this receipt, then simulate external receipt corruption.
    pub(super) fn reject_and_inject(
        &self,
        kind: &str,
        mutant: Option<&MutantId>,
        details: &Value,
    ) -> io::Result<()> {
        let mut rows = self.rows()?;
        match self.log.record(kind, mutant, details) {
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {}
            other => {
                return Err(io::Error::other(format!(
                    "invalid receipt yielded {other:?}"
                )));
            }
        }
        if self.rows()? != rows {
            return Err(io::Error::other(
                "the rejected receipt modified the journal",
            ));
        }
        let mut raw = rows
            .first()
            .cloned()
            .ok_or_else(|| io::Error::other("missing test header"))?;
        raw["sequence"] = json!(rows.len());
        raw["kind"] = json!(kind);
        raw["mutant"] = json!(mutant);
        raw["details"] = details.clone();
        rows.push(raw);
        self.overwrite(&rows, "\n")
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
        let id = result["id"]
            .as_str()
            .and_then(|raw| MutantId::try_new(raw.to_owned()).ok());
        self.log.record("restored", id.as_ref(), &Value::Null)?;
        self.log.record("mutant_verdict", id.as_ref(), result)
    }
}

/// A proposed report with an explicit source and per-mutant proof/test evidence.
pub(super) fn report(tree: &str, status: &str, mutants: Value) -> Value {
    let mut value = json!({"working_tree":tree_id(tree), "selection":"HEAD", "status":status, "foundation_checks":[]});
    value["mutants"] = mutants;
    value
}

/// One completed mutant in the report.
pub(super) fn mutant(id: &str, evidence: Value, closed: bool) -> Value {
    let mut value = json!({"id":id, "closed":closed, "detail":"witness"});
    value["evidence"] = evidence;
    value
}
