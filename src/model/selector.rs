//! Selector, snapshot, and change-set identity (ARCHITECTURE
//! Sections 4.1 and 6.2).
//!
//! The selector language of IDEA Section 3 has one normal form. An
//! omitted range end means `HEAD` and a supplied end must resolve to
//! `HEAD`, so a validated selector keeps no end at all: a range whose
//! end is not `HEAD` is unrepresentable rather than checked twice. The
//! original text is retained beside the normal form as evidence, and
//! the only constructor produces both together, so the two cannot
//! disagree.
//!
//! The dispatch outcomes of ARCHITECTURE Section 6.2 carry their own
//! snapshots. Folding the rule and its trees into one enumeration
//! removes every disagreement the separate spelling would allow: a
//! root dispatch whose before side is not the empty tree, a
//! first-parent dispatch whose after side is a working-tree capture,
//! or an after side that is the empty tree are all unrepresentable,
//! and the before and after snapshots become derived views rather
//! than fields a later stage could contradict.
//!
//! A diff hunk names lines on two sides, and Git spells an absent
//! side as a zero count at a zero-based insertion point. Naming that
//! case as its own variant removes the two mixed spellings — a
//! positive count starting at line zero, and a zero count claiming a
//! start line — and the hunk constructor then only has to refuse the
//! one remaining contradiction: a hunk absent on both sides.

#![expect(
    clippy::implicit_return,
    reason = "the model uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible parsing is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from selector text to resolved change"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 4.1 names these types; the model keeps the documented spelling"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::model::repository::{ObjectId, RepositoryPath};
use core::error;
use core::fmt;
use core::num::{NonZeroU8, NonZeroU32};
use std::collections::BTreeMap;

/// The greatest accepted length of one revision expression, in bytes.
/// Estimated: the longest expression a caller plausibly types is a
/// full object ID with a handful of suffix operators.
pub const MAX_REVISION_BYTES: usize = 256;

/// The greatest accepted length of one selector, in bytes. Estimated
/// as two revision expressions plus the range separator.
pub const MAX_SELECTOR_BYTES: usize = 514;

/// The similarity score Git reports for an exact rename.
pub const PURE_RENAME_SCORE: u8 = 100;

/// One failure while parsing or composing selector identity.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the selector-identity refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A value was empty where the domain requires content.
    Empty {
        /// The domain that requires content.
        domain: &'static str,
    },
    /// A value exceeded its recorded upper bound.
    TooLong {
        /// The domain that carries the bound.
        domain: &'static str,
        /// The bound in bytes.
        limit: usize,
        /// The rejected length in bytes.
        length: usize,
    },
    /// A value's characters lie outside its grammar.
    Malformed {
        /// The domain that carries the grammar.
        domain: &'static str,
        /// The rendered reason the value is outside the grammar.
        detail: String,
    },
    /// A selector form lies outside the initial selector language of
    /// IDEA Section 3.
    UnsupportedForm {
        /// The refused selector text.
        selector: String,
        /// The reason the form is outside the language.
        reason: &'static str,
    },
    /// A range is missing its start expression.
    MissingStart {
        /// The refused selector text.
        selector: String,
    },
    /// A similarity score lies outside Git's one-to-one-hundred range.
    Score {
        /// The refused score.
        score: u8,
    },
    /// A rename names one path on both sides.
    IdentityRename {
        /// The path named on both sides.
        path: RepositoryPath,
    },
    /// A rename's similarity score disagrees with whether it carries
    /// content hunks.
    RenameHunks {
        /// The rename's similarity score.
        score: u8,
        /// The number of hunks the rename carries.
        hunks: usize,
    },
    /// A hunk names no lines on either side, so it records no change.
    EmptyHunk,
    /// Two file changes claim the same canonical path.
    DuplicatePath {
        /// The repeated canonical path.
        path: RepositoryPath,
    },
    /// The chosen dispatch rule cannot follow from the selector.
    DispatchMismatch {
        /// The selector's normalized kind, rendered.
        selector: &'static str,
        /// The chosen dispatch rule, rendered.
        dispatch: &'static str,
    },
}

impl fmt::Display for Error {
    #[inline]
    #[expect(
        clippy::use_debug,
        reason = "a refused selector is untrusted caller text; Debug formatting escapes it"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty { domain } => write!(f, "{domain} must not be empty"),
            Self::TooLong {
                domain,
                limit,
                length,
            } => write!(
                f,
                "{domain} is {length} bytes, above the {limit}-byte limit"
            ),
            Self::Malformed { domain, detail } => {
                write!(f, "{domain} is malformed: {detail}")
            }
            Self::UnsupportedForm { selector, reason } => {
                write!(f, "selector {selector:?} is unsupported: {reason}")
            }
            Self::MissingStart { selector } => {
                write!(f, "selector {selector:?} is missing its range start")
            }
            Self::Score { score } => {
                write!(f, "similarity score {score} is outside 1 through 100")
            }
            Self::IdentityRename { path } => {
                write!(f, "rename names {path} on both sides")
            }
            Self::RenameHunks { score, hunks } => write!(
                f,
                "rename with similarity {score} carries {hunks} hunks; \
                 an exact rename carries none and an inexact rename carries at least one"
            ),
            Self::EmptyHunk => {
                write!(f, "a hunk must name lines on at least one side")
            }
            Self::DuplicatePath { path } => {
                write!(f, "two changes claim the path {path}")
            }
            Self::DispatchMismatch { selector, dispatch } => write!(
                f,
                "a {selector} selector cannot resolve through the {dispatch} rule"
            ),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// One Git revision expression.
///
/// The grammar refuses whitespace, control bytes, the range
/// separator, and a leading dash. The first three keep an expression
/// from re-parsing as something else once it is rendered back into
/// evidence; the last keeps it from reaching Git as an option, which
/// matters because ARCHITECTURE Section 6.1 passes selectors as
/// argument vectors with no shell to interpret them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RevisionExpression(String);

impl RevisionExpression {
    /// Parses one revision expression.
    ///
    /// # Errors
    ///
    /// Returns an error when the text is empty, longer than
    /// [`MAX_REVISION_BYTES`], starts with a dash, or holds
    /// whitespace, a control byte, or the range separator.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Err(Error::Empty {
                domain: "revision expression",
            });
        }
        if text.len() > MAX_REVISION_BYTES {
            return Err(Error::TooLong {
                domain: "revision expression",
                limit: MAX_REVISION_BYTES,
                length: text.len(),
            });
        }
        if text.starts_with('-') {
            return Err(Error::Malformed {
                domain: "revision expression",
                detail: "a leading dash would reach Git as an option".to_owned(),
            });
        }
        if text.contains("..") {
            return Err(Error::Malformed {
                domain: "revision expression",
                detail: "a range separator is not part of one expression".to_owned(),
            });
        }
        if let Some(refused) = text
            .chars()
            .find(|character| character.is_whitespace() || character.is_control())
        {
            return Err(Error::Malformed {
                domain: "revision expression",
                detail: format!("character {refused:?} is not allowed in an expression"),
            });
        }
        Ok(Self(text.to_owned()))
    }

    /// The expression text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RevisionExpression {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The normal form of one selector.
///
/// IDEA Section 3 normalizes an omitted range end to `HEAD` and
/// requires a supplied end to resolve to `HEAD`, so the normal form
/// keeps no end: `a..`, `a..HEAD`, and any other spelling of the same
/// range share one value. Task identity therefore cannot depend on
/// selector spelling, because the spelling is not part of this type.
#[expect(
    clippy::exhaustive_enums,
    reason = "the initial selector language of IDEA Section 3 is closed: adding a form must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SelectorKind {
    /// The `HEAD` shorthand: the current change.
    CurrentChange,
    /// A two-dot range from a strict ancestor through `HEAD`.
    BaseToHead {
        /// The range's start expression.
        start: RevisionExpression,
    },
}

impl SelectorKind {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match *self {
            Self::CurrentChange => "current-change",
            Self::BaseToHead { .. } => "base-to-head",
        }
    }
}

/// One selector: its original text and its normal form.
///
/// Both are private behind one fallible constructor, so the normal
/// form is always the parse of the original text and the pair cannot
/// drift apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    /// The caller's original selector text, retained as evidence.
    original: String,
    /// The normal form discovery and planning read.
    kind: SelectorKind,
}

impl Selector {
    /// Parses one selector from structured text.
    ///
    /// No shell interprets the text: the caller's bytes reach this
    /// parser unchanged, and only the normal form reaches Git.
    ///
    /// # Errors
    ///
    /// Refuses text longer than [`MAX_SELECTOR_BYTES`], whitespace,
    /// three-dot ranges, more than one range, standalone revisions,
    /// and a missing range start.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.len() > MAX_SELECTOR_BYTES {
            return Err(Error::TooLong {
                domain: "selector",
                limit: MAX_SELECTOR_BYTES,
                length: text.len(),
            });
        }
        let kind = Self::parse_kind(text)?;
        Ok(Self {
            original: text.to_owned(),
            kind,
        })
    }

    /// The normal form of one selector's text.
    #[expect(
        clippy::single_call_fn,
        reason = "the grammar is factored out so the length bound and the grammar read separately"
    )]
    fn parse_kind(text: &str) -> Result<SelectorKind, Error> {
        if text == "HEAD" {
            return Ok(SelectorKind::CurrentChange);
        }
        if text.contains("...") {
            return Err(Error::UnsupportedForm {
                selector: text.to_owned(),
                reason: "three-dot ranges are outside the initial selector language",
            });
        }
        let Some((start, end)) = text.split_once("..") else {
            return Err(Error::UnsupportedForm {
                selector: text.to_owned(),
                reason: "standalone revisions are outside the initial selector language",
            });
        };
        if start.is_empty() {
            return Err(Error::MissingStart {
                selector: text.to_owned(),
            });
        }
        if end.contains("..") {
            return Err(Error::UnsupportedForm {
                selector: text.to_owned(),
                reason: "a selector holds exactly one two-dot range",
            });
        }
        if !end.is_empty() && end != "HEAD" {
            return Err(Error::UnsupportedForm {
                selector: text.to_owned(),
                reason: "a range ends at HEAD; a spelling Git must resolve is refused here",
            });
        }
        Ok(SelectorKind::BaseToHead {
            start: RevisionExpression::parse(start)?,
        })
    }

    /// The caller's original selector text.
    #[inline]
    #[must_use]
    pub fn original(&self) -> &str {
        &self.original
    }

    /// The normal form discovery and planning read.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> &SelectorKind {
        &self.kind
    }
}

/// One commit and the tree it points at.
#[expect(
    clippy::exhaustive_structs,
    reason = "a commit snapshot is exactly its commit and tree: a new component must break every constructor"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommitTree {
    /// The commit object.
    pub commit: ObjectId,
    /// The tree the commit points at.
    pub tree: ObjectId,
}

/// One side of a resolved change (ARCHITECTURE Section 4.1).
#[expect(
    clippy::exhaustive_enums,
    reason = "the snapshot provenances of ARCHITECTURE Section 4.1 are closed: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceSnapshot {
    /// Git's empty tree, the before side of a root `HEAD`.
    EmptyTree,
    /// A committed tree.
    Commit(CommitTree),
    /// A captured current-checkout tree.
    Checkout {
        /// The captured tree object.
        tree: ObjectId,
    },
}

/// The after side of a resolved change.
///
/// The after side is never Git's empty tree, so the empty tree is not
/// an inhabitant here rather than a case every consumer must refuse.
#[expect(
    clippy::exhaustive_enums,
    reason = "the after-side provenances are closed by ARCHITECTURE Section 6.2: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterSnapshot {
    /// A committed tree.
    Commit(CommitTree),
    /// A captured current-checkout tree.
    Checkout {
        /// The captured tree object.
        tree: ObjectId,
    },
}

/// The ratified dispatch rules of ARCHITECTURE Section 6.2, each
/// carrying exactly the snapshots its rule compares.
///
/// Every rule fixes its own before and after provenance, so a rule
/// paired with the wrong snapshots cannot be spelled: the before and
/// after sides are read off the variant instead of stored beside it.
#[expect(
    clippy::exhaustive_enums,
    reason = "the dispatch rules of ARCHITECTURE Section 6.2 are closed: adding a rule must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    /// Pending checkout changes exist: the `HEAD` tree against the
    /// captured current checkout.
    PendingCheckout {
        /// The recorded `HEAD` commit and its tree.
        head: CommitTree,
        /// The captured current-checkout tree.
        checkout: ObjectId,
    },
    /// A clean non-root `HEAD`: the first-parent tree against the
    /// `HEAD` tree.
    FirstParent {
        /// The first parent's commit and tree.
        parent: CommitTree,
        /// The recorded `HEAD` commit and its tree.
        head: CommitTree,
    },
    /// A clean root `HEAD`: Git's empty tree against the `HEAD` tree.
    Root {
        /// The recorded `HEAD` commit and its tree.
        head: CommitTree,
    },
    /// An explicit range from Git's canonical empty tree through
    /// `HEAD`.
    EmptyTreeRange {
        /// The recorded `HEAD` commit and its tree.
        head: CommitTree,
    },
    /// An explicit range: the start tree against the `HEAD` tree.
    Range {
        /// The range start's commit and tree.
        start: CommitTree,
        /// The recorded `HEAD` commit and its tree.
        head: CommitTree,
    },
}

impl Dispatch {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn dispatch_name(&self) -> &'static str {
        match *self {
            Self::PendingCheckout { .. } => "pending-checkout",
            Self::FirstParent { .. } => "first-parent",
            Self::Root { .. } => "root",
            Self::EmptyTreeRange { .. } | Self::Range { .. } => "range",
        }
    }

    /// The before side this rule compares.
    #[inline]
    #[must_use]
    pub const fn before_snapshot(&self) -> SourceSnapshot {
        match *self {
            Self::PendingCheckout { head, .. } => SourceSnapshot::Commit(head),
            Self::FirstParent { parent, .. } => SourceSnapshot::Commit(parent),
            Self::Root { .. } | Self::EmptyTreeRange { .. } => SourceSnapshot::EmptyTree,
            Self::Range { start, .. } => SourceSnapshot::Commit(start),
        }
    }

    /// The after side this rule compares.
    #[inline]
    #[must_use]
    pub const fn after_snapshot(&self) -> AfterSnapshot {
        match *self {
            Self::PendingCheckout { checkout, .. } => AfterSnapshot::Checkout { tree: checkout },
            Self::FirstParent { head, .. }
            | Self::Root { head }
            | Self::EmptyTreeRange { head }
            | Self::Range { head, .. } => AfterSnapshot::Commit(head),
        }
    }

    /// The recorded `HEAD` commit every rule anchors at.
    #[inline]
    #[must_use]
    pub const fn head(&self) -> CommitTree {
        match *self {
            Self::PendingCheckout { head, .. }
            | Self::FirstParent { head, .. }
            | Self::Root { head }
            | Self::EmptyTreeRange { head }
            | Self::Range { head, .. } => head,
        }
    }

    /// Whether this rule can follow from the given selector kind.
    #[inline]
    #[must_use]
    pub const fn follows(&self, kind: &SelectorKind) -> bool {
        match (self, kind) {
            (
                Self::EmptyTreeRange { .. } | Self::Range { .. },
                &SelectorKind::BaseToHead { .. },
            )
            | (
                Self::PendingCheckout { .. } | Self::FirstParent { .. } | Self::Root { .. },
                &SelectorKind::CurrentChange,
            ) => true,
            (Self::EmptyTreeRange { .. } | Self::Range { .. }, &SelectorKind::CurrentChange)
            | (
                Self::PendingCheckout { .. } | Self::FirstParent { .. } | Self::Root { .. },
                &SelectorKind::BaseToHead { .. },
            ) => false,
        }
    }
}

/// The lines one hunk names on one side of a diff.
///
/// Git spells an absent side as a zero count at a zero-based
/// insertion point, and a present side as a positive count at a
/// one-based start line. Naming the two spellings as separate
/// variants removes the mixtures: a start line of zero paired with a
/// positive count, and a start line paired with a zero count, are
/// both unrepresentable.
#[expect(
    clippy::exhaustive_enums,
    reason = "a diff side is either absent or a run of lines: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LineSpan {
    /// The side names no lines; the change attaches after the given
    /// number of lines, so zero attaches before the first line.
    Absent {
        /// The number of lines the attachment point follows.
        after: u32,
    },
    /// The side names `count` lines starting at one-based `start`.
    Present {
        /// The one-based first line.
        start: NonZeroU32,
        /// The number of lines.
        count: NonZeroU32,
    },
}

/// One zero-context diff hunk.
///
/// A hunk absent on both sides records no change, which is the one
/// contradiction the variant shapes cannot already exclude, so it is
/// the only condition the constructor checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hunk {
    /// The lines named on the before side.
    before: LineSpan,
    /// The lines named on the after side.
    after: LineSpan,
}

impl Hunk {
    /// Builds one zero-context hunk.
    ///
    /// # Errors
    ///
    /// Returns an error when both sides are absent.
    #[inline]
    pub const fn new(before: LineSpan, after: LineSpan) -> Result<Self, Error> {
        if matches!(before, LineSpan::Absent { .. }) && matches!(after, LineSpan::Absent { .. }) {
            return Err(Error::EmptyHunk);
        }
        Ok(Self { before, after })
    }

    /// The lines named on the before side.
    #[inline]
    #[must_use]
    pub const fn before(&self) -> LineSpan {
        self.before
    }

    /// The lines named on the after side.
    #[inline]
    #[must_use]
    pub const fn after(&self) -> LineSpan {
        self.after
    }
}

/// Git's rename similarity score.
///
/// The carrier already excludes zero, so the constructor only has to
/// exclude scores above the exact-rename ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SimilarityScore(NonZeroU8);

impl SimilarityScore {
    /// Builds one similarity score.
    ///
    /// # Errors
    ///
    /// Returns an error when the score is zero or above
    /// [`PURE_RENAME_SCORE`].
    #[inline]
    pub const fn new(score: u8) -> Result<Self, Error> {
        if score > PURE_RENAME_SCORE {
            return Err(Error::Score { score });
        }
        match NonZeroU8::new(score) {
            None => Err(Error::Score { score }),
            Some(value) => Ok(Self(value)),
        }
    }

    /// The score value.
    #[inline]
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0.get()
    }

    /// Whether this score marks an exact rename.
    #[inline]
    #[must_use]
    pub const fn is_exact(self) -> bool {
        self.0.get() == PURE_RENAME_SCORE
    }
}

impl fmt::Display for SimilarityScore {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One Git-reported rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    /// The before-side path.
    from: RepositoryPath,
    /// The after-side path.
    to: RepositoryPath,
    /// Git's similarity score.
    score: SimilarityScore,
}

impl Rename {
    /// Builds one rename.
    ///
    /// # Errors
    ///
    /// Returns an error when both sides name one path, which is a
    /// modification rather than a rename.
    #[inline]
    pub fn new(
        from: RepositoryPath,
        to: RepositoryPath,
        score: SimilarityScore,
    ) -> Result<Self, Error> {
        if from == to {
            return Err(Error::IdentityRename { path: from });
        }
        Ok(Self { from, to, score })
    }

    /// The before-side path.
    #[inline]
    #[must_use]
    pub const fn from(&self) -> &RepositoryPath {
        &self.from
    }

    /// The after-side path.
    #[inline]
    #[must_use]
    pub const fn to(&self) -> &RepositoryPath {
        &self.to
    }

    /// Git's similarity score.
    #[inline]
    #[must_use]
    pub const fn score(&self) -> SimilarityScore {
        self.score
    }
}

/// One normalized change kind with Git's path and rename information
/// preserved (ARCHITECTURE Section 6.3).
#[expect(
    clippy::exhaustive_enums,
    reason = "the ratified name-status set is closed by PLAN Stage 0.3: adding a kind must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeKind {
    /// The path exists only on the after side.
    Added(RepositoryPath),
    /// The path exists only on the before side.
    Deleted(RepositoryPath),
    /// The path exists on both sides with different content.
    Modified(RepositoryPath),
    /// The path moved.
    Renamed(Rename),
}

impl ChangeKind {
    /// The canonical after-side path the change is keyed and ordered
    /// by; a deletion is keyed by its before-side path, which is the
    /// only path it has.
    #[inline]
    #[must_use]
    pub const fn key(&self) -> &RepositoryPath {
        match self {
            Self::Added(path) | Self::Deleted(path) | Self::Modified(path) => path,
            Self::Renamed(rename) => rename.to(),
        }
    }

    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Added(_) => "added",
            Self::Deleted(_) => "deleted",
            Self::Modified(_) => "modified",
            Self::Renamed(_) => "renamed",
        }
    }
}

/// One normalized change: a kind plus its zero-context hunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// The change's kind and paths.
    kind: ChangeKind,
    /// The change's zero-context hunks in patch order.
    hunks: Vec<Hunk>,
}

impl FileChange {
    /// Builds one normalized change.
    ///
    /// # Errors
    ///
    /// Returns an error when a rename's similarity score disagrees
    /// with its hunks: PLAN Stage 0.3 proved that an exact rename
    /// carries no hunks, so an inexact one must carry at least one.
    #[inline]
    pub fn new(kind: ChangeKind, hunks: Vec<Hunk>) -> Result<Self, Error> {
        if let ChangeKind::Renamed(rename) = &kind
            && rename.score().is_exact() != hunks.is_empty()
        {
            return Err(Error::RenameHunks {
                score: rename.score().get(),
                hunks: hunks.len(),
            });
        }
        Ok(Self { kind, hunks })
    }

    /// The change's kind and paths.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> &ChangeKind {
        &self.kind
    }

    /// The change's zero-context hunks in patch order.
    #[inline]
    #[must_use]
    pub fn hunks(&self) -> &[Hunk] {
        &self.hunks
    }
}

/// The canonically ordered normalized changes of one resolved change
/// (ARCHITECTURE Section 4.1).
///
/// The keyed carrier makes two changes for one path unrepresentable
/// and fixes the canonical order, so ordering is a property of the
/// model rather than a step the renderer could omit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeSet(BTreeMap<RepositoryPath, FileChange>);

impl ChangeSet {
    /// Builds one change set.
    ///
    /// An empty set is valid: an explicit range between two commits
    /// with equal trees selects nothing, which IDEA Section 5.4
    /// reports as an empty selection rather than a refusal.
    ///
    /// # Errors
    ///
    /// Returns an error when two changes claim one canonical path.
    #[inline]
    pub fn new(changes: Vec<FileChange>) -> Result<Self, Error> {
        let mut keyed: BTreeMap<RepositoryPath, FileChange> = BTreeMap::new();
        for change in changes {
            let key = change.kind().key().clone();
            if keyed.insert(key.clone(), change).is_some() {
                return Err(Error::DuplicatePath { path: key });
            }
        }
        Ok(Self(keyed))
    }

    /// Every change in canonical path order.
    #[inline]
    pub fn changes(&self) -> impl Iterator<Item = &FileChange> {
        self.0.values()
    }

    /// The number of changes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the set selects nothing.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One resolved change: the selector, the dispatch rule it took with
/// its snapshots, and the normalized change set (ARCHITECTURE
/// Section 4.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChange {
    /// The selector this change resolves.
    selector: Selector,
    /// The dispatch rule and its snapshots.
    dispatch: Dispatch,
    /// The canonically ordered normalized changes.
    changes: ChangeSet,
}

impl ResolvedChange {
    /// Records one resolved change.
    ///
    /// # Errors
    ///
    /// Returns an error when the dispatch rule cannot follow from the
    /// selector: only an explicit range resolves through the range
    /// rule, and only the `HEAD` shorthand resolves through the
    /// pending-checkout, first-parent, and root rules.
    #[inline]
    pub fn compose(
        selector: Selector,
        dispatch: Dispatch,
        changes: ChangeSet,
    ) -> Result<Self, Error> {
        if !dispatch.follows(selector.kind()) {
            return Err(Error::DispatchMismatch {
                selector: selector.kind().name(),
                dispatch: dispatch.dispatch_name(),
            });
        }
        Ok(Self {
            selector,
            dispatch,
            changes,
        })
    }

    /// The selector this change resolves.
    #[inline]
    #[must_use]
    pub const fn selector(&self) -> &Selector {
        &self.selector
    }

    /// The dispatch rule and its snapshots.
    #[inline]
    #[must_use]
    pub const fn dispatch(&self) -> Dispatch {
        self.dispatch
    }

    /// The canonically ordered normalized changes.
    #[inline]
    #[must_use]
    pub const fn changes(&self) -> &ChangeSet {
        &self.changes
    }
}

/// Selector-identity tests grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use crate::model::repository::{ObjectId, RepositoryPath};
    use crate::model::selector::{CommitTree, Dispatch};
    use core::iter;

    /// Parses an object ID the fixtures require to be valid.
    fn object_id(seed: char) -> ObjectId {
        let text: String = iter::repeat_n(seed, 40).collect();
        ObjectId::parse(&text).expect("the fixture ID must parse")
    }

    /// Parses a path the fixtures require to be valid.
    fn path(text: &str) -> RepositoryPath {
        RepositoryPath::parse(text).expect("the fixture path must parse")
    }

    /// A commit and tree built from one seed digit.
    fn commit_tree(seed: char) -> CommitTree {
        CommitTree {
            commit: object_id(seed),
            tree: object_id(seed),
        }
    }

    /// The range dispatch used across the groups.
    fn range_dispatch() -> Dispatch {
        Dispatch::Range {
            start: commit_tree('a'),
            head: commit_tree('b'),
        }
    }

    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::path;
                    use crate::model::selector::Error;

                    #[test]
                    fn renders_an_empty_value() {
                        assert_eq!(
                            Error::Empty {
                                domain: "revision expression",
                            }
                            .to_string(),
                            "revision expression must not be empty"
                        );
                    }

                    #[test]
                    fn renders_a_value_above_its_bound() {
                        assert_eq!(
                            Error::TooLong {
                                domain: "selector",
                                limit: 512,
                                length: 513,
                            }
                            .to_string(),
                            "selector is 513 bytes, above the 512-byte limit"
                        );
                    }

                    #[test]
                    fn renders_a_value_outside_its_grammar() {
                        assert_eq!(
                            Error::Malformed {
                                domain: "revision expression",
                                detail: "a leading dash would reach Git as an option".to_owned(),
                            }
                            .to_string(),
                            "revision expression is malformed: a leading dash would reach Git as an option"
                        );
                    }

                    #[test]
                    fn renders_an_unsupported_form_with_the_selector_escaped() {
                        assert_eq!(
                Error::UnsupportedForm {
                    selector: "main...HEAD".to_owned(),
                    reason: "three-dot ranges are outside the initial selector language",
                }
                .to_string(),
                "selector \"main...HEAD\" is unsupported: \
                 three-dot ranges are outside the initial selector language"
            );
                    }

                    #[test]
                    fn renders_a_missing_range_start_with_the_selector_escaped() {
                        assert_eq!(
                            Error::MissingStart {
                                selector: "..HEAD".to_owned(),
                            }
                            .to_string(),
                            "selector \"..HEAD\" is missing its range start"
                        );
                    }

                    #[test]
                    fn renders_a_score_outside_gits_range() {
                        assert_eq!(
                            Error::Score { score: 101 }.to_string(),
                            "similarity score 101 is outside 1 through 100"
                        );
                    }

                    #[test]
                    fn renders_a_rename_that_names_one_path_twice() {
                        assert_eq!(
                            Error::IdentityRename {
                                path: path("src/lib.rs"),
                            }
                            .to_string(),
                            "rename names src/lib.rs on both sides"
                        );
                    }

                    #[test]
                    fn renders_a_rename_whose_score_disagrees_with_its_hunks() {
                        assert_eq!(
                            Error::RenameHunks {
                                score: 100,
                                hunks: 2,
                            }
                            .to_string(),
                            "rename with similarity 100 carries 2 hunks; an exact rename carries none \
                 and an inexact rename carries at least one"
                        );
                    }

                    #[test]
                    fn renders_a_hunk_that_names_no_lines() {
                        assert_eq!(
                            Error::EmptyHunk.to_string(),
                            "a hunk must name lines on at least one side"
                        );
                    }

                    #[test]
                    fn renders_a_repeated_path() {
                        assert_eq!(
                            Error::DuplicatePath {
                                path: path("src/lib.rs"),
                            }
                            .to_string(),
                            "two changes claim the path src/lib.rs"
                        );
                    }

                    #[test]
                    fn renders_a_dispatch_that_cannot_follow_the_selector() {
                        assert_eq!(
                            Error::DispatchMismatch {
                                selector: "current-change",
                                dispatch: "range",
                            }
                            .to_string(),
                            "a current-change selector cannot resolve through the range rule"
                        );
                    }
                }
            }
        }
    }

    mod revision_expression {
        mod parse {
            use crate::model::selector::{Error, MAX_REVISION_BYTES, RevisionExpression};

            #[test]
            fn accepts_an_ordinary_expression() {
                let expression = RevisionExpression::parse("HEAD~3").expect("a suffix form parses");
                assert_eq!(expression.text(), "HEAD~3");
            }

            #[test]
            fn accepts_the_longest_expression() {
                let longest = "a".repeat(MAX_REVISION_BYTES);
                let expression = RevisionExpression::parse(&longest).expect("the bound parses");
                assert_eq!(expression.text(), longest);
            }

            #[test]
            fn rejects_one_byte_past_the_longest_expression() {
                let length = MAX_REVISION_BYTES.wrapping_add(1);
                assert_eq!(
                    RevisionExpression::parse(&"a".repeat(length)),
                    Err(Error::TooLong {
                        domain: "revision expression",
                        limit: MAX_REVISION_BYTES,
                        length,
                    })
                );
            }

            #[test]
            fn rejects_an_empty_expression() {
                assert_eq!(
                    RevisionExpression::parse(""),
                    Err(Error::Empty {
                        domain: "revision expression"
                    })
                );
            }

            #[test]
            fn rejects_a_leading_dash_that_would_reach_git_as_an_option() {
                assert_eq!(
                    RevisionExpression::parse("--all"),
                    Err(Error::Malformed {
                        domain: "revision expression",
                        detail: "a leading dash would reach Git as an option".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_an_embedded_range_separator() {
                assert_eq!(
                    RevisionExpression::parse("a..b"),
                    Err(Error::Malformed {
                        domain: "revision expression",
                        detail: "a range separator is not part of one expression".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_embedded_whitespace() {
                assert_eq!(
                    RevisionExpression::parse("HEAD 1"),
                    Err(Error::Malformed {
                        domain: "revision expression",
                        detail: "character ' ' is not allowed in an expression".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_an_embedded_newline() {
                assert_eq!(
                    RevisionExpression::parse("HEAD\n"),
                    Err(Error::Malformed {
                        domain: "revision expression",
                        detail: "character '\\n' is not allowed in an expression".to_owned(),
                    })
                );
            }
        }

        mod text {
            use crate::model::selector::RevisionExpression;

            #[test]
            fn returns_the_parsed_revision_spelling() {
                let expression =
                    RevisionExpression::parse("HEAD~3").expect("the fixture expression must parse");

                assert_eq!(expression.text(), "HEAD~3");
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::selector::RevisionExpression;

                    #[test]
                    fn renders_back_to_the_parsed_text() {
                        let expression = RevisionExpression::parse("HEAD~3")
                            .expect("the fixture expression must parse");
                        assert_eq!(expression.to_string(), "HEAD~3");
                    }
                }
            }
        }
    }

    mod selector_kind {
        mod name {
            use crate::model::selector::{RevisionExpression, SelectorKind};

            #[test]
            fn names_both_selector_forms() {
                let range = SelectorKind::BaseToHead {
                    start: RevisionExpression::parse("main").expect("the range start must parse"),
                };

                assert_eq!(SelectorKind::CurrentChange.name(), "current-change");
                assert_eq!(range.name(), "base-to-head");
            }
        }
    }

    mod selector {
        mod original {
            use crate::model::selector::Selector;

            #[test]
            fn retains_each_accepted_spelling() {
                for spelling in ["HEAD", "main..", "main..HEAD"] {
                    let selector =
                        Selector::parse(spelling).expect("the fixture selector must parse");

                    assert_eq!(selector.original(), spelling);
                }
            }
        }

        mod kind {
            use crate::model::selector::{RevisionExpression, Selector, SelectorKind};

            #[test]
            fn returns_the_parsed_normal_form() {
                let current = Selector::parse("HEAD").expect("the shorthand must parse");
                let range = Selector::parse("main..HEAD").expect("the range must parse");

                assert_eq!(current.kind(), &SelectorKind::CurrentChange);
                assert_eq!(
                    range.kind(),
                    &SelectorKind::BaseToHead {
                        start: RevisionExpression::parse("main")
                            .expect("the range start must parse"),
                    }
                );
            }
        }

        /// The `Selector::parse` contract.
        #[expect(
            clippy::single_call_fn,
            reason = "the fixture helper names the normal form the group asserts against"
        )]
        mod parse {
            use crate::model::selector::{
                Error, MAX_SELECTOR_BYTES, RevisionExpression, Selector, SelectorKind,
            };

            /// The normal form of a range starting at `main`.
            fn from_main() -> SelectorKind {
                SelectorKind::BaseToHead {
                    start: RevisionExpression::parse("main").expect("the fixture start parses"),
                }
            }

            #[test]
            fn parses_the_head_shorthand() {
                let selector = Selector::parse("HEAD").expect("the shorthand parses");
                assert_eq!(*selector.kind(), SelectorKind::CurrentChange);
            }

            #[test]
            fn retains_the_original_text_as_evidence() {
                let selector = Selector::parse("main..HEAD").expect("an explicit end parses");
                assert_eq!(selector.original(), "main..HEAD");
            }

            #[test]
            fn normalizes_an_omitted_end_and_an_explicit_head_end_alike() {
                let omitted = Selector::parse("main..").expect("an omitted end parses");
                let explicit = Selector::parse("main..HEAD").expect("an explicit end parses");
                assert_eq!(omitted.kind(), explicit.kind());
            }

            #[test]
            fn normalizes_a_range_to_its_start_alone() {
                let selector = Selector::parse("main..").expect("an omitted end parses");
                assert_eq!(*selector.kind(), from_main());
            }

            #[test]
            fn rejects_an_end_that_is_not_head() {
                assert_eq!(
                    Selector::parse("main..topic"),
                    Err(Error::UnsupportedForm {
                        selector: "main..topic".to_owned(),
                        reason: "a range ends at HEAD; a spelling Git must resolve is refused here",
                    })
                );
            }

            #[test]
            fn rejects_a_three_dot_range() {
                assert_eq!(
                    Selector::parse("main...HEAD"),
                    Err(Error::UnsupportedForm {
                        selector: "main...HEAD".to_owned(),
                        reason: "three-dot ranges are outside the initial selector language",
                    })
                );
            }

            #[test]
            fn rejects_a_standalone_revision() {
                assert_eq!(
                    Selector::parse("main"),
                    Err(Error::UnsupportedForm {
                        selector: "main".to_owned(),
                        reason: "standalone revisions are outside the initial selector language",
                    })
                );
            }

            #[test]
            fn rejects_a_missing_start() {
                assert_eq!(
                    Selector::parse("..HEAD"),
                    Err(Error::MissingStart {
                        selector: "..HEAD".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_two_ranges() {
                assert_eq!(
                    Selector::parse("a..b..c"),
                    Err(Error::UnsupportedForm {
                        selector: "a..b..c".to_owned(),
                        reason: "a selector holds exactly one two-dot range",
                    })
                );
            }

            #[test]
            fn rejects_whitespace_in_the_start() {
                assert_eq!(
                    Selector::parse("ma in..HEAD"),
                    Err(Error::Malformed {
                        domain: "revision expression",
                        detail: "character ' ' is not allowed in an expression".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_one_byte_past_the_longest_selector() {
                let length = MAX_SELECTOR_BYTES.wrapping_add(1);
                assert_eq!(
                    Selector::parse(&"a".repeat(length)),
                    Err(Error::TooLong {
                        domain: "selector",
                        limit: MAX_SELECTOR_BYTES,
                        length,
                    })
                );
            }
        }
    }

    mod hunk {
        mod before {
            use crate::model::selector::{Hunk, LineSpan};
            use core::num::NonZeroU32;

            fn present() -> LineSpan {
                let one = NonZeroU32::new(1).expect("one is positive");
                LineSpan::Present {
                    start: one,
                    count: one,
                }
            }

            #[test]
            fn returns_present_and_absent_before_sides() {
                let present_before =
                    Hunk::new(present(), present()).expect("a modification hunk must build");
                let absent = LineSpan::Absent { after: 6 };
                let absent_before =
                    Hunk::new(absent, present()).expect("an insertion hunk must build");

                assert_eq!(present_before.before(), present());
                assert_eq!(absent_before.before(), absent);
            }
        }

        mod after {
            use crate::model::selector::{Hunk, LineSpan};
            use core::num::NonZeroU32;

            fn present() -> LineSpan {
                let one = NonZeroU32::new(1).expect("one is positive");
                LineSpan::Present {
                    start: one,
                    count: one,
                }
            }

            #[test]
            fn returns_present_and_absent_after_sides() {
                let present_after =
                    Hunk::new(present(), present()).expect("a modification hunk must build");
                let absent = LineSpan::Absent { after: 6 };
                let absent_after =
                    Hunk::new(present(), absent).expect("a deletion hunk must build");

                assert_eq!(present_after.after(), present());
                assert_eq!(absent_after.after(), absent);
            }
        }

        mod new {
            use crate::model::selector::{Error, Hunk, LineSpan};
            use core::num::NonZeroU32;

            /// A present span of `count` lines starting at `start`.
            fn present(start: u32, count: u32) -> LineSpan {
                LineSpan::Present {
                    start: NonZeroU32::new(start).expect("the fixture start must be positive"),
                    count: NonZeroU32::new(count).expect("the fixture count must be positive"),
                }
            }

            #[test]
            fn accepts_a_modification_present_on_both_sides() {
                let hunk = Hunk::new(present(3, 2), present(3, 4)).expect("a modification builds");
                assert_eq!(hunk.before(), present(3, 2));
                assert_eq!(hunk.after(), present(3, 4));
            }

            #[test]
            fn accepts_an_insertion_absent_on_the_before_side() {
                let hunk = Hunk::new(LineSpan::Absent { after: 0 }, present(1, 3))
                    .expect("an insertion builds");
                assert_eq!(hunk.before(), LineSpan::Absent { after: 0 });
            }

            #[test]
            fn accepts_a_deletion_absent_on_the_after_side() {
                let hunk = Hunk::new(present(7, 2), LineSpan::Absent { after: 6 })
                    .expect("a deletion builds");
                assert_eq!(hunk.after(), LineSpan::Absent { after: 6 });
            }

            #[test]
            fn rejects_a_hunk_absent_on_both_sides() {
                assert_eq!(
                    Hunk::new(LineSpan::Absent { after: 0 }, LineSpan::Absent { after: 0 }),
                    Err(Error::EmptyHunk)
                );
            }
        }
    }

    mod rename {
        mod score {
            use super::super::path;
            use crate::model::selector::{Rename, SimilarityScore};

            #[test]
            fn returns_the_stored_similarity_score() {
                let score = SimilarityScore::new(75).expect("the fixture score must build");
                let rename = Rename::new(path("src/old.rs"), path("src/new.rs"), score)
                    .expect("distinct paths must form a rename");

                assert_eq!(rename.score(), score);
            }
        }

        mod to {
            use super::super::path;
            use crate::model::selector::{PURE_RENAME_SCORE, Rename, SimilarityScore};

            #[test]
            fn returns_the_after_side_path() {
                let before = path("src/old.rs");
                let after = path("src/new.rs");
                let score =
                    SimilarityScore::new(PURE_RENAME_SCORE).expect("the exact score must build");
                let rename = Rename::new(before, after.clone(), score)
                    .expect("distinct paths must form a rename");

                assert_eq!(rename.to(), &after);
            }
        }

        mod from {
            use super::super::path;
            use crate::model::selector::{PURE_RENAME_SCORE, Rename, SimilarityScore};

            #[test]
            fn returns_the_before_side_path() {
                let before = path("src/old.rs");
                let after = path("src/new.rs");
                let score =
                    SimilarityScore::new(PURE_RENAME_SCORE).expect("the exact score must build");
                let rename = Rename::new(before.clone(), after, score)
                    .expect("distinct paths must form a rename");

                assert_eq!(rename.from(), &before);
            }
        }

        mod new {
            use super::super::path;
            use crate::model::selector::{Error, PURE_RENAME_SCORE, Rename, SimilarityScore};

            /// The exact-rename score.
            fn exact() -> SimilarityScore {
                SimilarityScore::new(PURE_RENAME_SCORE).expect("the ceiling builds")
            }

            #[test]
            fn accepts_two_distinct_paths() {
                let rename = Rename::new(path("src/old.rs"), path("src/new.rs"), exact())
                    .expect("a move builds");
                assert_eq!(rename.from(), &path("src/old.rs"));
                assert_eq!(rename.to(), &path("src/new.rs"));
            }

            #[test]
            fn rejects_one_path_on_both_sides() {
                assert_eq!(
                    Rename::new(path("src/lib.rs"), path("src/lib.rs"), exact()),
                    Err(Error::IdentityRename {
                        path: path("src/lib.rs")
                    })
                );
            }
        }
    }

    mod file_change {
        mod hunks {
            use super::super::path;
            use crate::model::selector::{ChangeKind, FileChange, Hunk, LineSpan};
            use core::num::NonZeroU32;

            fn hunk(line: u32) -> Hunk {
                let positive_line = NonZeroU32::new(line).expect("fixture lines are positive");
                Hunk::new(
                    LineSpan::Present {
                        start: positive_line,
                        count: positive_line,
                    },
                    LineSpan::Present {
                        start: positive_line,
                        count: positive_line,
                    },
                )
                .expect("the fixture hunk must build")
            }

            #[test]
            fn preserves_empty_and_ordered_hunk_sequences() {
                let empty = FileChange::new(ChangeKind::Modified(path("logo.png")), Vec::new())
                    .expect("a binary modification must build");
                let hunks = vec![hunk(2), hunk(1)];
                let nonempty =
                    FileChange::new(ChangeKind::Modified(path("src/lib.rs")), hunks.clone())
                        .expect("a modification with hunks must build");

                assert!(empty.hunks().is_empty());
                assert_eq!(nonempty.hunks(), hunks);
            }
        }

        mod kind {
            use super::super::path;
            use crate::model::selector::{ChangeKind, FileChange};

            #[test]
            fn returns_the_change_kind_and_its_path() {
                let kind = ChangeKind::Modified(path("src/lib.rs"));
                let change = FileChange::new(kind.clone(), Vec::new())
                    .expect("the fixture modification must build");

                assert_eq!(change.kind(), &kind);
            }
        }

        mod new {
            use super::super::path;
            use crate::model::selector::{
                ChangeKind, Error, FileChange, Hunk, LineSpan, PURE_RENAME_SCORE, Rename,
                SimilarityScore,
            };
            use core::num::NonZeroU32;

            /// One fixture hunk.
            fn hunk() -> Hunk {
                let one = NonZeroU32::new(1).expect("one is positive");
                Hunk::new(
                    LineSpan::Present {
                        start: one,
                        count: one,
                    },
                    LineSpan::Present {
                        start: one,
                        count: one,
                    },
                )
                .expect("the fixture hunk builds")
            }

            /// A rename with the given similarity score.
            fn rename(score: u8) -> ChangeKind {
                ChangeKind::Renamed(
                    Rename::new(
                        path("src/old.rs"),
                        path("src/new.rs"),
                        SimilarityScore::new(score).expect("the fixture score builds"),
                    )
                    .expect("the fixture rename builds"),
                )
            }

            #[test]
            fn accepts_a_modification_with_hunks() {
                let change =
                    FileChange::new(ChangeKind::Modified(path("src/lib.rs")), vec![hunk()])
                        .expect("a modification builds");
                assert_eq!(change.hunks(), [hunk()]);
            }

            #[test]
            fn accepts_a_modification_without_hunks() {
                let change = FileChange::new(ChangeKind::Modified(path("logo.png")), Vec::new())
                    .expect("a binary modification builds");
                assert_eq!(change.hunks(), []);
            }

            #[test]
            fn accepts_an_exact_rename_without_hunks() {
                let change = FileChange::new(rename(PURE_RENAME_SCORE), Vec::new())
                    .expect("an exact rename builds");
                assert_eq!(change.hunks(), []);
            }

            #[test]
            fn accepts_an_inexact_rename_with_hunks() {
                let change =
                    FileChange::new(rename(80), vec![hunk()]).expect("an inexact rename builds");
                assert_eq!(change.hunks(), [hunk()]);
            }

            #[test]
            fn rejects_an_exact_rename_with_hunks() {
                assert_eq!(
                    FileChange::new(rename(PURE_RENAME_SCORE), vec![hunk()]),
                    Err(Error::RenameHunks {
                        score: PURE_RENAME_SCORE,
                        hunks: 1,
                    })
                );
            }

            #[test]
            fn rejects_an_inexact_rename_without_hunks() {
                assert_eq!(
                    FileChange::new(rename(80), Vec::new()),
                    Err(Error::RenameHunks {
                        score: 80,
                        hunks: 0,
                    })
                );
            }
        }
    }

    mod change_set {
        mod new {
            use super::super::path;
            use crate::model::selector::{ChangeKind, ChangeSet, Error, FileChange};

            /// A modification of one path with no hunks.
            fn modified(text: &str) -> FileChange {
                FileChange::new(ChangeKind::Modified(path(text)), Vec::new())
                    .expect("the fixture change builds")
            }

            #[test]
            fn accepts_an_empty_set() {
                let set = ChangeSet::new(Vec::new()).expect("an empty set builds");
                assert!(set.is_empty());
            }

            #[test]
            fn orders_changes_canonically_regardless_of_input_order() {
                let forward = ChangeSet::new(vec![modified("a.rs"), modified("b.rs")])
                    .expect("two changes build");
                let reversed = ChangeSet::new(vec![modified("b.rs"), modified("a.rs")])
                    .expect("two changes build");
                assert_eq!(
                    forward.changes().collect::<Vec<&FileChange>>(),
                    reversed.changes().collect::<Vec<&FileChange>>()
                );
            }

            #[test]
            fn accepts_one_change() {
                let set = ChangeSet::new(vec![modified("src/lib.rs")]).expect("one change builds");
                assert_eq!(set.len(), 1);
            }

            #[test]
            fn rejects_two_changes_for_one_path() {
                assert_eq!(
                    ChangeSet::new(vec![modified("src/lib.rs"), modified("src/lib.rs")]),
                    Err(Error::DuplicatePath {
                        path: path("src/lib.rs")
                    })
                );
            }
        }

        mod len {
            use super::super::path;
            use crate::model::selector::{ChangeKind, ChangeSet, FileChange};

            #[test]
            fn counts_canonical_changes() {
                let empty = ChangeSet::new(Vec::new()).expect("an empty set must build");
                let changes = ["b.rs", "a.rs"]
                    .into_iter()
                    .map(|name| {
                        FileChange::new(ChangeKind::Modified(path(name)), Vec::new())
                            .expect("the fixture change must build")
                    })
                    .collect();
                let nonempty = ChangeSet::new(changes).expect("distinct changes must build");

                assert_eq!(empty.len(), 0);
                assert_eq!(nonempty.len(), 2);
            }
        }

        mod is_empty {
            use super::super::path;
            use crate::model::selector::{ChangeKind, ChangeSet, FileChange};

            #[test]
            fn distinguishes_empty_and_nonempty_sets() {
                let empty = ChangeSet::new(Vec::new()).expect("an empty set must build");
                let change = FileChange::new(ChangeKind::Modified(path("src/lib.rs")), Vec::new())
                    .expect("the fixture change must build");
                let nonempty = ChangeSet::new(vec![change]).expect("one change must build");

                assert!(empty.is_empty());
                assert!(!nonempty.is_empty());
            }
        }

        mod changes {
            use super::super::path;
            use crate::model::selector::{ChangeKind, ChangeSet, FileChange};

            #[test]
            fn iterates_in_canonical_path_order() {
                let changes = ["b.rs", "a.rs"]
                    .into_iter()
                    .map(|name| {
                        FileChange::new(ChangeKind::Modified(path(name)), Vec::new())
                            .expect("the fixture change must build")
                    })
                    .collect();
                let set = ChangeSet::new(changes).expect("distinct changes must build");
                let observed: Vec<String> = set
                    .changes()
                    .map(|change| change.kind().key().to_string())
                    .collect();

                assert_eq!(observed, ["a.rs", "b.rs"]);
            }

            #[test]
            fn yields_nothing_for_an_empty_set() {
                let set = ChangeSet::new(Vec::new()).expect("an empty set must build");

                assert_eq!(set.changes().count(), 0);
            }
        }
    }

    mod dispatch {
        /// The `Dispatch::dispatch_name` contract.
        mod dispatch_name {
            use super::super::{commit_tree, object_id, range_dispatch};
            use crate::model::selector::Dispatch;

            #[test]
            fn names_every_dispatch_rule() {
                let pending = Dispatch::PendingCheckout {
                    head: commit_tree('b'),
                    checkout: object_id('c'),
                };
                let first_parent = Dispatch::FirstParent {
                    parent: commit_tree('a'),
                    head: commit_tree('b'),
                };
                let root = Dispatch::Root {
                    head: commit_tree('b'),
                };
                assert_eq!(
                    [
                        pending.dispatch_name(),
                        first_parent.dispatch_name(),
                        root.dispatch_name(),
                        Dispatch::EmptyTreeRange {
                            head: commit_tree('b')
                        }
                        .dispatch_name(),
                        range_dispatch().dispatch_name(),
                    ],
                    ["pending-checkout", "first-parent", "root", "range", "range"]
                );
            }
        }

        /// The `Dispatch::before_snapshot` contract.
        mod before_snapshot {
            use super::super::{commit_tree, object_id};
            use crate::model::selector::{Dispatch, SourceSnapshot};

            #[test]
            fn the_root_rule_starts_at_the_empty_tree() {
                let dispatch = Dispatch::Root {
                    head: commit_tree('b'),
                };
                assert_eq!(dispatch.before_snapshot(), SourceSnapshot::EmptyTree);
            }

            #[test]
            fn the_pending_checkout_rule_starts_at_head() {
                let dispatch = Dispatch::PendingCheckout {
                    head: commit_tree('b'),
                    checkout: object_id('c'),
                };
                assert_eq!(
                    dispatch.before_snapshot(),
                    SourceSnapshot::Commit(commit_tree('b'))
                );
            }

            #[test]
            fn the_first_parent_rule_starts_at_the_parent() {
                let dispatch = Dispatch::FirstParent {
                    parent: commit_tree('a'),
                    head: commit_tree('b'),
                };
                assert_eq!(
                    dispatch.before_snapshot(),
                    SourceSnapshot::Commit(commit_tree('a'))
                );
            }

            #[test]
            fn the_range_rule_starts_at_its_commit() {
                let dispatch = Dispatch::Range {
                    start: commit_tree('a'),
                    head: commit_tree('b'),
                };
                assert_eq!(
                    dispatch.before_snapshot(),
                    SourceSnapshot::Commit(commit_tree('a'))
                );
            }

            #[test]
            fn the_empty_tree_range_starts_at_the_empty_tree() {
                let dispatch = Dispatch::EmptyTreeRange {
                    head: commit_tree('b'),
                };
                assert_eq!(dispatch.before_snapshot(), SourceSnapshot::EmptyTree);
            }
        }

        /// The `Dispatch::after_snapshot` contract.
        mod after_snapshot {
            use super::super::{commit_tree, object_id, range_dispatch};
            use crate::model::selector::{AfterSnapshot, Dispatch};

            #[test]
            fn the_pending_checkout_rule_ends_at_the_capture() {
                let dispatch = Dispatch::PendingCheckout {
                    head: commit_tree('b'),
                    checkout: object_id('c'),
                };
                assert_eq!(
                    dispatch.after_snapshot(),
                    AfterSnapshot::Checkout {
                        tree: object_id('c')
                    }
                );
            }

            #[test]
            fn every_committed_rule_ends_at_head() {
                let dispatches = [
                    Dispatch::FirstParent {
                        parent: commit_tree('a'),
                        head: commit_tree('b'),
                    },
                    Dispatch::Root {
                        head: commit_tree('b'),
                    },
                    Dispatch::EmptyTreeRange {
                        head: commit_tree('b'),
                    },
                    range_dispatch(),
                ];
                for dispatch in dispatches {
                    assert_eq!(
                        dispatch.after_snapshot(),
                        AfterSnapshot::Commit(commit_tree('b'))
                    );
                }
            }
        }

        /// The `Dispatch::head` contract.
        mod head {
            use super::super::{commit_tree, object_id, range_dispatch};
            use crate::model::selector::Dispatch;

            #[test]
            fn the_pending_checkout_rule_anchors_at_the_recorded_head() {
                let dispatch = Dispatch::PendingCheckout {
                    head: commit_tree('b'),
                    checkout: object_id('c'),
                };
                assert_eq!(dispatch.head(), commit_tree('b'));
            }

            #[test]
            fn the_first_parent_rule_anchors_at_the_recorded_head() {
                let dispatch = Dispatch::FirstParent {
                    parent: commit_tree('a'),
                    head: commit_tree('b'),
                };
                assert_eq!(dispatch.head(), commit_tree('b'));
            }

            #[test]
            fn the_root_rule_anchors_at_the_recorded_head() {
                let dispatch = Dispatch::Root {
                    head: commit_tree('b'),
                };
                assert_eq!(dispatch.head(), commit_tree('b'));
            }

            #[test]
            fn the_empty_tree_range_anchors_at_the_recorded_head() {
                let dispatch = Dispatch::EmptyTreeRange {
                    head: commit_tree('b'),
                };
                assert_eq!(dispatch.head(), commit_tree('b'));
            }

            #[test]
            fn the_range_rule_anchors_at_the_recorded_head() {
                assert_eq!(range_dispatch().head(), commit_tree('b'));
            }
        }

        /// The `Dispatch::follows` contract.
        mod follows {
            use super::super::{commit_tree, object_id, range_dispatch};
            use crate::model::selector::{Dispatch, RevisionExpression, SelectorKind};

            /// One explicit-range selector kind.
            fn range() -> SelectorKind {
                SelectorKind::BaseToHead {
                    start: RevisionExpression::parse("base")
                        .expect("the fixture expression must parse"),
                }
            }

            #[test]
            fn current_change_rules_follow_only_the_shorthand() {
                let current = SelectorKind::CurrentChange;
                let range = range();
                let dispatches = [
                    Dispatch::PendingCheckout {
                        head: commit_tree('b'),
                        checkout: object_id('c'),
                    },
                    Dispatch::FirstParent {
                        parent: commit_tree('a'),
                        head: commit_tree('b'),
                    },
                    Dispatch::Root {
                        head: commit_tree('b'),
                    },
                ];
                for dispatch in dispatches {
                    assert!(dispatch.follows(&current));
                    assert!(!dispatch.follows(&range));
                }
            }

            #[test]
            fn range_rules_follow_only_an_explicit_range() {
                let current = SelectorKind::CurrentChange;
                let range = range();
                let dispatches = [
                    Dispatch::EmptyTreeRange {
                        head: commit_tree('b'),
                    },
                    range_dispatch(),
                ];
                for dispatch in dispatches {
                    assert!(dispatch.follows(&range));
                    assert!(!dispatch.follows(&current));
                }
            }
        }
    }

    mod similarity_score {
        mod new {
            use crate::model::selector::{Error, PURE_RENAME_SCORE, SimilarityScore};

            #[test]
            fn accepts_the_least_score() {
                let score = SimilarityScore::new(1).expect("the least score builds");
                assert_eq!(score.get(), 1);
            }

            #[test]
            fn accepts_the_exact_rename_score() {
                let score = SimilarityScore::new(PURE_RENAME_SCORE).expect("the ceiling builds");
                assert!(score.is_exact());
            }

            #[test]
            fn reports_a_lower_score_as_inexact() {
                let score = SimilarityScore::new(99).expect("a lower score builds");
                assert!(!score.is_exact());
            }

            #[test]
            fn rejects_zero() {
                assert_eq!(SimilarityScore::new(0), Err(Error::Score { score: 0 }));
            }

            #[test]
            fn rejects_one_past_the_exact_rename_score() {
                let score = PURE_RENAME_SCORE.wrapping_add(1);
                assert_eq!(SimilarityScore::new(score), Err(Error::Score { score }));
            }
        }

        mod is_exact {
            use crate::model::selector::{PURE_RENAME_SCORE, SimilarityScore};

            #[test]
            fn only_the_maximum_score_is_exact() {
                let exact =
                    SimilarityScore::new(PURE_RENAME_SCORE).expect("the exact score must build");
                let inexact = SimilarityScore::new(PURE_RENAME_SCORE - 1)
                    .expect("the inexact score must build");

                assert!(exact.is_exact());
                assert!(!inexact.is_exact());
            }
        }

        mod get {
            use crate::model::selector::SimilarityScore;

            #[test]
            fn returns_the_score_value() {
                let score = SimilarityScore::new(75).expect("the fixture score builds");

                assert_eq!(score.get(), 75);
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::selector::SimilarityScore;

                    #[test]
                    fn renders_the_score_as_its_number() {
                        let score = SimilarityScore::new(75).expect("the fixture score builds");
                        assert_eq!(score.to_string(), "75");
                    }
                }
            }
        }
    }

    mod change_kind {
        mod key {
            use super::super::path;
            use crate::model::selector::{ChangeKind, PURE_RENAME_SCORE, Rename, SimilarityScore};

            #[test]
            fn keys_an_addition_by_its_path() {
                assert_eq!(
                    *ChangeKind::Added(path("src/new.rs")).key(),
                    path("src/new.rs")
                );
            }

            #[test]
            fn keys_a_deletion_by_its_before_side_path() {
                assert_eq!(
                    *ChangeKind::Deleted(path("src/old.rs")).key(),
                    path("src/old.rs")
                );
            }

            #[test]
            fn keys_a_modification_by_its_path() {
                assert_eq!(
                    *ChangeKind::Modified(path("src/lib.rs")).key(),
                    path("src/lib.rs")
                );
            }

            #[test]
            fn keys_a_rename_by_its_after_side_path() {
                let rename = Rename::new(
                    path("src/old.rs"),
                    path("src/new.rs"),
                    SimilarityScore::new(PURE_RENAME_SCORE).expect("the fixture score builds"),
                )
                .expect("the fixture rename builds");
                assert_eq!(*ChangeKind::Renamed(rename).key(), path("src/new.rs"));
            }
        }

        mod name {
            use super::super::path;
            use crate::model::selector::{ChangeKind, PURE_RENAME_SCORE, Rename, SimilarityScore};

            #[test]
            fn names_every_change_kind() {
                let rename = Rename::new(
                    path("src/old.rs"),
                    path("src/new.rs"),
                    SimilarityScore::new(PURE_RENAME_SCORE).expect("the fixture score builds"),
                )
                .expect("the fixture rename builds");
                assert_eq!(
                    [
                        ChangeKind::Added(path("src/new.rs")).name(),
                        ChangeKind::Deleted(path("src/old.rs")).name(),
                        ChangeKind::Modified(path("src/lib.rs")).name(),
                        ChangeKind::Renamed(rename).name(),
                    ],
                    ["added", "deleted", "modified", "renamed"]
                );
            }
        }
    }

    mod resolved_change {
        mod selector {
            use super::super::{commit_tree, range_dispatch};
            use crate::model::selector::{ChangeSet, Dispatch, ResolvedChange, Selector};

            #[test]
            fn returns_the_composed_range_and_shorthand_selectors() {
                let empty = ChangeSet::new(Vec::new()).expect("an empty change set must build");
                let range = Selector::parse("main..").expect("the range selector must parse");
                let resolved_range =
                    ResolvedChange::compose(range.clone(), range_dispatch(), empty.clone())
                        .expect("the range selector and rule must compose");
                let shorthand = Selector::parse("HEAD").expect("the shorthand must parse");
                let resolved_shorthand = ResolvedChange::compose(
                    shorthand.clone(),
                    Dispatch::Root {
                        head: commit_tree('b'),
                    },
                    empty,
                )
                .expect("the shorthand and root rule must compose");

                assert_eq!(resolved_range.selector(), &range);
                assert_eq!(resolved_shorthand.selector(), &shorthand);
            }
        }

        mod dispatch {
            use super::super::{commit_tree, range_dispatch};
            use crate::model::selector::{ChangeSet, Dispatch, ResolvedChange, Selector};

            #[test]
            fn returns_the_recorded_range_and_root_rules() {
                let empty = ChangeSet::new(Vec::new()).expect("an empty change set must build");
                let range = range_dispatch();
                let resolved_range = ResolvedChange::compose(
                    Selector::parse("main..").expect("the range selector must parse"),
                    range,
                    empty.clone(),
                )
                .expect("the range selector and rule must compose");
                let root = Dispatch::Root {
                    head: commit_tree('b'),
                };
                let resolved_root = ResolvedChange::compose(
                    Selector::parse("HEAD").expect("the shorthand must parse"),
                    root,
                    empty,
                )
                .expect("the shorthand and root rule must compose");

                assert_eq!(resolved_range.dispatch(), range);
                assert_eq!(resolved_root.dispatch(), root);
            }
        }

        mod changes {
            use super::super::{path, range_dispatch};
            use crate::model::selector::{
                ChangeKind, ChangeSet, FileChange, ResolvedChange, Selector,
            };

            #[test]
            fn returns_the_composed_canonical_change_set() {
                let changes = ["b.rs", "a.rs"]
                    .into_iter()
                    .map(|name| {
                        FileChange::new(ChangeKind::Modified(path(name)), Vec::new())
                            .expect("the fixture change must build")
                    })
                    .collect();
                let expected =
                    ChangeSet::new(changes).expect("distinct fixture changes must build");
                let selector = Selector::parse("main..").expect("the range selector must parse");
                let resolved =
                    ResolvedChange::compose(selector, range_dispatch(), expected.clone())
                        .expect("the range selector and dispatch must compose");

                assert_eq!(resolved.changes(), &expected);
            }
        }

        /// The `ResolvedChange::compose` contract.
        mod compose {
            use super::super::{commit_tree, object_id, range_dispatch};
            use crate::model::selector::{ChangeSet, Dispatch, Error, ResolvedChange, Selector};

            /// An empty change set.
            fn changes() -> ChangeSet {
                ChangeSet::new(Vec::new()).expect("an empty set builds")
            }

            /// Parses a selector the fixtures require to be valid.
            fn selector(text: &str) -> Selector {
                Selector::parse(text).expect("the fixture selector must parse")
            }

            #[test]
            fn accepts_a_range_selector_through_the_range_rule() {
                let resolved =
                    ResolvedChange::compose(selector("main.."), range_dispatch(), changes())
                        .expect("a range resolves through the range rule");
                assert_eq!(resolved.dispatch(), range_dispatch());
            }

            #[test]
            fn accepts_the_shorthand_through_the_pending_checkout_rule() {
                let dispatch = Dispatch::PendingCheckout {
                    head: commit_tree('b'),
                    checkout: object_id('c'),
                };
                let resolved = ResolvedChange::compose(selector("HEAD"), dispatch, changes())
                    .expect("the shorthand resolves through the pending-checkout rule");
                assert_eq!(resolved.selector().original(), "HEAD");
            }

            #[test]
            fn accepts_the_shorthand_through_the_root_rule() {
                let dispatch = Dispatch::Root {
                    head: commit_tree('b'),
                };
                let resolved = ResolvedChange::compose(selector("HEAD"), dispatch, changes())
                    .expect("the shorthand resolves through the root rule");
                assert_eq!(resolved.dispatch(), dispatch);
            }

            #[test]
            fn rejects_the_shorthand_through_the_range_rule() {
                assert_eq!(
                    ResolvedChange::compose(selector("HEAD"), range_dispatch(), changes()),
                    Err(Error::DispatchMismatch {
                        selector: "current-change",
                        dispatch: "range",
                    })
                );
            }

            #[test]
            fn rejects_a_range_selector_through_the_root_rule() {
                let dispatch = Dispatch::Root {
                    head: commit_tree('b'),
                };
                assert_eq!(
                    ResolvedChange::compose(selector("main.."), dispatch, changes()),
                    Err(Error::DispatchMismatch {
                        selector: "base-to-head",
                        dispatch: "root",
                    })
                );
            }
        }
    }

    /// The `ResolvedChange::changes` contract.
    mod resolved_change_changes {
        use super::{path, range_dispatch};
        use crate::model::selector::{ChangeKind, ChangeSet, FileChange, ResolvedChange, Selector};

        #[test]
        fn reports_the_recorded_change_set() {
            let change = FileChange::new(ChangeKind::Modified(path("src/lib.rs")), Vec::new())
                .expect("the fixture change builds");
            let recorded = ChangeSet::new(vec![change]).expect("one change builds");
            let resolved = ResolvedChange::compose(
                Selector::parse("main..").expect("the fixture selector must parse"),
                range_dispatch(),
                recorded.clone(),
            )
            .expect("a range resolves through the range rule");
            assert_eq!(*resolved.changes(), recorded);
        }
    }
}

/// Property tests for selector identity, grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "property tests fail by panicking; the harness reports the message"
)]
mod proptests {
    use crate::model::repository::ObjectId;
    use crate::model::selector::{CommitTree, Dispatch};
    use proptest::prelude::{BoxedStrategy, Strategy as _, prop_oneof};
    use proptest::string::string_regex;

    /// Generated valid Git object identity.
    fn object_id() -> BoxedStrategy<ObjectId> {
        string_regex("[0-9a-f]{40}")
            .expect("the pattern must compile")
            .prop_map(|text| ObjectId::parse(&text).expect("the generated object ID must parse"))
            .boxed()
    }

    /// Generated commit and tree identity.
    fn commit_tree() -> BoxedStrategy<CommitTree> {
        (object_id(), object_id())
            .prop_map(|(commit, tree)| CommitTree { commit, tree })
            .boxed()
    }

    /// Generated dispatch identity across every closed variant.
    fn dispatch() -> BoxedStrategy<Dispatch> {
        prop_oneof![
            (commit_tree(), object_id())
                .prop_map(|(head, checkout)| { Dispatch::PendingCheckout { head, checkout } }),
            (commit_tree(), commit_tree())
                .prop_map(|(parent, head)| { Dispatch::FirstParent { parent, head } }),
            commit_tree().prop_map(|head| Dispatch::Root { head }),
            commit_tree().prop_map(|head| Dispatch::EmptyTreeRange { head }),
            (commit_tree(), commit_tree())
                .prop_map(|(start, head)| Dispatch::Range { start, head }),
        ]
        .boxed()
    }

    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::RepositoryPath;
                    use crate::model::selector::Error;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_fields_across_every_variant(
                            selector in "[a-z]{1,8}",
                            detail in "[a-z ]{1,16}",
                            component in "[a-z]{1,8}",
                            score in any::<u8>(),
                            hunks in any::<u8>(),
                        ) {
                            let path = RepositoryPath::parse(&component)
                                .expect("generated components must form paths");

                            prop_assert_eq!(
                                Error::Empty { domain: "selector" }.to_string(),
                                "selector must not be empty"
                            );
                            prop_assert_eq!(
                                Error::TooLong {
                                    domain: "selector",
                                    limit: 100,
                                    length: usize::from(score),
                                }.to_string(),
                                format!("selector is {score} bytes, above the 100-byte limit")
                            );
                            prop_assert_eq!(
                                Error::Malformed {
                                    domain: "selector",
                                    detail: detail.clone(),
                                }.to_string(),
                                format!("selector is malformed: {detail}")
                            );
                            prop_assert_eq!(
                                Error::UnsupportedForm {
                                    selector: selector.clone(),
                                    reason: "unsupported",
                                }.to_string(),
                                format!("selector {selector:?} is unsupported: unsupported")
                            );
                            prop_assert_eq!(
                                Error::MissingStart { selector: selector.clone() }.to_string(),
                                format!("selector {selector:?} is missing its range start")
                            );
                            prop_assert_eq!(
                                Error::Score { score }.to_string(),
                                format!("similarity score {score} is outside 1 through 100")
                            );
                            prop_assert_eq!(
                                Error::IdentityRename { path: path.clone() }.to_string(),
                                format!("rename names {component} on both sides")
                            );
                            prop_assert_eq!(
                                Error::RenameHunks {
                                    score,
                                    hunks: usize::from(hunks),
                                }.to_string(),
                                format!(
                                    "rename with similarity {score} carries {hunks} hunks; \
                                     an exact rename carries none and an inexact rename carries \
                                     at least one"
                                )
                            );
                            prop_assert_eq!(
                                Error::EmptyHunk.to_string(),
                                "a hunk must name lines on at least one side"
                            );
                            prop_assert_eq!(
                                Error::DuplicatePath { path }.to_string(),
                                format!("two changes claim the path {component}")
                            );
                            prop_assert_eq!(
                                Error::DispatchMismatch {
                                    selector: "current-change",
                                    dispatch: "range",
                                }.to_string(),
                                "a current-change selector cannot resolve through the range rule"
                            );
                        }
                    }
                }
            }
        }
    }

    mod revision_expression {
        mod parse {
            use crate::model::selector::{Error, MAX_REVISION_BYTES, RevisionExpression};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn accepts_generated_revision_spellings(
                    text in "[a-z][a-z0-9_/-]{0,31}",
                ) {
                    let expression = RevisionExpression::parse(&text)
                        .expect("the generated expression must parse");
                    prop_assert_eq!(expression.text(), text);
                }

                #[test]
                fn rejects_generated_leading_options_and_range_separators(
                    text in "[a-z]{1,16}",
                ) {
                    let leading_option = matches!(
                        RevisionExpression::parse(&format!("-{text}")),
                        Err(Error::Malformed { domain: "revision expression", .. })
                    );
                    let range_separator = matches!(
                        RevisionExpression::parse(&format!("{text}..HEAD")),
                        Err(Error::Malformed { domain: "revision expression", .. })
                    );
                    prop_assert!(leading_option);
                    prop_assert!(range_separator);
                }

                #[test]
                fn rejects_generated_empty_and_overlong_expressions(
                    suffix in "[a-z]{1,32}",
                ) {
                    let empty = RevisionExpression::parse("");
                    prop_assert_eq!(empty, Err(Error::Empty {
                        domain: "revision expression",
                    }));
                    let length = MAX_REVISION_BYTES.wrapping_add(suffix.len());
                    let overlong = RevisionExpression::parse(&"a".repeat(length));
                    prop_assert_eq!(overlong, Err(Error::TooLong {
                        domain: "revision expression",
                        limit: MAX_REVISION_BYTES,
                        length,
                    }));
                }

                #[test]
                fn rejects_generated_whitespace_and_control_characters(
                    text in "[a-z]{1,16}",
                ) {
                    let whitespace = RevisionExpression::parse(&format!("{text} {text}"));
                    let control = RevisionExpression::parse(&format!("{text}\0"));
                    let whitespace_rejected = matches!(whitespace, Err(Error::Malformed { .. }));
                    let control_rejected = matches!(control, Err(Error::Malformed { .. }));
                    prop_assert!(whitespace_rejected);
                    prop_assert!(control_rejected);
                }
            }
        }

        mod text {
            use crate::model::selector::RevisionExpression;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_each_generated_revision_spelling(
                    text in "[a-z][a-z0-9_/-]{0,31}",
                ) {
                    let expression = RevisionExpression::parse(&text)
                        .expect("generated revision text must parse");
                    prop_assert_eq!(expression.text(), text);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::selector::RevisionExpression;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_revision_text_unchanged(
                            text in "[a-z][a-z0-9_/-]{0,31}",
                        ) {
                            let expression = RevisionExpression::parse(&text)
                                .expect("generated revision text must parse");
                            prop_assert_eq!(expression.to_string(), text);
                        }
                    }
                }
            }
        }
    }

    mod similarity_score {
        mod new {
            use crate::model::selector::{Error, PURE_RENAME_SCORE, SimilarityScore};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn accepts_exactly_the_valid_score_range(score in any::<u8>()) {
                    let observed = SimilarityScore::new(score).map(SimilarityScore::get);
                    let expected = if (1..=PURE_RENAME_SCORE).contains(&score) {
                        Ok(score)
                    } else {
                        Err(Error::Score { score })
                    };
                    prop_assert_eq!(observed, expected);
                }
            }
        }

        mod is_exact {
            use crate::model::selector::{PURE_RENAME_SCORE, SimilarityScore};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn classifies_each_generated_valid_score(score in 1..=PURE_RENAME_SCORE) {
                    let value = SimilarityScore::new(score)
                        .expect("generated scores are within the valid range");
                    prop_assert_eq!(value.is_exact(), score == PURE_RENAME_SCORE);
                }
            }
        }

        mod get {
            use crate::model::selector::{PURE_RENAME_SCORE, SimilarityScore};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_every_generated_valid_score(score in 1..=PURE_RENAME_SCORE) {
                    let value = SimilarityScore::new(score)
                        .expect("generated scores are within the valid range");
                    prop_assert_eq!(value.get(), score);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::selector::{PURE_RENAME_SCORE, SimilarityScore};
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_each_generated_valid_score(score in 1..=PURE_RENAME_SCORE) {
                            let value = SimilarityScore::new(score)
                                .expect("generated scores are within the valid range");
                            prop_assert_eq!(value.to_string(), score.to_string());
                        }
                    }
                }
            }
        }
    }

    mod change_kind {
        mod key {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{ChangeKind, PURE_RENAME_SCORE, Rename, SimilarityScore};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn keys_generated_changes_by_their_canonical_path(
                    old_name in "[a-z]{1,8}",
                    new_name in "[a-z]{1,8}",
                ) {
                    let old = RepositoryPath::parse(&format!("{old_name}-old"))
                        .expect("generated old paths must parse");
                    let new = RepositoryPath::parse(&format!("{new_name}-new"))
                        .expect("generated new paths must parse");
                    let score = SimilarityScore::new(PURE_RENAME_SCORE)
                        .expect("the exact score must build");
                    let rename = Rename::new(old.clone(), new.clone(), score)
                        .expect("generated distinct paths must form a rename");
                    let added = ChangeKind::Added(new.clone());
                    let deleted = ChangeKind::Deleted(old.clone());
                    let modified = ChangeKind::Modified(new.clone());
                    let renamed = ChangeKind::Renamed(rename);

                    prop_assert_eq!(added.key(), &new);
                    prop_assert_eq!(deleted.key(), &old);
                    prop_assert_eq!(modified.key(), &new);
                    prop_assert_eq!(renamed.key(), &new);
                }
            }
        }

        mod name {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{ChangeKind, PURE_RENAME_SCORE, Rename, SimilarityScore};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn names_every_kind_with_generated_paths(name in "[a-z]{1,8}") {
                    let old = RepositoryPath::parse(&format!("{name}-old"))
                        .expect("generated old paths must parse");
                    let new = RepositoryPath::parse(&format!("{name}-new"))
                        .expect("generated new paths must parse");
                    let score = SimilarityScore::new(PURE_RENAME_SCORE)
                        .expect("the exact score must build");
                    let rename = Rename::new(old.clone(), new.clone(), score)
                        .expect("generated distinct paths must form a rename");

                    prop_assert_eq!(ChangeKind::Added(new.clone()).name(), "added");
                    prop_assert_eq!(ChangeKind::Deleted(old).name(), "deleted");
                    prop_assert_eq!(ChangeKind::Modified(new).name(), "modified");
                    prop_assert_eq!(ChangeKind::Renamed(rename).name(), "renamed");
                }
            }
        }
    }

    mod dispatch {
        /// The `Dispatch::dispatch_name` contract.
        mod dispatch_name {
            use super::super::dispatch;
            use crate::model::selector::Dispatch;
            use proptest::prelude::{prop_assert_eq, proptest};

            proptest! {
            #[test]
            fn returns_the_stable_rule_name(dispatch in dispatch()) {
                let expected = match dispatch {
                    Dispatch::PendingCheckout { .. } => "pending-checkout",
                    Dispatch::FirstParent { .. } => "first-parent",
                    Dispatch::Root { .. } => "root",
                    Dispatch::EmptyTreeRange { .. } | Dispatch::Range { .. } => "range",
                };
                prop_assert_eq!(dispatch.dispatch_name(), expected);
            }
            }
        }

        /// The `Dispatch::before_snapshot` contract.
        mod before_snapshot {
            use super::super::dispatch;
            use crate::model::selector::{Dispatch, SourceSnapshot};
            use proptest::prelude::{prop_assert_eq, proptest};

            proptest! {
                #[test]
                fn returns_the_variant_owned_before_side(dispatch in dispatch()) {
                    let expected = match dispatch {
                        Dispatch::PendingCheckout { head, .. } => SourceSnapshot::Commit(head),
                        Dispatch::FirstParent { parent, .. } => SourceSnapshot::Commit(parent),
                        Dispatch::Root { .. } | Dispatch::EmptyTreeRange { .. } => {
                            SourceSnapshot::EmptyTree
                        }
                        Dispatch::Range { start, .. } => SourceSnapshot::Commit(start),
                    };
                    prop_assert_eq!(dispatch.before_snapshot(), expected);
                }
            }
        }

        /// The `Dispatch::after_snapshot` contract.
        mod after_snapshot {
            use super::super::dispatch;
            use crate::model::selector::{AfterSnapshot, Dispatch};
            use proptest::prelude::{prop_assert_eq, proptest};

            proptest! {
                #[test]
                fn returns_the_variant_owned_after_side(dispatch in dispatch()) {
                    let expected = match dispatch {
                        Dispatch::PendingCheckout { checkout, .. } => {
                            AfterSnapshot::Checkout { tree: checkout }
                        }
                        Dispatch::FirstParent { head, .. }
                        | Dispatch::Root { head }
                        | Dispatch::EmptyTreeRange { head }
                        | Dispatch::Range { head, .. } => AfterSnapshot::Commit(head),
                    };
                    prop_assert_eq!(dispatch.after_snapshot(), expected);
                }
            }
        }

        /// The `Dispatch::head` contract.
        mod head {
            use super::super::dispatch;
            use crate::model::selector::Dispatch;
            use proptest::prelude::{prop_assert_eq, proptest};

            proptest! {
                #[test]
                fn returns_the_variant_owned_head(dispatch in dispatch()) {
                    let expected = match dispatch {
                        Dispatch::PendingCheckout { head, .. }
                        | Dispatch::FirstParent { head, .. }
                        | Dispatch::Root { head }
                        | Dispatch::EmptyTreeRange { head }
                        | Dispatch::Range { head, .. } => head,
                    };
                    prop_assert_eq!(dispatch.head(), expected);
                }
            }
        }

        /// The `Dispatch::follows` contract.
        mod follows {
            use super::super::dispatch;
            use crate::model::selector::{Dispatch, RevisionExpression, SelectorKind};
            use proptest::prelude::{Strategy as _, prop_assert_eq, prop_oneof, proptest};
            use proptest::strategy::Just;
            use proptest::string::string_regex;

            proptest! {
                #[test]
                fn accepts_exactly_the_selector_family_owned_by_the_rule(
                    dispatch in dispatch(),
                    kind in prop_oneof![
                        Just(SelectorKind::CurrentChange),
                        string_regex("[a-z][a-z0-9]{0,15}")
                            .expect("the pattern must compile")
                            .prop_map(|start| SelectorKind::BaseToHead {
                                start: RevisionExpression::parse(&start)
                                    .expect("the generated expression must parse"),
                            }),
                    ],
                ) {
                    let range_rule = matches!(
                        dispatch,
                        Dispatch::EmptyTreeRange { .. } | Dispatch::Range { .. }
                    );
                    let range_selector = matches!(kind, SelectorKind::BaseToHead { .. });
                    prop_assert_eq!(dispatch.follows(&kind), range_rule == range_selector);
                }
            }
        }
    }

    mod resolved_change {
        mod selector {
            use super::super::dispatch;
            use crate::model::selector::{ChangeSet, Dispatch, ResolvedChange, Selector};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_each_generated_compatible_selector(
                    rule in dispatch(),
                    start in "[a-z]{1,8}",
                ) {
                    let selector_text = match rule {
                        Dispatch::EmptyTreeRange { .. } | Dispatch::Range { .. } => {
                            format!("{start}..")
                        }
                        Dispatch::PendingCheckout { .. }
                        | Dispatch::FirstParent { .. }
                        | Dispatch::Root { .. } => "HEAD".to_owned(),
                    };
                    let selector = Selector::parse(&selector_text)
                        .expect("the compatible selector must parse");
                    let empty = ChangeSet::new(Vec::new())
                        .expect("an empty change set must build");
                    let resolved = ResolvedChange::compose(selector.clone(), rule, empty)
                        .expect("the generated compatible pair must compose");

                    prop_assert_eq!(resolved.selector(), &selector);
                }
            }
        }

        mod dispatch {
            use super::super::dispatch;
            use crate::model::selector::{ChangeSet, Dispatch, ResolvedChange, Selector};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_each_generated_compatible_dispatch(rule in dispatch()) {
                    let selector_text = match rule {
                        Dispatch::EmptyTreeRange { .. } | Dispatch::Range { .. } => "base..",
                        Dispatch::PendingCheckout { .. }
                        | Dispatch::FirstParent { .. }
                        | Dispatch::Root { .. } => "HEAD",
                    };
                    let selector = Selector::parse(selector_text)
                        .expect("the compatible selector must parse");
                    let empty = ChangeSet::new(Vec::new())
                        .expect("an empty change set must build");
                    let resolved = ResolvedChange::compose(selector, rule, empty)
                        .expect("the generated compatible pair must compose");

                    prop_assert_eq!(resolved.dispatch(), rule);
                }
            }
        }

        mod changes {
            use super::super::commit_tree;
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{
                ChangeKind, ChangeSet, Dispatch, FileChange, ResolvedChange, Selector,
            };
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_composed_change_sets(
                    head in commit_tree(),
                    names in prop::collection::vec("[a-z]{1,8}", 0..6),
                ) {
                    let mut unique = names;
                    unique.sort();
                    unique.dedup();
                    let changes = unique.iter().map(|name| {
                        let path = RepositoryPath::parse(name)
                            .expect("generated names must form paths");
                        FileChange::new(ChangeKind::Modified(path), Vec::new())
                            .expect("generated modifications must build")
                    }).collect();
                    let expected = ChangeSet::new(changes)
                        .expect("generated distinct changes must build");
                    let selector = Selector::parse("HEAD")
                        .expect("the shorthand selector must parse");
                    let resolved = ResolvedChange::compose(
                        selector,
                        Dispatch::Root { head },
                        expected.clone(),
                    ).expect("the shorthand and root dispatch must compose");

                    prop_assert_eq!(resolved.changes(), &expected);
                }
            }
        }

        /// The `ResolvedChange::compose` contract.
        mod compose {
            use super::super::dispatch;
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{
                ChangeKind, ChangeSet, Error, FileChange, ResolvedChange, Selector,
            };
            use proptest::collection::vec;
            use proptest::prelude::{any, prop_assert, prop_assert_eq, proptest};
            use proptest::string::string_regex;

            proptest! {
            #[test]
            fn accepts_exactly_compatible_selector_dispatch_pairs_and_preserves_changes(
                dispatch in dispatch(),
                range_selector in any::<bool>(),
                generated_names in vec(
                    string_regex("[a-z]{1,8}").expect("the pattern must compile"),
                    0..6,
                ),
            ) {
                let selector = if range_selector {
                    Selector::parse("base..").expect("the range selector must parse")
                } else {
                    Selector::parse("HEAD").expect("the shorthand must parse")
                };
                let mut names = generated_names;
                names.sort();
                names.dedup();
                let changes = ChangeSet::new(
                    names
                        .into_iter()
                        .map(|name| {
                            let path = RepositoryPath::parse(&name)
                                .expect("the generated path must parse");
                            FileChange::new(ChangeKind::Modified(path), Vec::new())
                                .expect("the generated change must build")
                        })
                        .collect(),
                )
                .expect("distinct generated paths must compose");
                let compatible = dispatch.follows(selector.kind());
                let expected_selector = selector.kind().name();
                let expected_dispatch = dispatch.dispatch_name();

                let result = ResolvedChange::compose(selector, dispatch, changes.clone());

                match result {
                    Ok(resolved) => {
                        prop_assert!(compatible);
                        prop_assert_eq!(resolved.dispatch(), dispatch);
                        prop_assert_eq!(resolved.changes(), &changes);
                    }
                    Err(Error::DispatchMismatch {
                        selector: refused_selector,
                        dispatch: refused_dispatch,
                    }) => {
                        prop_assert!(!compatible);
                        prop_assert_eq!(refused_selector, expected_selector);
                        prop_assert_eq!(refused_dispatch, expected_dispatch);
                    }
                    Err(error) => prop_assert!(false, "unexpected composition refusal: {error}"),
                }
            }
            }
        }
    }

    mod selector_kind {
        mod name {
            use crate::model::selector::{RevisionExpression, SelectorKind};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn names_each_generated_range_and_current_change(
                    start in "[a-z][a-z0-9]{0,15}",
                ) {
                    let range = SelectorKind::BaseToHead {
                        start: RevisionExpression::parse(&start)
                            .expect("the generated range start must parse"),
                    };

                    prop_assert_eq!(SelectorKind::CurrentChange.name(), "current-change");
                    prop_assert_eq!(range.name(), "base-to-head");
                }
            }
        }
    }

    mod selector {
        mod original {
            use crate::model::selector::Selector;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_generated_range_spellings(
                    start in "[a-z][a-z0-9]{0,15}",
                    explicit_end in any::<bool>(),
                ) {
                    let spelling = if explicit_end {
                        format!("{start}..HEAD")
                    } else {
                        format!("{start}..")
                    };
                    let selector = Selector::parse(&spelling)
                        .expect("the generated selector must parse");

                    prop_assert_eq!(selector.original(), spelling);
                }
            }
        }

        mod kind {
            use crate::model::selector::{Selector, SelectorKind};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_shorthand_and_range_normal_forms(
                    start in "[a-z][a-z0-9]{0,15}",
                ) {
                    let current = Selector::parse("HEAD")
                        .expect("the shorthand must parse");
                    let range = Selector::parse(&format!("{start}..HEAD"))
                        .expect("the generated range must parse");
                    let expected_start = start.as_str();

                    prop_assert_eq!(current.kind(), &SelectorKind::CurrentChange);
                    match range.kind() {
                        SelectorKind::BaseToHead { start: expression } => {
                            prop_assert_eq!(expression.text(), expected_start);
                        }
                        SelectorKind::CurrentChange => {
                            prop_assert!(false, "a range cannot normalize to current change");
                        }
                    }
                }
            }
        }

        /// The `Selector::parse` contract.
        mod parse {
            use crate::model::selector::{Error, MAX_SELECTOR_BYTES, Selector, SelectorKind};
            use proptest::prelude::{prop_assert_eq, proptest};
            use proptest::string::string_regex;

            proptest! {
                #[test]
                fn equivalent_end_spellings_share_one_normal_form(
                    start in string_regex("[a-z][a-z0-9]{0,15}").expect("the pattern must compile")
                ) {
                    let omitted = Selector::parse(&format!("{start}.."))
                        .expect("an omitted end must parse");
                    let explicit = Selector::parse(&format!("{start}..HEAD"))
                        .expect("an explicit end must parse");
                    prop_assert_eq!(omitted.kind(), explicit.kind());
                }

                #[test]
                fn the_normal_form_keeps_only_the_start(
                    start in string_regex("[a-z][a-z0-9]{0,15}").expect("the pattern must compile")
                ) {
                    let selector = Selector::parse(&format!("{start}.."))
                        .expect("an omitted end must parse");
                    let parsed = match selector.kind().clone() {
                        SelectorKind::BaseToHead { start: expression } => expression.text().to_owned(),
                        SelectorKind::CurrentChange => String::new(),
                    };
                    prop_assert_eq!(parsed, start);
                }

                #[test]
                fn rejects_generated_overlong_selectors(
                    suffix in "[a-z]{1,32}",
                ) {
                    let length = MAX_SELECTOR_BYTES.wrapping_add(suffix.len());
                    let selector = format!("{}{suffix}", "a".repeat(MAX_SELECTOR_BYTES));

                    prop_assert_eq!(
                        Selector::parse(&selector),
                        Err(Error::TooLong {
                            domain: "selector",
                            limit: MAX_SELECTOR_BYTES,
                            length,
                        })
                    );
                }

                #[test]
                fn rejects_generated_standalone_revisions(
                    revision in "[a-z]{1,16}",
                ) {
                    prop_assert_eq!(
                        Selector::parse(&revision),
                        Err(Error::UnsupportedForm {
                            selector: revision,
                            reason: "standalone revisions are outside the initial selector language",
                        })
                    );
                }
            }
        }
    }

    mod hunk {
        mod before {
            use crate::model::selector::{Hunk, LineSpan};
            use core::num::NonZeroU32;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_present_or_absent_before_sides(
                    before_line in any::<u16>(),
                    before_count in any::<u16>(),
                    attachment in any::<u16>(),
                    after_line in any::<u16>(),
                    absent in any::<bool>(),
                ) {
                    let one = NonZeroU32::new(1).expect("one is positive");
                    let before = if absent {
                        LineSpan::Absent { after: u32::from(attachment) }
                    } else {
                        LineSpan::Present {
                            start: NonZeroU32::new(u32::from(before_line) + 1)
                                .expect("generated starts are positive"),
                            count: NonZeroU32::new(u32::from(before_count) + 1)
                                .expect("generated counts are positive"),
                        }
                    };
                    let after = LineSpan::Present {
                        start: NonZeroU32::new(u32::from(after_line) + 1)
                            .expect("generated starts are positive"),
                        count: one,
                    };
                    let hunk = Hunk::new(before, after)
                        .expect("a present after-side makes a valid hunk");

                    prop_assert_eq!(hunk.before(), before);
                }
            }
        }

        mod after {
            use crate::model::selector::{Hunk, LineSpan};
            use core::num::NonZeroU32;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_present_or_absent_after_sides(
                    before_line in any::<u16>(),
                    after_line in any::<u16>(),
                    after_count in any::<u16>(),
                    attachment in any::<u16>(),
                    absent in any::<bool>(),
                ) {
                    let one = NonZeroU32::new(1).expect("one is positive");
                    let before = LineSpan::Present {
                        start: NonZeroU32::new(u32::from(before_line) + 1)
                            .expect("generated starts are positive"),
                        count: one,
                    };
                    let after = if absent {
                        LineSpan::Absent { after: u32::from(attachment) }
                    } else {
                        LineSpan::Present {
                            start: NonZeroU32::new(u32::from(after_line) + 1)
                                .expect("generated starts are positive"),
                            count: NonZeroU32::new(u32::from(after_count) + 1)
                                .expect("generated counts are positive"),
                        }
                    };
                    let hunk = Hunk::new(before, after)
                        .expect("a present before-side makes a valid hunk");

                    prop_assert_eq!(hunk.after(), after);
                }
            }
        }

        mod new {
            use crate::model::selector::{Error, Hunk, LineSpan};
            use core::num::NonZeroU32;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn refuses_only_two_generated_absent_sides(
                    before_line in any::<u16>(),
                    after_line in any::<u16>(),
                    before_absent in any::<bool>(),
                    after_absent in any::<bool>(),
                ) {
                    let one = NonZeroU32::new(1).expect("one is positive");
                    let before = if before_absent {
                        LineSpan::Absent { after: u32::from(before_line) }
                    } else {
                        LineSpan::Present {
                            start: NonZeroU32::new(u32::from(before_line) + 1)
                                .expect("generated starts are positive"),
                            count: one,
                        }
                    };
                    let after = if after_absent {
                        LineSpan::Absent { after: u32::from(after_line) }
                    } else {
                        LineSpan::Present {
                            start: NonZeroU32::new(u32::from(after_line) + 1)
                                .expect("generated starts are positive"),
                            count: one,
                        }
                    };
                    let observed = Hunk::new(before, after)
                        .map(|hunk| (hunk.before(), hunk.after()));
                    let expected = if before_absent && after_absent {
                        Err(Error::EmptyHunk)
                    } else {
                        Ok((before, after))
                    };

                    prop_assert_eq!(observed, expected);
                }
            }
        }
    }

    mod rename {
        mod score {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{PURE_RENAME_SCORE, Rename, SimilarityScore};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_each_generated_valid_similarity_score(
                    score_value in 1..=PURE_RENAME_SCORE,
                ) {
                    let before = RepositoryPath::parse("src/old.rs")
                        .expect("the fixture old path must parse");
                    let after = RepositoryPath::parse("src/new.rs")
                        .expect("the fixture new path must parse");
                    let score = SimilarityScore::new(score_value)
                        .expect("generated scores are valid");
                    let rename = Rename::new(before, after, score)
                        .expect("distinct paths must form a rename");

                    prop_assert_eq!(rename.score(), score);
                }
            }
        }

        mod to {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{PURE_RENAME_SCORE, Rename, SimilarityScore};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_after_side_paths(
                    old_name in "[a-z]{1,8}",
                    new_name in "[a-z]{1,8}",
                    score_value in 1..=PURE_RENAME_SCORE,
                ) {
                    let before = RepositoryPath::parse(&format!("{old_name}-old"))
                        .expect("generated old paths must parse");
                    let after = RepositoryPath::parse(&format!("{new_name}-new"))
                        .expect("generated new paths must parse");
                    let score = SimilarityScore::new(score_value)
                        .expect("generated scores are valid");
                    let rename = Rename::new(before, after.clone(), score)
                        .expect("generated distinct paths must form a rename");

                    prop_assert_eq!(rename.to(), &after);
                }
            }
        }

        mod from {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{PURE_RENAME_SCORE, Rename, SimilarityScore};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_before_side_paths(
                    old_name in "[a-z]{1,8}",
                    new_name in "[a-z]{1,8}",
                    score_value in 1..=PURE_RENAME_SCORE,
                ) {
                    let before = RepositoryPath::parse(&format!("{old_name}-old"))
                        .expect("generated old paths must parse");
                    let after = RepositoryPath::parse(&format!("{new_name}-new"))
                        .expect("generated new paths must parse");
                    let score = SimilarityScore::new(score_value)
                        .expect("generated scores are valid");
                    let rename = Rename::new(before.clone(), after, score)
                        .expect("generated distinct paths must form a rename");

                    prop_assert_eq!(rename.from(), &before);
                }
            }
        }

        mod new {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{Error, PURE_RENAME_SCORE, Rename, SimilarityScore};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn accepts_distinct_generated_paths_and_refuses_identity(
                    old_name in "[a-z]{1,8}",
                    new_name in "[a-z]{1,8}",
                    score_value in 1..=PURE_RENAME_SCORE,
                ) {
                    let identity = RepositoryPath::parse(&old_name)
                        .expect("generated identity paths must parse");
                    let before = RepositoryPath::parse(&format!("{old_name}-old"))
                        .expect("generated old paths must parse");
                    let after = RepositoryPath::parse(&format!("{new_name}-new"))
                        .expect("generated new paths must parse");
                    let score = SimilarityScore::new(score_value)
                        .expect("generated scores are valid");

                    prop_assert_eq!(
                        Rename::new(identity.clone(), identity.clone(), score),
                        Err(Error::IdentityRename { path: identity }),
                    );
                    let rename = Rename::new(before.clone(), after.clone(), score)
                        .expect("generated distinct paths must form a rename");
                    prop_assert_eq!(rename.from(), &before);
                    prop_assert_eq!(rename.to(), &after);
                    prop_assert_eq!(rename.score(), score);
                }
            }
        }
    }

    mod file_change {
        mod hunks {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{ChangeKind, FileChange, Hunk, LineSpan};
            use core::num::NonZeroU32;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_hunk_sequences(
                    lines in prop::collection::vec(any::<u8>(), 0..8),
                ) {
                    let hunks = lines.into_iter().map(|byte| {
                        let line = NonZeroU32::new(u32::from(byte) + 1)
                            .expect("generated lines are positive");
                        Hunk::new(
                            LineSpan::Present { start: line, count: line },
                            LineSpan::Present { start: line, count: line },
                        ).expect("generated hunks must build")
                    }).collect::<Vec<_>>();
                    let path = RepositoryPath::parse("src/lib.rs")
                        .expect("the fixture path must parse");
                    let change = FileChange::new(
                        ChangeKind::Modified(path),
                        hunks.clone(),
                    ).expect("a modification with generated hunks must build");

                    prop_assert_eq!(change.hunks(), hunks);
                }
            }
        }

        mod kind {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{
                ChangeKind, FileChange, PURE_RENAME_SCORE, Rename, SimilarityScore,
            };
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_generated_change_kinds(name in "[a-z]{1,8}") {
                    let old = RepositoryPath::parse(&format!("{name}-old"))
                        .expect("generated old paths must parse");
                    let new = RepositoryPath::parse(&format!("{name}-new"))
                        .expect("generated new paths must parse");
                    let score = SimilarityScore::new(PURE_RENAME_SCORE)
                        .expect("the exact score must build");
                    let rename = Rename::new(old.clone(), new.clone(), score)
                        .expect("generated distinct paths must form a rename");
                    let kinds = [
                        ChangeKind::Added(new.clone()),
                        ChangeKind::Deleted(old),
                        ChangeKind::Modified(new),
                        ChangeKind::Renamed(rename),
                    ];

                    for kind in kinds {
                        let change = FileChange::new(kind.clone(), Vec::new())
                            .expect("each generated kind must build without hunks");
                        prop_assert_eq!(change.kind(), &kind);
                    }
                }
            }
        }

        mod new {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{
                ChangeKind, Error, FileChange, Hunk, LineSpan, PURE_RENAME_SCORE, Rename,
                SimilarityScore,
            };
            use core::num::NonZeroU32;
            use proptest::prelude::*;

            const MAX_GENERATED_HUNKS: u8 = 4;

            proptest! {
                #[test]
                fn accepts_exactly_compatible_generated_rename_hunks(
                    score in 1..=PURE_RENAME_SCORE,
                    count_byte in 0..MAX_GENERATED_HUNKS,
                ) {
                    let count = usize::from(count_byte);
                    let old = RepositoryPath::parse("src/old.rs")
                        .expect("the fixture old path must parse");
                    let new = RepositoryPath::parse("src/new.rs")
                        .expect("the fixture new path must parse");
                    let rename_score = SimilarityScore::new(score)
                        .expect("generated scores are valid");
                    let rename = Rename::new(old.clone(), new, rename_score)
                        .expect("distinct fixture paths must form a rename");
                    let one = NonZeroU32::new(1).expect("one is positive");
                    let hunk = Hunk::new(
                        LineSpan::Present { start: one, count: one },
                        LineSpan::Present { start: one, count: one },
                    ).expect("the fixture hunk must build");
                    let hunks = vec![hunk; count];
                    let observed = FileChange::new(
                        ChangeKind::Renamed(rename),
                        hunks.clone(),
                    ).map(|change| change.hunks().len());
                    let expected = if (score == PURE_RENAME_SCORE) == hunks.is_empty() {
                        Ok(count)
                    } else {
                        Err(Error::RenameHunks { score, hunks: count })
                    };

                    prop_assert_eq!(observed, expected);
                    prop_assert_eq!(
                        FileChange::new(ChangeKind::Modified(old), hunks)
                            .map(|change| change.hunks().len()),
                        Ok(count),
                    );
                }
            }
        }
    }

    mod change_set {
        mod new {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{ChangeKind, ChangeSet, Error, FileChange};
            use proptest::collection::vec;
            use proptest::prelude::{prop_assert, prop_assert_eq, proptest};
            use proptest::string::string_regex;

            proptest! {
                #[test]
                fn reversing_the_input_never_changes_the_canonical_order(
                    names in vec(
                        string_regex("[a-z]{1,6}").expect("the pattern must compile"),
                        0..6,
                    ),
                ) {
                    let mut unique: Vec<String> = names;
                    unique.sort();
                    unique.dedup();
                    let build = |order: &[String]| -> ChangeSet {
                        let changes: Vec<FileChange> = order
                            .iter()
                            .map(|name| {
                                let path = RepositoryPath::parse(name)
                                    .expect("a generated name must parse");
                                FileChange::new(ChangeKind::Modified(path), Vec::new())
                                    .expect("a modification must build")
                            })
                            .collect();
                        ChangeSet::new(changes).expect("distinct paths must build")
                    };
                    let forward = build(&unique);
                    let mut backward = unique.clone();
                    backward.reverse();
                    let permuted = build(&backward);
                    prop_assert_eq!(forward.len(), unique.len());
                    prop_assert!(forward == permuted);
                }

                #[test]
                fn rejects_generated_duplicate_paths(name in "[a-z]{1,8}") {
                    let path = RepositoryPath::parse(&name)
                        .expect("generated names must form paths");
                    let change = FileChange::new(
                        ChangeKind::Modified(path.clone()),
                        Vec::new(),
                    ).expect("generated modifications must build");

                    prop_assert_eq!(
                        ChangeSet::new(vec![change.clone(), change]),
                        Err(Error::DuplicatePath { path }),
                    );
                }
            }
        }

        mod len {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{ChangeKind, ChangeSet, FileChange};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn counts_generated_distinct_changes(
                    names in prop::collection::vec("[a-z]{1,8}", 0..8),
                ) {
                    let mut unique = names;
                    unique.sort();
                    unique.dedup();
                    let changes = unique.iter().map(|name| {
                        let path = RepositoryPath::parse(name)
                            .expect("generated names must form paths");
                        FileChange::new(ChangeKind::Modified(path), Vec::new())
                            .expect("generated modifications must build")
                    }).collect();
                    let set = ChangeSet::new(changes)
                        .expect("generated distinct changes must build");

                    prop_assert_eq!(set.len(), unique.len());
                }
            }
        }

        mod is_empty {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{ChangeKind, ChangeSet, FileChange};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn agrees_with_generated_set_emptiness(
                    names in prop::collection::vec("[a-z]{1,8}", 0..8),
                ) {
                    let expected = names.is_empty();
                    let mut unique = names;
                    unique.sort();
                    unique.dedup();
                    let changes = unique.iter().map(|name| {
                        let path = RepositoryPath::parse(name)
                            .expect("generated names must form paths");
                        FileChange::new(ChangeKind::Modified(path), Vec::new())
                            .expect("generated modifications must build")
                    }).collect();
                    let set = ChangeSet::new(changes)
                        .expect("generated distinct changes must build");

                    prop_assert_eq!(set.is_empty(), expected);
                }
            }
        }

        mod changes {
            use crate::model::repository::RepositoryPath;
            use crate::model::selector::{ChangeKind, ChangeSet, FileChange};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn iterates_generated_paths_in_canonical_order(
                    names in prop::collection::vec("[a-z]{1,8}", 0..8),
                ) {
                    let mut expected = names;
                    expected.sort();
                    expected.dedup();
                    let changes = expected.iter().rev().map(|name| {
                        let path = RepositoryPath::parse(name)
                            .expect("generated names must form paths");
                        FileChange::new(ChangeKind::Modified(path), Vec::new())
                            .expect("generated modifications must build")
                    }).collect();
                    let set = ChangeSet::new(changes)
                        .expect("generated distinct changes must build");
                    let observed = set.changes()
                        .map(|change| change.kind().key().to_string())
                        .collect::<Vec<_>>();

                    prop_assert_eq!(observed, expected);
                }
            }
        }
    }
}
