//! Typed run-report primitives and models produced by foreground verification.

use crate::workspace::graph::NonProductionReason;
use core::num::NonZeroUsize;
use std::path::PathBuf;

/// Closed classification explaining why diff scoping skipped a non-production file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SkipReason {
    /// Non-Rust auxiliary file outside strict Cargo/toolchain configuration.
    AuxiliaryNonRustFile,
    /// Non-production, ineligible, or non-workspace Rust source file.
    NonProduction(NonProductionReason),
    /// Standalone `Cargo.toml` outside the active workspace member set.
    NonWorkspaceCargoManifest,
}

impl SkipReason {
    /// Stable human-readable label emitted in JSON and journal `skipped` entries.
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::AuxiliaryNonRustFile => "auxiliary non-Rust file",
            Self::NonProduction(reason) => reason.as_str(),
            Self::NonWorkspaceCargoManifest => "non-workspace Cargo manifest",
        }
    }
}

/// A changed path outside testable workspace production targets that diff scoping skipped cleanly.
#[expect(
    clippy::field_scoped_visibility_modifiers,
    reason = "only the parent driver module constructs skipped file entries"
)]
pub(super) struct SkippedFile {
    /// Workspace-relative path of the skipped change.
    pub(super) path: PathBuf,
    /// Classification explaining why RTI skipped this file.
    pub(super) reason: SkipReason,
}

/// 1-based line and character column computed from a UTF-8 byte offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::field_scoped_visibility_modifiers,
    reason = "only the parent driver module reads and constructs source locations"
)]
pub(super) struct SourceLocation {
    /// 1-based character column within `line`.
    pub(super) column: NonZeroUsize,
    /// 1-based line number within the source file.
    pub(super) line: NonZeroUsize,
}
