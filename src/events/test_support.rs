//! Shared I/O boundary for public journal behavior checks.

#![expect(
    clippy::field_scoped_visibility_modifiers,
    reason = "only the two sibling test suites access the fixture"
)]

use crate::Journal;
use serde_json::Value;
use std::fs;
use std::io;
use tempfile::{TempDir, tempdir};

/// A fresh run with a single source identity.
pub(super) struct Run {
    /// Unique run directory.
    pub(super) dir: TempDir,
}

impl Run {
    /// Starts a fresh journal.
    pub(super) fn new(tree: &str) -> io::Result<Self> {
        let dir = tempdir()?;
        Journal::create(dir.path(), tree)?;
        Ok(Self { dir })
    }

    /// Reads nonempty JSON records including the terminal event.
    pub(super) fn rows(&self) -> io::Result<Vec<Value>> {
        fs::read_to_string(self.dir.path().join("events.jsonl"))?
            .lines()
            .map(|row| serde_json::from_str(row).map_err(io::Error::other))
            .collect()
    }
}
