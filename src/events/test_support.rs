//! Shared I/O boundary for public journal behavior checks.

#![expect(
    clippy::field_scoped_visibility_modifiers,
    reason = "only the two sibling test suites access the fixture"
)]
#![expect(
    clippy::indexing_slicing,
    reason = "the fixture constructs a JSON object before inserting its fields"
)]

use crate::checkout::GitTreeId;
use crate::mutation::MutantId;
use crate::{Journal, JournalEvent, NonBlankText};
use serde_json::{Value, json};
use std::fs;
use std::io;
use tempfile::{TempDir, tempdir};

/// Primary canonical 40-hex Git tree ID for journal test fixtures.
pub(super) const PRIMARY_TREE: &str = "1111111111111111111111111111111111111111";
/// Secondary canonical 40-hex Git tree ID distinct from [`PRIMARY_TREE`].
pub(super) const OTHER_TREE: &str = "2222222222222222222222222222222222222222";

/// A fresh run with a single source identity.
pub(super) struct Run {
    /// Unique run directory.
    pub(super) dir: TempDir,
    /// Handle shared by the parent and worker.
    pub(super) log: Journal,
}

/// Parse a canonical 40- or 64-hex [`GitTreeId`] literal for test fixtures.
#[expect(
    clippy::expect_used,
    reason = "fixture tree IDs must already be canonical lowercase Git tree OIDs"
)]
pub(super) fn tree_id(oid: &str) -> GitTreeId {
    GitTreeId::try_new(oid.to_owned()).expect("canonical Git tree OID")
}

/// Return a canonical [`GitTreeId`] guaranteed distinct from `tree`.
#[expect(
    clippy::expect_used,
    reason = "40 or 64 repeated lowercase hex digits always form a valid GitTreeId"
)]
pub(super) fn distinct_tree(tree: &GitTreeId) -> GitTreeId {
    let digit = if tree.as_inner().starts_with('0') {
        "1"
    } else {
        "0"
    };
    GitTreeId::try_new(digit.repeat(tree.as_inner().len()))
        .expect("canonical distinct Git tree OID")
}

/// Construct a valid fixture [`MutantId`] from an ASCII alphanumeric/hyphen literal.
#[expect(
    clippy::expect_used,
    reason = "fixture mutant identifiers are valid ASCII alphanumeric/hyphen literals"
)]
pub(super) fn mutant_id(id: &str) -> MutantId {
    MutantId::try_new(id.to_owned()).expect("valid fixture mutant ID")
}

/// Construct a nonblank fixture string.
#[expect(
    clippy::expect_used,
    reason = "fixture diagnostics and check names are nonblank"
)]
pub(super) fn nonblank(text: &str) -> NonBlankText {
    NonBlankText::try_new(text.to_owned()).expect("nonblank fixture text")
}

/// Build a typed [`JournalEvent::FoundationPassed`] from a non-empty slice of nonblank check names.
#[expect(
    clippy::expect_used,
    reason = "fixture foundation slices are non-empty and nonblank"
)]
pub(super) fn foundation_event(checks: &[&str]) -> JournalEvent {
    let mut iter = checks.iter().map(|name| nonblank(name));
    let first = iter.next().expect("non-empty fixture foundation checks");
    JournalEvent::FoundationPassed {
        first,
        rest: iter.collect(),
    }
}

/// Build a typed [`JournalEvent::SourceSuperseded`] from a nonblank diagnostic.
pub(super) fn superseded_event(diagnostic: &str) -> JournalEvent {
    JournalEvent::SourceSuperseded {
        diagnostic: nonblank(diagnostic),
    }
}

/// Build a typed [`JournalEvent::Activity`] from a valid telemetry name.
#[expect(
    clippy::expect_used,
    reason = "fixture telemetry names are nonblank and non-reserved"
)]
pub(super) fn activity_event(
    kind: &str,
    mutant: Option<&MutantId>,
    details: Value,
) -> JournalEvent {
    JournalEvent::activity(kind, mutant, details).expect("valid fixture activity")
}

impl Run {
    /// Starts a fresh journal.
    pub(super) fn new(tree: &GitTreeId) -> io::Result<Self> {
        let dir = tempdir()?;
        let log = Journal::create(dir.path(), tree)?;
        Ok(Self { dir, log })
    }

    /// Simulate external wire-level receipt corruption by appending one raw JSONL entry.
    pub(super) fn inject_raw(
        &self,
        kind: &str,
        mutant: Option<&MutantId>,
        details: &Value,
    ) -> io::Result<()> {
        let mut rows = self.rows()?;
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
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing fixture mutant ID"))
            .and_then(|raw| {
                MutantId::try_new(raw.to_owned())
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
            })?;
        self.log.record(&JournalEvent::Restored {
            details: Value::Null,
            mutant: id.clone(),
        })?;
        self.log.record(&JournalEvent::MutantVerdict {
            details: result.clone(),
            mutant: id,
        })
    }
}

/// A proposed report with an explicit source and per-mutant proof/test evidence.
pub(super) fn report(tree: &GitTreeId, status: &str, mutants: Value) -> Value {
    let mut value =
        json!({"working_tree":tree, "selection":"HEAD", "status":status, "foundation_checks":[]});
    value["mutants"] = mutants;
    value
}

/// One completed mutant in the report.
pub(super) fn mutant(id: &str, evidence: Value, closed: bool) -> Value {
    let mut value = json!({"id":id, "closed":closed, "detail":"witness"});
    value["evidence"] = evidence;
    value
}
