//! Diff normalization (ARCHITECTURE Section 6.3).
//!
//! Two machine-readable views of one tree pair are joined into the
//! canonical change set. `--name-status` with NUL-separated records
//! supplies the change kind and Git's rename information with raw,
//! never quoted paths; a zero-context patch supplies the exact changed
//! line ranges. The two are joined on the canonical key: the after
//! path, or the before path for a deletion. An unknown status letter
//! fails closed rather than degrading into a modification, and hunks
//! that match no change record are a contradiction rather than a
//! silent extra.
//!
//! Production normalization handles two shapes the Stage 0.3 spike
//! deliberately did not exercise. Patch headers quote a path that
//! carries a non-ASCII, control, quote, or backslash byte, so header
//! paths are decoded through Git's C-style quoting before they are
//! compared with the raw name-status paths; a decoded path outside
//! UTF-8 fails closed. A binary modification carries no line ranges at
//! all: Git reports it as a marker line instead of hunks, so the
//! change is recorded with zero hunks and the marker's path is checked
//! against the change records like any other. A mode-only change is
//! the same shape for the same reason. Zero hunks is therefore an
//! honest statement that Git attributed no line range to the change,
//! and the source stage decides what that means for a Rust path.

#![expect(
    clippy::implicit_return,
    reason = "the adapter uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible parsing is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the normalization pipeline from vectors to change set"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each normalization phase is one named single-call helper so the mechanics stay reviewable"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::failure::FailureClass;
use crate::git::command::{self, GitProjectionCause, Runner, output};
use crate::git::resolve::{self, after_tree, dispatch, snapshot_tree};
use crate::git::snapshot::RecordedInputs;
use crate::model::repository::{ObjectId, RepositoryPath};
use crate::model::selector::{
    self, ChangeKind, ChangeSet, Dispatch, FileChange, Hunk, LineSpan, Rename, ResolvedChange,
    Selector, SimilarityScore,
};
use core::error;
use core::fmt;
use core::num::NonZeroU32;
use std::collections::BTreeMap;

/// The name-status record separator Git writes with `-z`.
pub const RECORD_SEPARATOR: char = '\u{0}';

/// The path Git writes for an absent diff side.
pub const ABSENT_SIDE: &str = "/dev/null";

/// The before-side prefix of a patch header path.
pub const BEFORE_PREFIX: &str = "a/";

/// The after-side prefix of a patch header path.
pub const AFTER_PREFIX: &str = "b/";

/// The marker line Git writes instead of hunks for a binary change.
pub const BINARY_MARKER: &str = "Binary files ";

/// The separator between the two paths of a binary marker line.
pub const BINARY_SEPARATOR: &str = " and ";

/// The suffix of a binary marker line.
pub const BINARY_SUFFIX: &str = " differ";

/// The radix of Git's numeric path escapes.
pub const OCTAL_RADIX: u32 = 8;

/// The number of digits in one octal path escape.
pub const OCTAL_DIGITS: usize = 3;

/// One failure while normalizing a diff.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the normalization refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A Git call failed.
    Git {
        /// The underlying runner failure.
        source: command::Error,
    },
    /// The selector did not dispatch.
    Resolve {
        /// The underlying dispatch failure.
        source: resolve::Error,
    },
    /// Git reported a path outside the canonical path grammar.
    Path {
        /// The refused path text.
        path: String,
        /// The rendered reason the path is outside the grammar.
        detail: String,
    },
    /// Git reported a name-status record the ratified set does not
    /// cover.
    Status {
        /// The rendered detail.
        detail: String,
    },
    /// Git produced patch output the normalizer does not accept.
    Patch {
        /// The rendered detail.
        detail: String,
    },
    /// The patch named files the name-status records do not cover.
    Orphaned {
        /// The unmatched canonical paths.
        paths: Vec<String>,
    },
    /// A normalized value contradicts the validated model.
    Model {
        /// The underlying model failure.
        source: selector::Error,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    ///
    /// Everything this module refuses is malformed external output,
    /// which ARCHITECTURE Section 11.2 places in the tooling class;
    /// only a dispatch failure carries its own class through.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Resolve { source } => source.class(),
            Self::Git { source } => source.class(),
            Self::Path { .. }
            | Self::Status { .. }
            | Self::Patch { .. }
            | Self::Orphaned { .. }
            | Self::Model { .. } => FailureClass::Tooling,
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Git { source } => write!(f, "{source}"),
            Self::Resolve { source } => write!(f, "{source}"),
            Self::Path { path, detail } => {
                write!(f, "git reported an unusable path {path}: {detail}")
            }
            Self::Status { detail } => write!(f, "unsupported name-status record: {detail}"),
            Self::Patch { detail } => write!(f, "unexpected patch output: {detail}"),
            Self::Orphaned { paths } => write!(
                f,
                "the patch names files with no change record: {}",
                paths.join(", ")
            ),
            Self::Model { source } => write!(f, "the normalized change is invalid: {source}"),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {
    #[inline]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Git { source } => Some(source),
            Self::Resolve { source } => Some(source),
            Self::Model { source } => Some(source),
            Self::Path { .. }
            | Self::Status { .. }
            | Self::Patch { .. }
            | Self::Orphaned { .. } => None,
        }
    }
}

impl From<command::Error> for Error {
    #[inline]
    fn from(source: command::Error) -> Self {
        Self::Git { source }
    }
}

impl From<resolve::Error> for Error {
    #[inline]
    fn from(source: resolve::Error) -> Self {
        Self::Resolve { source }
    }
}

impl From<selector::Error> for Error {
    #[inline]
    fn from(source: selector::Error) -> Self {
        Self::Model { source }
    }
}

/// The machine-readable name-status vector between two resolved trees,
/// with rename detection and NUL-separated records.
#[inline]
#[must_use]
pub fn name_status_diff(before: ObjectId, after: ObjectId) -> [String; 7] {
    [
        "diff-tree".to_owned(),
        "-r".to_owned(),
        "-z".to_owned(),
        "--find-renames".to_owned(),
        "--name-status".to_owned(),
        before.to_string(),
        after.to_string(),
    ]
}

/// The zero-context patch vector between two resolved trees, with
/// rename detection; hunk headers carry the exact changed ranges.
#[inline]
#[must_use]
pub fn patch_diff(before: ObjectId, after: ObjectId) -> [String; 7] {
    [
        "diff-tree".to_owned(),
        "-r".to_owned(),
        "--find-renames".to_owned(),
        "--unified=0".to_owned(),
        "--patch".to_owned(),
        before.to_string(),
        after.to_string(),
    ]
}

/// Resolves one validated selector into the deterministic,
/// provenance-carrying change of ARCHITECTURE Section 4.1.
///
/// # Errors
///
/// Returns a refusal when the selector does not dispatch, a Git call
/// fails, or Git's diff output lies outside the accepted shapes.
#[inline]
pub fn resolved_change(
    runner: &dyn Runner,
    selector: &Selector,
    inputs: RecordedInputs,
) -> Result<ResolvedChange, Error> {
    let result = (|| {
        let rule = dispatch(runner, selector, inputs)?;
        let before = snapshot_tree(rule.before_snapshot());
        let after = after_tree(rule.after_snapshot());
        let changes = diff_trees(runner, before, after)?;
        normalized_change(selector.clone(), rule, changes)
    })();
    observed(runner, result)
}

/// Retains one diff-normalization projection refusal against the exact most
/// recent completed Git child while preserving the typed normalization error.
fn observed<Value>(runner: &dyn Runner, result: Result<Value, Error>) -> Result<Value, Error> {
    if let Err(source) = &result {
        runner.observe_completed(GitProjectionCause::Normalize {
            class: source.class(),
            detail: source.to_string(),
        });
    }
    result
}

/// Composes a normalized change after its selector has dispatched.
fn normalized_change(
    selector: Selector,
    rule: Dispatch,
    changes: ChangeSet,
) -> Result<ResolvedChange, Error> {
    Ok(ResolvedChange::compose(selector, rule, changes)?)
}

/// Diffs two trees and normalizes the result.
fn diff_trees(runner: &dyn Runner, before: ObjectId, after: ObjectId) -> Result<ChangeSet, Error> {
    let status = output(runner, &name_status_diff(before, after))?;
    let kinds = parse_name_status(&status)?;
    let patch = output(runner, &patch_diff(before, after))?;
    join(kinds, parse_patch(&patch)?)
}

/// Joins one name-status listing with one zero-context patch into the
/// canonically ordered change set.
///
/// # Errors
///
/// Returns an error when a record is outside the ratified set, a path
/// is outside the canonical grammar, the patch is malformed, the patch
/// names a file with no change record, or the joined change
/// contradicts the validated model.
#[inline]
pub fn change_set(status: &str, patch: &str) -> Result<ChangeSet, Error> {
    join(parse_name_status(status)?, parse_patch(patch)?)
}

/// Joins already parsed status records and patch hunks without introducing a
/// second parsing boundary.
fn join(
    kinds: Vec<ChangeKind>,
    mut hunks: BTreeMap<String, Vec<Hunk>>,
) -> Result<ChangeSet, Error> {
    let mut changes: Vec<FileChange> = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let key = kind.key().to_string();
        changes.push(FileChange::new(
            kind,
            hunks.remove(&key).unwrap_or_default(),
        )?);
    }
    if !hunks.is_empty() {
        return Err(Error::Orphaned {
            paths: hunks.into_keys().collect(),
        });
    }
    Ok(ChangeSet::new(changes)?)
}

/// Parses NUL-separated name-status records into change kinds,
/// refusing any status outside the ratified set.
fn parse_name_status(raw: &str) -> Result<Vec<ChangeKind>, Error> {
    let mut records = raw
        .split(RECORD_SEPARATOR)
        .filter(|record| !record.is_empty());
    let mut kinds = Vec::new();
    while let Some(status) = records.next() {
        let kind = match status {
            "A" => ChangeKind::Added(next_path(&mut records, status)?),
            "D" => ChangeKind::Deleted(next_path(&mut records, status)?),
            "M" => ChangeKind::Modified(next_path(&mut records, status)?),
            other => ChangeKind::Renamed(rename(&mut records, other)?),
        };
        kinds.push(kind);
    }
    Ok(kinds)
}

/// Parses one rename record, refusing every other status letter.
fn rename<'raw, Records>(records: &mut Records, status: &str) -> Result<Rename, Error>
where
    Records: Iterator<Item = &'raw str>,
{
    let score_text = status.strip_prefix('R').ok_or_else(|| Error::Status {
        detail: format!("status {status} is outside the ratified set"),
    })?;
    let value = score_text.parse::<u8>().map_err(|_error| Error::Status {
        detail: format!("status {status} carries an unparseable rename score"),
    })?;
    let score = SimilarityScore::new(value)?;
    let from = next_path(records, status)?;
    let to = next_path(records, status)?;
    Ok(Rename::new(from, to, score)?)
}

/// Takes the next path record of one name-status entry.
fn next_path<'raw, Records>(records: &mut Records, status: &str) -> Result<RepositoryPath, Error>
where
    Records: Iterator<Item = &'raw str>,
{
    let text = records.next().ok_or_else(|| Error::Status {
        detail: format!("status {status} is missing a path record"),
    })?;
    repository_path(text)
}

/// Parses one canonical repository-relative path.
fn repository_path(text: &str) -> Result<RepositoryPath, Error> {
    RepositoryPath::parse(text).map_err(|source| Error::Path {
        path: text.to_owned(),
        detail: source.to_string(),
    })
}

/// Parses zero-context patch text into hunks keyed by canonical path:
/// the after-side path, or the before-side path for a deletion.
///
/// Every file the patch names gets an entry, including a binary change
/// that carries no hunks at all, so a file Git attributed no line
/// range to is still visibly accounted for.
///
/// # Errors
///
/// Returns an error when a header, hunk range, or marker line is
/// malformed, or a quoted path does not decode.
#[inline]
pub fn parse_patch(raw: &str) -> Result<BTreeMap<String, Vec<Hunk>>, Error> {
    let mut hunks: BTreeMap<String, Vec<Hunk>> = BTreeMap::new();
    let mut before_path: Option<String> = None;
    let mut current: Option<String> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("--- ") {
            before_path = side(rest, BEFORE_PREFIX)?;
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            let key = side(rest, AFTER_PREFIX)?.or_else(|| before_path.clone());
            let named = key.clone().ok_or_else(|| Error::Patch {
                detail: format!("both sides of a file header are absent: {line}"),
            })?;
            hunks.entry(named).or_default();
            current = key;
        } else if let Some(rest) = line.strip_prefix("@@ -") {
            let key = current.clone().ok_or_else(|| Error::Patch {
                detail: format!("hunk header before any file header: {line}"),
            })?;
            hunks.entry(key).or_default().push(hunk_header(rest)?);
        } else if let Some(rest) = line.strip_prefix(BINARY_MARKER) {
            hunks.entry(binary_path(rest)?).or_default();
            current = None;
        } else {
            // Patch body and metadata lines carry no range data.
        }
    }
    Ok(hunks)
}

/// Parses one `---` or `+++` side into its repository-relative path;
/// the absent side yields `None`.
fn side(rest: &str, prefix: &str) -> Result<Option<String>, Error> {
    let decoded = unquote(rest)?;
    if decoded == ABSENT_SIDE {
        return Ok(None);
    }
    Ok(Some(
        decoded
            .strip_prefix(prefix)
            .map_or_else(|| decoded.clone(), str::to_owned),
    ))
}

/// Parses the canonical path of one binary marker line with the
/// leading marker already removed.
fn binary_path(rest: &str) -> Result<String, Error> {
    let paths = rest
        .strip_suffix(BINARY_SUFFIX)
        .ok_or_else(|| Error::Patch {
            detail: format!("unterminated binary marker: {rest}"),
        })?;
    let (before, after) = paths
        .split_once(BINARY_SEPARATOR)
        .ok_or_else(|| Error::Patch {
            detail: format!("binary marker without both sides: {rest}"),
        })?;
    let named = match side(after, AFTER_PREFIX)? {
        Some(path) => Some(path),
        None => side(before, BEFORE_PREFIX)?,
    };
    named.ok_or_else(|| Error::Patch {
        detail: format!("both sides of a binary marker are absent: {rest}"),
    })
}

/// Decodes Git's C-style quoting, which a patch header applies to a
/// path carrying a non-ASCII, control, quote, or backslash byte. An
/// unquoted path is returned unchanged.
///
/// # Errors
///
/// Returns an error when an escape is unterminated or unknown, or the
/// decoded bytes lie outside UTF-8.
#[inline]
pub fn unquote(text: &str) -> Result<String, Error> {
    /// The zero byte an encoding buffer starts at.
    const EMPTY: u8 = 0;

    let Some(inner) = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return Ok(text.to_owned());
    };
    let mut bytes: Vec<u8> = Vec::with_capacity(inner.len());
    let mut characters = inner.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            bytes.push(escape(&mut characters, text)?);
        } else {
            let mut buffer = [EMPTY; 4];
            bytes.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
        }
    }
    String::from_utf8(bytes).map_err(|_error| Error::Path {
        path: text.to_owned(),
        detail: "the decoded path lies outside UTF-8".to_owned(),
    })
}

/// Decodes one escape sequence with its backslash already consumed.
fn escape<Characters>(characters: &mut Characters, text: &str) -> Result<u8, Error>
where
    Characters: Iterator<Item = char>,
{
    /// The byte value of the alert escape.
    const ALERT: u8 = 7;
    /// The byte value of the backspace escape.
    const BACKSPACE: u8 = 8;
    /// The byte value of the form-feed escape.
    const FORM_FEED: u8 = 12;
    /// The byte value of the vertical-tab escape.
    const VERTICAL_TAB: u8 = 11;

    let unterminated = || Error::Path {
        path: text.to_owned(),
        detail: "the quoted path ends inside an escape".to_owned(),
    };
    let marker = characters.next().ok_or_else(unterminated)?;
    match marker {
        '\\' => Ok(b'\\'),
        '"' => Ok(b'"'),
        'a' => Ok(ALERT),
        'b' => Ok(BACKSPACE),
        'f' => Ok(FORM_FEED),
        'n' => Ok(b'\n'),
        'r' => Ok(b'\r'),
        't' => Ok(b'\t'),
        'v' => Ok(VERTICAL_TAB),
        digit if digit.is_digit(OCTAL_RADIX) => {
            let mut digits = String::with_capacity(OCTAL_DIGITS);
            digits.push(digit);
            for _ignored in 1..OCTAL_DIGITS {
                digits.push(characters.next().ok_or_else(unterminated)?);
            }
            u8::from_str_radix(&digits, OCTAL_RADIX).map_err(|_error| Error::Path {
                path: text.to_owned(),
                detail: format!("the escape \\{digits} is not an octal byte"),
            })
        }
        other => Err(Error::Path {
            path: text.to_owned(),
            detail: format!("the escape \\{other} is unknown"),
        }),
    }
}

/// Parses one `@@ -<before> +<after> @@` header with the leading
/// `@@ -` already removed.
fn hunk_header(rest: &str) -> Result<Hunk, Error> {
    let ranges = rest
        .split_once(" @@")
        .ok_or_else(|| Error::Patch {
            detail: format!("unterminated hunk header: {rest}"),
        })?
        .0;
    let (before, after) = ranges.split_once(" +").ok_or_else(|| Error::Patch {
        detail: format!("hunk header without both sides: {rest}"),
    })?;
    Ok(Hunk::new(line_span(before)?, line_span(after)?)?)
}

/// Parses one `<start>[,<lines>]` range into the lines it names; an
/// omitted count means one line, and a zero count is an absent side
/// attached after `start` lines.
fn line_span(text: &str) -> Result<LineSpan, Error> {
    /// The rendered count of a range that omits it.
    const IMPLIED_COUNT: &str = "1";

    let (start_text, count_text) = text.split_once(',').unwrap_or((text, IMPLIED_COUNT));
    let start = number(start_text, text)?;
    let count = number(count_text, text)?;
    match (NonZeroU32::new(start), NonZeroU32::new(count)) {
        (_, None) => Ok(LineSpan::Absent { after: start }),
        (Some(first), Some(lines)) => Ok(LineSpan::Present {
            start: first,
            count: lines,
        }),
        (None, Some(_)) => Err(Error::Patch {
            detail: format!("range {text} names lines starting at line zero"),
        }),
    }
}

/// Parses one decimal range component.
fn number(text: &str, range: &str) -> Result<u32, Error> {
    text.parse::<u32>().map_err(|_error| Error::Patch {
        detail: format!("range {range} carries an unparseable number"),
    })
}

#[cfg(test)]
/// Normalization tests: the ratified name-status and hunk shapes, the
/// production quoting and binary obligations, and change-set parity
/// with the ratified Stage 0.3 reference resolver, grouped by contract
/// function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
mod tests {
    use crate::git::command::{Completion, Error as CommandError, Runner};
    use crate::model::selector::{ChangeSet, Hunk, LineSpan};
    use core::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::Path;

    /// A runner that returns prepared answers in call order.
    #[derive(Debug)]
    struct QueueRunner {
        /// The prepared answer queue.
        answers: RefCell<VecDeque<Result<Completion, CommandError>>>,
        /// Every exact Git argument vector in dispatch order.
        calls: RefCell<Vec<Vec<String>>>,
    }

    impl QueueRunner {
        /// Builds one answer queue.
        fn new(answers: Vec<Result<Completion, CommandError>>) -> Self {
            Self {
                answers: RefCell::new(answers.into()),
                calls: RefCell::new(Vec::new()),
            }
        }

        /// Removes the next prepared answer.
        fn next(&self, arguments: &[&str]) -> Result<Completion, CommandError> {
            self.calls.borrow_mut().push(
                arguments
                    .iter()
                    .map(|argument| (*argument).to_owned())
                    .collect(),
            );
            self.answers
                .borrow_mut()
                .pop_front()
                .expect("the fixture must prepare every call")
        }
    }

    #[expect(
        clippy::missing_trait_methods,
        reason = "the fixture intentionally retains the cancellable defaults"
    )]
    impl Runner for QueueRunner {
        fn run(&self, arguments: &[&str]) -> Result<Completion, CommandError> {
            self.next(arguments)
        }

        fn run_with_index(
            &self,
            _index_file: &Path,
            arguments: &[&str],
        ) -> Result<Completion, CommandError> {
            self.next(arguments)
        }
    }

    /// One successful command answer.
    fn success(stdout: &str) -> Completion {
        Completion::Succeeded {
            stdout: stdout.to_owned(),
        }
    }

    /// One runner error.
    fn runner_error() -> CommandError {
        CommandError::Encoding {
            arguments: vec!["scripted".to_owned()],
        }
    }

    /// The rendered projection of one normalized change: its kind, its
    /// canonical path, and its hunks as four-number tuples.
    type Rendering = (String, String, Vec<(u32, u32, u32, u32)>);

    /// The rendered `(start, count)` pair of one line span, with an
    /// absent side rendered as a zero count at its attachment point.
    fn span(line_span: LineSpan) -> (u32, u32) {
        match line_span {
            LineSpan::Absent { after } => (after, 0),
            LineSpan::Present { start, count } => (start.get(), count.get()),
        }
    }

    /// The rendered four-number projection of one hunk.
    fn projected(hunk: Hunk) -> (u32, u32, u32, u32) {
        let (before_start, before_lines) = span(hunk.before());
        let (after_start, after_lines) = span(hunk.after());
        (before_start, before_lines, after_start, after_lines)
    }

    /// The rendered projection of one change set: kind, canonical
    /// path, and hunks per change in canonical order.
    fn rendered(changes: &ChangeSet) -> Vec<Rendering> {
        changes
            .changes()
            .map(|change| {
                (
                    change.kind().name().to_owned(),
                    change.kind().key().to_string(),
                    change.hunks().iter().copied().map(projected).collect(),
                )
            })
            .collect()
    }

    /// The normalization error contracts.
    mod error_contract {
        use super::super::Error;
        use super::runner_error;
        use crate::failure::FailureClass;
        use crate::git::resolve;
        use crate::model::selector;
        use core::error::Error as _;

        #[test]
        fn sourced_errors_retain_their_classes_sources_and_renderings() {
            let errors = [
                Error::from(runner_error()),
                Error::from(resolve::Error::Unresolvable {
                    expression: "missing".to_owned(),
                }),
                Error::from(
                    selector::Selector::parse("").expect_err("an empty selector must refuse"),
                ),
            ];
            assert_eq!(errors[0].class(), FailureClass::Tooling);
            assert_eq!(errors[1].class(), FailureClass::Selector);
            assert_eq!(errors[2].class(), FailureClass::Tooling);
            for error in errors {
                assert!(error.source().is_some());
                assert!(!error.to_string().is_empty());
            }
        }

        #[test]
        fn normalization_refusals_have_no_source() {
            let errors = [
                Error::Path {
                    path: "../escape".to_owned(),
                    detail: "traversal".to_owned(),
                },
                Error::Status {
                    detail: "unknown".to_owned(),
                },
                Error::Patch {
                    detail: "malformed".to_owned(),
                },
                Error::Orphaned {
                    paths: vec!["orphan".to_owned()],
                },
            ];
            for error in errors {
                assert_eq!(error.class(), FailureClass::Tooling);
                assert!(error.source().is_none());
                assert!(!error.to_string().is_empty());
            }
        }
    }

    mod unquote {
        use super::super::unquote;

        #[test]
        fn returns_an_unquoted_path_unchanged() {
            let decoded = unquote("src/lib.rs").expect("a plain path must decode");
            assert_eq!(decoded, "src/lib.rs");
        }

        #[test]
        fn decodes_octal_escapes_into_one_character() {
            let decoded = unquote("\"a/\\303\\274nicode.txt\"").expect("the path must decode");
            assert_eq!(decoded, "a/\u{fc}nicode.txt");
        }

        #[test]
        fn decodes_the_named_escapes() {
            let decoded = unquote("\"a/quote\\\"back\\\\tab\\t\"").expect("the path must decode");
            assert_eq!(decoded, "a/quote\"back\\tab\t");
        }

        #[test]
        fn decodes_every_control_escape() {
            let decoded =
                unquote("\"\\a\\b\\f\\n\\r\\t\\v\"").expect("the control escapes must decode");
            assert_eq!(decoded.as_bytes(), &[7, 8, 12, b'\n', b'\r', b'\t', 11]);
        }

        #[test]
        fn refuses_an_unterminated_escape() {
            let error = unquote("\"a/broken\\\"").expect_err("an unterminated escape must refuse");
            assert!(
                error.to_string().contains("inside an escape"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_unknown_escape() {
            let error = unquote("\"a/broken\\q\"").expect_err("an unknown escape must refuse");
            assert!(
                error.to_string().contains("unknown"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_truncated_octal_escape() {
            let error = unquote("\"a/\\12\"").expect_err("a short octal escape must refuse");
            assert!(error.to_string().contains("inside an escape"));
        }

        #[test]
        fn refuses_a_non_octal_numeric_escape() {
            let error = unquote("\"a/\\199\"").expect_err("a non-octal byte must refuse");
            assert!(error.to_string().contains("not an octal byte"));
        }

        #[test]
        fn refuses_a_decoded_path_outside_utf8() {
            let error = unquote("\"a/\\377\"").expect_err("a non-UTF-8 path must refuse");
            assert!(
                error.to_string().contains("outside UTF-8"),
                "unexpected rendering: {error}"
            );
        }
    }

    mod diff_trees {
        use super::super::{change_set, diff_trees, name_status_diff, patch_diff};
        use super::{QueueRunner, success};
        use crate::model::repository::ObjectId;
        use proptest::prelude::*;

        fn before() -> ObjectId {
            ObjectId::parse("1111111111111111111111111111111111111111")
                .expect("the before tree must parse")
        }

        fn after() -> ObjectId {
            ObjectId::parse("2222222222222222222222222222222222222222")
                .expect("the after tree must parse")
        }

        #[test]
        fn parses_status_before_dispatching_patch_and_preserves_public_join_behavior() {
            let status = "M\u{0}alpha.txt\u{0}";
            let patch = "--- a/alpha.txt\n+++ b/alpha.txt\n@@ -1 +1 @@\n-old\n+new\n";
            let runner = QueueRunner::new(vec![Ok(success(status)), Ok(success(patch))]);
            let expected = change_set(status, patch).expect("the public join must normalize");

            let actual = diff_trees(&runner, before(), after())
                .expect("the staged projections must normalize identically");

            assert_eq!(actual, expected);
            assert_eq!(
                runner.calls.into_inner(),
                vec![
                    name_status_diff(before(), after()).to_vec(),
                    patch_diff(before(), after()).to_vec(),
                ]
            );
            assert!(runner.answers.into_inner().is_empty());
        }

        #[test]
        fn parses_patch_after_its_child_and_preserves_that_exact_refusal() {
            let status = "M\u{0}alpha.txt\u{0}";
            let malformed_patch = "--- \"a/\\q\"\n";
            let runner = QueueRunner::new(vec![Ok(success(status)), Ok(success(malformed_patch))]);

            let error = diff_trees(&runner, before(), after())
                .expect_err("the malformed patch must refuse after its child");

            assert!(error.to_string().contains("unknown"));
            assert_eq!(
                runner.calls.into_inner(),
                vec![
                    name_status_diff(before(), after()).to_vec(),
                    patch_diff(before(), after()).to_vec(),
                ]
            );
            assert!(runner.answers.into_inner().is_empty());
        }

        proptest! {
            #[test]
            fn every_unknown_status_refuses_before_patch_dispatch(
                status in "[B-CE-LN-QS-Z]"
            ) {
                let malformed = format!("{status}\u{0}src/lib.rs\u{0}");
                let runner = QueueRunner::new(vec![
                    Ok(success(&malformed)),
                    Ok(success("patch must not run")),
                ]);

                let error = diff_trees(&runner, before(), after())
                    .expect_err("an unknown status must refuse immediately");

                prop_assert!(error.to_string().contains("outside the ratified set"));
                prop_assert_eq!(
                    runner.calls.into_inner(),
                    vec![name_status_diff(before(), after()).to_vec()]
                );
                prop_assert_eq!(runner.answers.into_inner().len(), 1);
            }
        }
    }

    mod change_set {
        use super::super::change_set;
        use super::rendered;

        #[test]
        fn joins_a_modification_with_its_zero_context_hunk() {
            let changes = change_set(
                "M\u{0}alpha.txt\u{0}",
                "--- a/alpha.txt\n+++ b/alpha.txt\n@@ -2 +2 @@\n-old\n+new\n",
            )
            .expect("the diff must normalize");
            assert_eq!(
                rendered(&changes),
                vec![(
                    "modified".to_owned(),
                    "alpha.txt".to_owned(),
                    vec![(2, 1, 2, 1)]
                )]
            );
        }

        #[test]
        fn keys_an_addition_by_its_after_path_with_an_absent_before_side() {
            let changes = change_set(
                "A\u{0}delta.txt\u{0}",
                "--- /dev/null\n+++ b/delta.txt\n@@ -0,0 +1 @@\n+delta one\n",
            )
            .expect("the diff must normalize");
            assert_eq!(
                rendered(&changes),
                vec![(
                    "added".to_owned(),
                    "delta.txt".to_owned(),
                    vec![(0, 0, 1, 1)]
                )]
            );
        }

        #[test]
        fn keys_a_deletion_by_its_before_path() {
            let changes = change_set(
                "D\u{0}beta.txt\u{0}",
                "--- a/beta.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-beta one\n",
            )
            .expect("the diff must normalize");
            assert_eq!(
                rendered(&changes),
                vec![(
                    "deleted".to_owned(),
                    "beta.txt".to_owned(),
                    vec![(1, 1, 0, 0)]
                )]
            );
        }

        #[test]
        fn records_a_pure_rename_with_no_hunks() {
            let changes = change_set("R100\u{0}gamma.txt\u{0}moved/gamma.txt\u{0}", "")
                .expect("the diff must normalize");
            assert_eq!(
                rendered(&changes),
                vec![(
                    "renamed".to_owned(),
                    "moved/gamma.txt".to_owned(),
                    Vec::new()
                )]
            );
        }

        #[test]
        fn records_a_binary_modification_with_no_hunks() {
            let changes = change_set(
                "M\u{0}image.png\u{0}",
                "diff --git a/image.png b/image.png\nBinary files a/image.png and b/image.png differ\n",
            )
            .expect("the diff must normalize");
            assert_eq!(
                rendered(&changes),
                vec![("modified".to_owned(), "image.png".to_owned(), Vec::new())]
            );
        }

        #[test]
        fn joins_a_quoted_patch_path_with_its_raw_name_status_path() {
            let changes = change_set(
                "M\u{0}\u{fc}nicode.txt\u{0}",
                "--- \"a/\\303\\274nicode.txt\"\n+++ \"b/\\303\\274nicode.txt\"\n@@ -1 +1 @@\n-old\n+new\n",
            )
            .expect("the diff must normalize");
            assert_eq!(
                rendered(&changes),
                vec![(
                    "modified".to_owned(),
                    "\u{fc}nicode.txt".to_owned(),
                    vec![(1, 1, 1, 1)]
                )]
            );
        }

        #[test]
        fn orders_changes_by_canonical_path() {
            let changes = change_set("M\u{0}zeta.txt\u{0}M\u{0}alpha.txt\u{0}", "")
                .expect("the diff must normalize");
            let paths: Vec<String> = rendered(&changes)
                .into_iter()
                .map(|(_kind, path, _hunks)| path)
                .collect();
            assert_eq!(paths, vec!["alpha.txt".to_owned(), "zeta.txt".to_owned()]);
        }

        #[test]
        fn refuses_an_unknown_status_letter() {
            let error = change_set("T\u{0}alpha.txt\u{0}", "")
                .expect_err("an unknown status must fail closed");
            assert!(
                error.to_string().contains("outside the ratified set"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_status_missing_its_path_record() {
            let error = change_set("M\u{0}", "").expect_err("a truncated record must fail closed");
            assert!(
                error.to_string().contains("missing a path record"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_malformed_rename_records() {
            for (status, expected) in [
                ("A\u{0}", "missing a path record"),
                ("D\u{0}", "missing a path record"),
                ("Rbad\u{0}from\u{0}to\u{0}", "unparseable rename score"),
                ("R0\u{0}from\u{0}to\u{0}", "similarity score"),
                ("R100\u{0}", "missing a path record"),
                ("R100\u{0}from\u{0}", "missing a path record"),
                ("R100\u{0}same\u{0}same\u{0}", "on both sides"),
            ] {
                let error = change_set(status, "").expect_err("the malformed rename must refuse");
                assert!(
                    error.to_string().contains(expected),
                    "unexpected rendering: {error}"
                );
            }
        }

        #[test]
        fn refuses_duplicate_canonical_paths() {
            let error = change_set("M\u{0}same\u{0}M\u{0}same\u{0}", "")
                .expect_err("duplicate paths must refuse");
            assert!(error.to_string().contains("two changes claim"));
        }

        #[test]
        fn refuses_hunks_without_a_change_record() {
            let error = change_set(
                "",
                "--- a/alpha.txt\n+++ b/alpha.txt\n@@ -1 +1 @@\n-old\n+new\n",
            )
            .expect_err("an orphaned hunk must fail closed");
            assert!(
                error.to_string().contains("no change record"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_exact_rename_carrying_hunks() {
            let error = change_set(
                "R100\u{0}gamma.txt\u{0}moved/gamma.txt\u{0}",
                "--- a/gamma.txt\n+++ b/moved/gamma.txt\n@@ -1 +1 @@\n-old\n+new\n",
            )
            .expect_err("an exact rename with hunks must fail closed");
            assert!(
                error.to_string().contains("similarity"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_path_outside_the_canonical_grammar() {
            let error = change_set("M\u{0}../escape.txt\u{0}", "")
                .expect_err("a traversal path must fail closed");
            assert!(
                error.to_string().contains("unusable path"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_hunk_range_starting_at_line_zero() {
            let error = change_set(
                "M\u{0}alpha.txt\u{0}",
                "--- a/alpha.txt\n+++ b/alpha.txt\n@@ -0,1 +1 @@\n-old\n+new\n",
            )
            .expect_err("a positive count at line zero must fail closed");
            assert!(
                error.to_string().contains("line zero"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_hunk_before_any_file_header() {
            let error = change_set("M\u{0}alpha.txt\u{0}", "@@ -1 +1 @@\n")
                .expect_err("a stray hunk header must fail closed");
            assert!(
                error.to_string().contains("before any file header"),
                "unexpected rendering: {error}"
            );
        }
    }

    mod parse_patch {
        use super::super::parse_patch;

        #[test]
        fn accepts_header_paths_without_diff_prefixes() {
            let parsed = parse_patch("--- alpha.txt\n+++ alpha.txt\n")
                .expect("unprefixed paths must remain usable");
            assert!(parsed.contains_key("alpha.txt"));
        }

        #[test]
        fn accepts_a_binary_deletion() {
            let parsed = parse_patch("Binary files a/alpha.bin and /dev/null differ\n")
                .expect("a binary deletion must parse");
            assert!(parsed.contains_key("alpha.bin"));
        }

        #[test]
        fn refuses_malformed_headers_hunks_and_binary_markers() {
            for (patch, expected) in [
                ("--- \"a/\\q\"\n", "unknown"),
                ("--- a/alpha\n+++ \"b/\\q\"\n", "unknown"),
                ("--- /dev/null\n+++ /dev/null\n", "both sides"),
                ("--- a/alpha\n+++ b/alpha\n@@ -1 +1\n", "unterminated hunk"),
                (
                    "--- a/alpha\n+++ b/alpha\n@@ -1 1 @@\n",
                    "without both sides",
                ),
                (
                    "--- a/alpha\n+++ b/alpha\n@@ -bad +1 @@\n",
                    "unparseable number",
                ),
                (
                    "--- a/alpha\n+++ b/alpha\n@@ -1 +bad @@\n",
                    "unparseable number",
                ),
                (
                    "--- a/alpha\n+++ b/alpha\n@@ -1,bad +1 @@\n",
                    "unparseable number",
                ),
                (
                    "--- a/alpha\n+++ b/alpha\n@@ -0,0 +0,0 @@\n",
                    "at least one side",
                ),
                ("Binary files a/alpha and b/alpha\n", "unterminated binary"),
                ("Binary files alpha differ\n", "without both sides"),
                ("Binary files a/alpha and \"b/\\q\" differ\n", "unknown"),
                ("Binary files \"a/\\q\" and /dev/null differ\n", "unknown"),
                (
                    "Binary files /dev/null and /dev/null differ\n",
                    "both sides",
                ),
            ] {
                let error = parse_patch(patch).expect_err("the malformed patch must refuse");
                assert!(
                    error.to_string().contains(expected),
                    "unexpected rendering: {error}"
                );
            }
        }
    }

    mod resolved_change {
        use super::super::{Error, normalized_change, resolved_change};
        use super::{QueueRunner, rendered, runner_error, success};
        use crate::git::command::ProcessRunner;
        use crate::git::snapshot::read;
        use crate::model::repository::ObjectId;
        use crate::model::selector::{ChangeSet, CommitTree, Dispatch, ResolvedChange, Selector};
        use fixture_harness::scenario::{Linear, Rewritten, Rooted, add_untracked, modify_tracked};
        use fixture_harness::scratch::Repo;

        /// The resolved change of one selector in one repository.
        fn resolve(repo: &Repo, text: &str) -> ResolvedChange {
            let runner = ProcessRunner::new(repo.path().to_path_buf());
            let inputs = read(&runner).expect("the inputs must record");
            let selector = Selector::parse(text).expect("the selector must parse");
            resolved_change(&runner, &selector, inputs).expect("the selector must resolve")
        }

        /// Resolves one selector with prepared Git answers.
        fn scripted(
            linear: &Linear,
            answers: Vec<Result<super::Completion, super::CommandError>>,
        ) -> Error {
            let process = ProcessRunner::new(linear.repo.path().to_path_buf());
            let inputs = read(&process).expect("the inputs must record");
            let selector = Selector::parse("HEAD").expect("the selector must parse");
            resolved_change(&QueueRunner::new(answers), &selector, inputs)
                .expect_err("the scripted failure must propagate")
        }

        #[test]
        fn retains_dispatch_and_diff_runner_errors() {
            let linear = Linear::build().expect("the scenario must build");
            assert!(matches!(
                scripted(&linear, vec![Err(runner_error())]),
                Error::Resolve { .. }
            ));
            let prefix = || {
                vec![
                    Ok(success(&linear.second)),
                    Ok(success("dirty")),
                    Ok(success("")),
                ]
            };
            let mut status = prefix();
            status.push(Err(runner_error()));
            let mut patch = prefix();
            patch.push(Ok(success("")));
            patch.push(Err(runner_error()));
            assert!(matches!(scripted(&linear, status), Error::Git { .. }));
            assert!(matches!(scripted(&linear, patch), Error::Git { .. }));
        }

        #[test]
        fn retains_a_selector_dispatch_mismatch() {
            let object = ObjectId::parse(&"a".repeat(40)).expect("the object ID must parse");
            let selector = Selector::parse("main..").expect("the selector must parse");
            let rule = Dispatch::Root {
                head: CommitTree {
                    commit: object,
                    tree: object,
                },
            };
            let changes = ChangeSet::new(Vec::new()).expect("an empty change set must build");
            assert!(matches!(
                normalized_change(selector, rule, changes),
                Err(Error::Model { .. })
            ));
        }

        #[test]
        fn normalizes_every_ordinary_change_kind_of_a_clean_head() {
            let linear = Linear::build().expect("the scenario must build");
            let change = resolve(&linear.repo, "HEAD");
            assert_eq!(
                rendered(change.changes()),
                vec![
                    (
                        "modified".to_owned(),
                        "alpha.txt".to_owned(),
                        vec![(2, 1, 2, 1)]
                    ),
                    (
                        "deleted".to_owned(),
                        "beta.txt".to_owned(),
                        vec![(1, 1, 0, 0)]
                    ),
                    (
                        "added".to_owned(),
                        "delta.txt".to_owned(),
                        vec![(0, 0, 1, 1)]
                    ),
                    (
                        "renamed".to_owned(),
                        "moved/gamma.txt".to_owned(),
                        Vec::new()
                    ),
                ]
            );
        }

        #[test]
        fn carries_the_selector_and_dispatch_as_provenance() {
            let linear = Linear::build().expect("the scenario must build");
            let text = format!("{}..", linear.first);
            let change = resolve(&linear.repo, &text);
            assert_eq!(change.selector().original(), text);
            assert_eq!(change.dispatch().dispatch_name(), "range");
        }

        #[test]
        fn captures_dirty_tracked_and_untracked_inputs() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let change = resolve(&linear.repo, "HEAD");
            assert_eq!(
                rendered(change.changes()),
                vec![
                    (
                        "modified".to_owned(),
                        "alpha.txt".to_owned(),
                        vec![(3, 0, 4, 1)]
                    ),
                    (
                        "added".to_owned(),
                        "untracked.txt".to_owned(),
                        vec![(0, 0, 1, 1)]
                    ),
                ]
            );
        }

        #[test]
        fn treats_a_root_head_as_additions_from_the_empty_tree() {
            let rooted = Rooted::build().expect("the scenario must build");
            let change = resolve(&rooted.repo, "HEAD");
            assert_eq!(
                rendered(change.changes()),
                vec![(
                    "added".to_owned(),
                    "alpha.txt".to_owned(),
                    vec![(0, 0, 1, 3)]
                )]
            );
        }

        #[test]
        fn records_a_scored_rename_with_its_hunks() {
            let rewritten = Rewritten::build().expect("the scenario must build");
            let change = resolve(&rewritten.repo, "HEAD");
            assert_eq!(
                rendered(change.changes()),
                vec![(
                    "renamed".to_owned(),
                    "moved/epsilon.txt".to_owned(),
                    vec![(8, 1, 8, 1)]
                )]
            );
        }

        #[test]
        fn resolves_a_binary_modification_with_no_hunks() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("image.bin", "one\u{0}two\u{0}three\n")
                .expect("the file must be written");
            repo.commit_all("Add the binary file")
                .expect("the commit must apply");
            repo.write_file("image.bin", "one\u{0}two\u{0}four\n")
                .expect("the file must be written");
            repo.commit_all("Change the binary file")
                .expect("the commit must apply");
            let change = resolve(&repo, "HEAD");
            assert_eq!(
                rendered(change.changes()),
                vec![("modified".to_owned(), "image.bin".to_owned(), Vec::new())]
            );
        }

        #[test]
        fn resolves_a_quoted_path_change() {
            let repo = Repo::init().expect("the repository must initialize");
            repo.write_file("\u{fc}nicode.txt", "one\n")
                .expect("the file must be written");
            repo.commit_all("Add the quoted path")
                .expect("the commit must apply");
            repo.write_file("\u{fc}nicode.txt", "two\n")
                .expect("the file must be written");
            repo.commit_all("Change the quoted path")
                .expect("the commit must apply");
            let change = resolve(&repo, "HEAD");
            assert_eq!(
                rendered(change.changes()),
                vec![(
                    "modified".to_owned(),
                    "\u{fc}nicode.txt".to_owned(),
                    vec![(1, 1, 1, 1)]
                )]
            );
        }
    }

    mod parity {
        use super::super::resolved_change;
        use super::{Rendering, projected};
        use crate::git::command::ProcessRunner;
        use crate::git::snapshot::read;
        use crate::model::selector::{ChangeKind, FileChange, Selector};
        use fixture_harness::scenario::{
            Linear, Merged, Rewritten, Rooted, add_untracked, modify_tracked,
        };
        use fixture_harness::scratch::Repo;
        use fixture_harness::selector as reference;

        /// The rendered projection of one reference change.
        fn reference_rendering(change: &reference::Change) -> Rendering {
            let kind = match &change.kind {
                reference::Kind::Added { .. } => "added".to_owned(),
                reference::Kind::Deleted { .. } => "deleted".to_owned(),
                reference::Kind::Modified { .. } => "modified".to_owned(),
                reference::Kind::Renamed { from, score, .. } => {
                    format!("renamed {score} from {from}")
                }
            };
            (
                kind,
                change.kind.key().to_owned(),
                change
                    .hunks
                    .iter()
                    .map(|hunk| {
                        (
                            hunk.before_start,
                            hunk.before_lines,
                            hunk.after_start,
                            hunk.after_lines,
                        )
                    })
                    .collect(),
            )
        }

        /// The rendered projection of one production change.
        fn production_rendering(change: &FileChange) -> Rendering {
            let kind = match change.kind() {
                ChangeKind::Added(_) => "added".to_owned(),
                ChangeKind::Deleted(_) => "deleted".to_owned(),
                ChangeKind::Modified(_) => "modified".to_owned(),
                ChangeKind::Renamed(rename) => {
                    format!("renamed {} from {}", rename.score(), rename.from())
                }
            };
            (
                kind,
                change.kind().key().to_string(),
                change.hunks().iter().copied().map(projected).collect(),
            )
        }

        /// Asserts that the production adapter and the ratified
        /// reference resolver normalize one selector identically.
        fn agree(repo: &Repo, text: &str) {
            let parsed = reference::Selector::parse(text).expect("the reference must parse");
            let expected = reference::resolve(repo, &parsed).expect("the reference must resolve");
            let runner = ProcessRunner::new(repo.path().to_path_buf());
            let inputs = read(&runner).expect("the inputs must record");
            let selector = Selector::parse(text).expect("the selector must parse");
            let actual = resolved_change(&runner, &selector, inputs)
                .expect("the production adapter must resolve");
            assert_eq!(
                actual
                    .changes()
                    .changes()
                    .map(production_rendering)
                    .collect::<Vec<_>>(),
                expected
                    .changes
                    .iter()
                    .map(reference_rendering)
                    .collect::<Vec<_>>(),
                "change parity failed for selector {text}"
            );
        }

        #[test]
        fn matches_the_reference_on_every_ordinary_change_kind() {
            let linear = Linear::build().expect("the scenario must build");
            agree(&linear.repo, "HEAD");
        }

        #[test]
        fn matches_the_reference_on_a_dirty_checkout() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            add_untracked(&linear.repo).expect("the mutation must apply");
            agree(&linear.repo, "HEAD");
        }

        #[test]
        fn matches_the_reference_on_an_explicit_range() {
            let linear = Linear::build().expect("the scenario must build");
            agree(&linear.repo, &format!("{}..HEAD", linear.first));
        }

        #[test]
        fn matches_the_reference_on_a_scored_rename() {
            let rewritten = Rewritten::build().expect("the scenario must build");
            agree(&rewritten.repo, "HEAD");
        }

        #[test]
        fn matches_the_reference_on_a_merge_head() {
            let merged = Merged::build().expect("the scenario must build");
            agree(&merged.repo, "HEAD");
        }

        #[test]
        fn matches_the_reference_on_a_root_head() {
            let rooted = Rooted::build().expect("the scenario must build");
            agree(&rooted.repo, "HEAD");
        }
    }
}

#[cfg(test)]
/// Generated normalization contracts exercised through real repositories.
#[expect(
    clippy::expect_used,
    reason = "property tests fail by panicking; the harness reports the message"
)]
mod proptests {
    /// The `resolved_change` composition contract.
    mod resolved_change {
        use super::super::{Error, diff_trees, normalized_change, resolved_change};
        use crate::git::command::{Completion, Error as CommandError, ProcessRunner, Runner};
        use crate::git::resolve::{EMPTY_TREE_ID, after_tree, dispatch, snapshot_tree};
        use crate::git::snapshot::read;
        use crate::model::repository::ObjectId;
        use crate::model::selector::{ChangeSet, CommitTree, Dispatch, Selector};
        use fixture_harness::scenario::{Linear, modify_tracked};
        use proptest::prelude::{ProptestConfig, any, prop_assert, prop_assert_eq, proptest};
        use proptest::string::string_regex;
        use std::path::Path;

        /// A real Git runner that refuses only normalized tree diffs.
        #[derive(Debug)]
        struct RefusingDiff(ProcessRunner);

        #[expect(
            clippy::missing_trait_methods,
            reason = "the generated fixture intentionally retains the cancellable defaults"
        )]
        impl Runner for RefusingDiff {
            fn run(&self, arguments: &[&str]) -> Result<Completion, CommandError> {
                if arguments.first() == Some(&"diff-tree") {
                    return Err(CommandError::Spawn {
                        arguments: arguments
                            .iter()
                            .map(|argument| (*argument).to_owned())
                            .collect(),
                        detail: "generated diff refusal".to_owned(),
                    });
                }
                self.0.run(arguments)
            }

            fn run_with_index(
                &self,
                index_file: &Path,
                arguments: &[&str],
            ) -> Result<Completion, CommandError> {
                self.0.run_with_index(index_file, arguments)
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn one_shot_resolution_equals_its_explicit_phases(
                empty_tree_range in any::<bool>(),
                explicit_end in any::<bool>(),
                dirty_checkout in any::<bool>(),
                missing_ref in string_regex("[a-z][a-z0-9]{0,15}")
                    .expect("the pattern must compile"),
            ) {
                let linear = Linear::build().expect("the scenario must build");
                if dirty_checkout {
                    modify_tracked(&linear.repo).expect("the checkout mutation must apply");
                }
                let text = if empty_tree_range {
                    let end = if explicit_end { "HEAD" } else { "" };
                    format!("{EMPTY_TREE_ID}..{end}")
                } else {
                    "HEAD".to_owned()
                };
                let runner = ProcessRunner::new(linear.repo.path().to_path_buf());
                let inputs = read(&runner).expect("the invocation inputs must record");
                let selector = Selector::parse(&text).expect("the generated selector must parse");

                let actual = resolved_change(&runner, &selector, inputs)
                    .expect("the generated selector must normalize");
                let rule = dispatch(&runner, &selector, inputs)
                    .expect("the generated selector must dispatch");
                let before = snapshot_tree(rule.before_snapshot());
                let after = after_tree(rule.after_snapshot());
                let changes = diff_trees(&runner, before, after)
                    .expect("the generated tree pair must normalize");
                let expected = normalized_change(selector, rule, changes)
                    .expect("the explicit phases must compose");

                prop_assert_eq!(actual, expected);

                let missing = Selector::parse(&format!("refs/heads/absent-{missing_ref}.."))
                    .expect("the generated missing selector must parse");
                let missing_refusal = resolved_change(&runner, &missing, inputs)
                    .expect_err("a missing range start must refuse dispatch");
                let is_resolve = matches!(missing_refusal, Error::Resolve { .. });
                prop_assert!(is_resolve);

                let exact_range = Selector::parse(&format!("{EMPTY_TREE_ID}.."))
                    .expect("the empty-tree selector must parse");
                let refusing = RefusingDiff(ProcessRunner::new(linear.repo.path().to_path_buf()));
                let git_refusal = resolved_change(&refusing, &exact_range, inputs)
                    .expect_err("a refused normalized diff must propagate");
                let is_git = matches!(git_refusal, Error::Git { .. });
                prop_assert!(is_git);

                let object = ObjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                    .expect("the fixture object ID must parse");
                let incompatible = Dispatch::Root {
                    head: CommitTree {
                        commit: object,
                        tree: object,
                    },
                };
                let incompatible_changes = ChangeSet::new(Vec::new())
                    .expect("the empty generated change set must build");
                let model_refusal = normalized_change(
                    exact_range,
                    incompatible,
                    incompatible_changes,
                )
                    .expect_err("an incompatible rule must refuse composition");
                let is_model = matches!(model_refusal, Error::Model { .. });
                prop_assert!(is_model);
            }
        }
    }
}
