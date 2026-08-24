//! Ratified Git selector mechanics.
//!
//! This module is the executable form of the Stage 0.3 decisions
//! (PLAN Section 0.3; IDEA Sections 3 and 5.1; ARCHITECTURE Section
//! 6): the initial selector grammar, the dirty/clean/root `HEAD`
//! dispatch, explicit two-dot range validation, normalized name-status
//! and zero-context hunk output, checkout snapshot capture, and
//! postflight input-drift detection. It runs entirely over the
//! recorded [`crate::capture`] argument vectors, so the vectors the
//! proofs exercise are exactly the vectors a production adapter would
//! issue, and it stays test support: Stage 2 reimplements these
//! semantics in the product crate against the fixtures proven here.

#![expect(
    clippy::implicit_return,
    reason = "the harness uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible resolution is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the resolution lifecycle from grammar to dispatch to postflight"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each resolution phase is one named single-call helper so the mechanics stay reviewable"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::capture;
use crate::scratch::Error as FixtureError;
use crate::scratch::Repo;
use core::error;
use core::fmt;
use std::collections::BTreeMap;

/// One parsed selector from the initial selector language of IDEA
/// Section 3: `HEAD` or one two-dot range ending at `HEAD`.
#[expect(
    clippy::exhaustive_enums,
    reason = "the initial selector language of IDEA Section 3 is closed: adding a form must break every match"
)]
#[derive(Debug, PartialEq, Eq)]
pub enum Selector {
    /// The current change.
    Head,
    /// A two-dot range; an omitted end normalizes to `HEAD`.
    Range {
        /// The range's start expression.
        start: String,
        /// The range's end expression, or `None` when omitted.
        end: Option<String>,
    },
}

impl Selector {
    /// Parses one selector from structured text without any shell
    /// interpretation.
    ///
    /// # Errors
    ///
    /// Refuses whitespace, three-dot ranges, more than one range,
    /// standalone revisions, and a missing range start.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text == "HEAD" {
            return Ok(Self::Head);
        }
        if text.chars().any(char::is_whitespace) {
            return Err(Error::UnsupportedForm {
                selector: text.to_owned(),
                reason: "whitespace is not part of the initial selector language",
            });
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
        Ok(Self::Range {
            start: start.to_owned(),
            end: (!end.is_empty()).then(|| end.to_owned()),
        })
    }
}

/// The ratified `HEAD` and range dispatch outcomes of ARCHITECTURE
/// Section 6.2.
#[expect(
    clippy::exhaustive_enums,
    reason = "the dispatch outcomes of ARCHITECTURE Section 6.2 are closed: adding a rule must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    /// Pending checkout changes exist: `HEAD` tree versus the captured
    /// current checkout.
    PendingCheckout,
    /// A clean non-root `HEAD`: first-parent tree versus `HEAD` tree.
    FirstParent,
    /// A clean root `HEAD`: Git's empty tree versus `HEAD` tree.
    Root,
    /// An explicit range: start tree versus `HEAD` tree.
    Range,
}

/// One zero-context hunk: the exact changed line ranges on each side.
#[expect(
    clippy::exhaustive_structs,
    reason = "a hunk is exactly its four line ranges; the shape is the normalized-output contract"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hunk {
    /// The first changed line on the before side.
    pub before_start: u32,
    /// The changed line count on the before side.
    pub before_lines: u32,
    /// The first changed line on the after side.
    pub after_start: u32,
    /// The changed line count on the after side.
    pub after_lines: u32,
}

/// One normalized change kind with Git's path and rename information
/// preserved.
#[expect(
    clippy::exhaustive_enums,
    reason = "the ratified name-status set is closed: adding a kind must break every match"
)]
#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    /// The path exists only on the after side.
    Added {
        /// The added repository-relative path.
        path: String,
    },
    /// The path exists only on the before side.
    Deleted {
        /// The deleted repository-relative path.
        path: String,
    },
    /// The path exists on both sides with different content.
    Modified {
        /// The modified repository-relative path.
        path: String,
    },
    /// The path moved, with Git's similarity score preserved.
    Renamed {
        /// The before-side repository-relative path.
        from: String,
        /// The after-side repository-relative path.
        to: String,
        /// Git's similarity score; `100` is a pure rename.
        score: u8,
    },
}

impl Kind {
    /// The canonical after-side path (before-side for deletions) the
    /// change is keyed and ordered by.
    #[inline]
    #[must_use]
    pub fn key(&self) -> &str {
        match self {
            Self::Added { path } | Self::Deleted { path } | Self::Modified { path } => path,
            Self::Renamed { to, .. } => to,
        }
    }
}

/// One normalized change: a kind plus its zero-context hunks. A pure
/// rename carries no hunks.
#[expect(
    clippy::exhaustive_structs,
    reason = "a change is exactly one kind plus its hunks; the shape is the normalized-output contract"
)]
#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    /// The change's kind and paths.
    pub kind: Kind,
    /// The change's zero-context hunks in patch order.
    pub hunks: Vec<Hunk>,
}

/// One resolved selector: the recorded invocation inputs, the chosen
/// dispatch, the snapshot pair, and the normalized changes.
#[expect(
    clippy::exhaustive_structs,
    reason = "a resolution is exactly the recorded inputs, dispatch, snapshots, and changes; the shape is the resolution contract"
)]
#[derive(Debug, PartialEq, Eq)]
pub struct Resolution {
    /// The dispatch rule the resolution chose.
    pub dispatch: Dispatch,
    /// The recorded initial `HEAD` commit ID.
    pub head: String,
    /// The before-snapshot tree ID.
    pub before_tree: String,
    /// The after-snapshot tree ID.
    pub after_tree: String,
    /// The captured checkout tree ID, recorded as an invocation input
    /// for every dispatch; it equals [`Self::after_tree`] for a
    /// pending checkout and the `HEAD` tree for a clean one.
    pub checkout: String,
    /// The normalized changes ordered by [`Kind::key`].
    pub changes: Vec<Change>,
}

/// One selector resolution failure.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the refusal set of the ratified mechanics is closed: adding a refusal must break every match"
)]
#[derive(Debug)]
pub enum Error {
    /// A range selects nothing: its start resolves to `HEAD` itself.
    EmptyRange {
        /// The refused start expression.
        start: String,
        /// The current `HEAD` commit ID both expressions resolve to.
        head: String,
    },
    /// A range end does not resolve to the current `HEAD`.
    EndNotHead {
        /// The refused end expression.
        expression: String,
        /// The commit ID the end expression resolves to.
        resolved: String,
        /// The current `HEAD` commit ID.
        head: String,
    },
    /// A harness Git or filesystem operation failed.
    Fixture {
        /// The underlying harness failure.
        source: FixtureError,
    },
    /// Git produced diff output the normalizer does not accept.
    InvalidDiff {
        /// The rendered detail.
        detail: String,
    },
    /// A range is missing its start expression.
    MissingStart {
        /// The refused selector text.
        selector: String,
    },
    /// A valid commit that is not an ancestor of `HEAD` starts the
    /// range.
    NonAncestor {
        /// The refused start expression.
        start: String,
        /// The commit ID the start expression resolves to.
        resolved: String,
    },
    /// A recorded invocation input changed before postflight.
    StaleInput {
        /// The rendered drift detail.
        detail: String,
    },
    /// A selector form outside the initial selector language.
    UnsupportedForm {
        /// The refused selector text.
        selector: String,
        /// Why the form is outside the language.
        reason: &'static str,
    },
    /// An expression does not resolve to a commit.
    UnresolvableExpression {
        /// The refused expression.
        expression: String,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyRange { start, head } => write!(
                f,
                "range start {start} resolves to the current HEAD {head}: an identity-empty range \
                 selects nothing"
            ),
            Self::EndNotHead {
                expression,
                resolved,
                head,
            } => write!(
                f,
                "range end {expression} resolves to {resolved}, not the current HEAD {head}"
            ),
            Self::Fixture { source } => write!(f, "fixture operation failed: {source}"),
            Self::InvalidDiff { detail } => write!(f, "unexpected diff output: {detail}"),
            Self::MissingStart { selector } => {
                write!(f, "selector {selector} is missing its range start")
            }
            Self::NonAncestor { start, resolved } => write!(
                f,
                "range start {start} resolves to {resolved}, which is not an ancestor of HEAD"
            ),
            Self::StaleInput { detail } => write!(f, "a recorded input drifted: {detail}"),
            Self::UnsupportedForm { selector, reason } => {
                write!(f, "selector {selector} is unsupported: {reason}")
            }
            Self::UnresolvableExpression { expression } => {
                write!(f, "expression {expression} does not resolve to a commit")
            }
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
            Self::Fixture { source } => Some(source),
            Self::EmptyRange { .. }
            | Self::EndNotHead { .. }
            | Self::InvalidDiff { .. }
            | Self::MissingStart { .. }
            | Self::NonAncestor { .. }
            | Self::StaleInput { .. }
            | Self::UnsupportedForm { .. }
            | Self::UnresolvableExpression { .. } => None,
        }
    }
}

impl From<FixtureError> for Error {
    #[inline]
    fn from(source: FixtureError) -> Self {
        Self::Fixture { source }
    }
}

/// Resolves one parsed selector against the repository using the
/// ratified dispatch and validation rules, recording the invocation
/// inputs postflight later checks.
///
/// # Errors
///
/// Returns a refusal for invalid, unsupported, identity-empty,
/// non-ancestor, or non-`HEAD`-ended ranges, and a fixture error when
/// a recorded vector fails.
#[inline]
pub fn resolve(repo: &Repo, selector: &Selector) -> Result<Resolution, Error> {
    let head = capture::run(repo, &capture::peel_to_commit("HEAD"))?;
    match selector {
        Selector::Head => resolve_head(repo, head),
        Selector::Range { start, end } => resolve_range(repo, &head, start, end.as_deref()),
    }
}

/// Rechecks the recorded invocation inputs: the initial `HEAD` and the
/// captured checkout tree.
///
/// # Errors
///
/// Returns [`Error::StaleInput`] when `HEAD` or the checkout bytes
/// changed after resolution, and a fixture error when a recorded
/// vector fails.
#[inline]
pub fn postflight(repo: &Repo, resolution: &Resolution) -> Result<(), Error> {
    let head = capture::run(repo, &capture::peel_to_commit("HEAD"))?;
    if head != resolution.head {
        return Err(Error::StaleInput {
            detail: format!("HEAD moved from {} to {head}", resolution.head),
        });
    }
    let checkout = capture::snapshot_tree(repo)?;
    if checkout != resolution.checkout {
        return Err(Error::StaleInput {
            detail: format!(
                "the checkout snapshot moved from {} to {checkout}",
                resolution.checkout
            ),
        });
    }
    Ok(())
}

/// Applies the pending-checkout, first-parent, or root rule to the
/// `HEAD` selector (ARCHITECTURE Section 6.2).
fn resolve_head(repo: &Repo, head: String) -> Result<Resolution, Error> {
    let tracked = capture::run(repo, &capture::TRACKED_PROBE)?;
    let untracked = capture::run(repo, &capture::UNTRACKED_PROBE)?;
    let head_tree = capture::run(repo, &capture::tree_of("HEAD"))?;
    let checkout = capture::snapshot_tree(repo)?;
    let (dispatch, before_tree, after_tree) = if !tracked.is_empty() || !untracked.is_empty() {
        (Dispatch::PendingCheckout, head_tree, checkout.clone())
    } else if let Some(parent_tree) = capture::probe(repo, &capture::tree_of("HEAD^1"))? {
        (Dispatch::FirstParent, parent_tree, head_tree)
    } else {
        (Dispatch::Root, capture::EMPTY_TREE_ID.to_owned(), head_tree)
    };
    let changes = diff_trees(repo, &before_tree, &after_tree)?;
    Ok(Resolution {
        dispatch,
        head,
        before_tree,
        after_tree,
        checkout,
        changes,
    })
}

/// Validates and resolves one explicit two-dot range into the
/// committed endpoint tree diff from its start to `HEAD`.
fn resolve_range(
    repo: &Repo,
    head: &str,
    start: &str,
    end: Option<&str>,
) -> Result<Resolution, Error> {
    let operations = RangeOperations {
        commit: Box::new(|expression| {
            capture::probe(repo, &capture::peel_to_commit(expression)).map_err(Error::from)
        }),
        ancestor: Box::new(|resolved_start, resolved_head| {
            capture::probe(repo, &capture::is_ancestor(resolved_start, resolved_head))
                .map_err(Error::from)
        }),
        tree: Box::new(|expression| {
            capture::run(repo, &capture::tree_of(expression)).map_err(Error::from)
        }),
        checkout: Box::new(|| capture::snapshot_tree(repo).map_err(Error::from)),
        diff: Box::new(|before, after| diff_trees(repo, before, after)),
    };
    resolve_range_with(&operations, head, start, end)
}

/// One commit-resolution operation used by the range resolver.
type CommitOperation<'repo> = dyn Fn(&str) -> Result<Option<String>, Error> + 'repo;

/// One ancestry operation used by the range resolver.
type AncestorOperation<'repo> = dyn Fn(&str, &str) -> Result<Option<String>, Error> + 'repo;

/// One tree-resolution operation used by the range resolver.
type TreeOperation<'repo> = dyn Fn(&str) -> Result<String, Error> + 'repo;

/// One checkout-capture operation used by the range resolver.
type CheckoutOperation<'repo> = dyn Fn() -> Result<String, Error> + 'repo;

/// One tree-diff operation used by the range resolver.
type DiffOperation<'repo> = dyn Fn(&str, &str) -> Result<Vec<Change>, Error> + 'repo;

/// The exact fallible operations consumed by one range resolution.
struct RangeOperations<'repo> {
    /// Resolves one expression to a commit when possible.
    commit: Box<CommitOperation<'repo>>,
    /// Proves that one resolved start is an ancestor of `HEAD`.
    ancestor: Box<AncestorOperation<'repo>>,
    /// Resolves one commit to its tree.
    tree: Box<TreeOperation<'repo>>,
    /// Captures the current checkout tree.
    checkout: Box<CheckoutOperation<'repo>>,
    /// Normalizes the diff between two trees.
    diff: Box<DiffOperation<'repo>>,
}

/// Resolves one range through an explicit operation boundary so every external
/// refusal remains directly testable.
fn resolve_range_with(
    operations: &RangeOperations<'_>,
    head: &str,
    start: &str,
    end: Option<&str>,
) -> Result<Resolution, Error> {
    let end_expression = end.unwrap_or("HEAD");
    let Some(resolved_end) = (operations.commit)(end_expression)? else {
        return Err(Error::UnresolvableExpression {
            expression: end_expression.to_owned(),
        });
    };
    if resolved_end != head {
        return Err(Error::EndNotHead {
            expression: end_expression.to_owned(),
            resolved: resolved_end,
            head: head.to_owned(),
        });
    }
    let before_tree = if start == capture::EMPTY_TREE_ID {
        capture::EMPTY_TREE_ID.to_owned()
    } else {
        let Some(resolved_start) = (operations.commit)(start)? else {
            return Err(Error::UnresolvableExpression {
                expression: start.to_owned(),
            });
        };
        if resolved_start == head {
            return Err(Error::EmptyRange {
                start: start.to_owned(),
                head: head.to_owned(),
            });
        }
        if (operations.ancestor)(&resolved_start, head)?.is_none() {
            return Err(Error::NonAncestor {
                start: start.to_owned(),
                resolved: resolved_start,
            });
        }
        (operations.tree)(&resolved_start)?
    };
    let after_tree = (operations.tree)(head)?;
    let checkout = (operations.checkout)()?;
    let changes = (operations.diff)(&before_tree, &after_tree)?;
    Ok(Resolution {
        dispatch: Dispatch::Range,
        head: head.to_owned(),
        before_tree,
        after_tree,
        checkout,
        changes,
    })
}

/// Diffs two trees through the recorded vectors and normalizes the
/// result: name-status kinds joined with zero-context hunks, ordered
/// by canonical path.
fn diff_trees(repo: &Repo, before: &str, after: &str) -> Result<Vec<Change>, Error> {
    let raw_status = capture::run(repo, &capture::name_status_diff(before, after))?;
    let raw_patch = capture::run(repo, &capture::patch_diff(before, after))?;
    let mut hunks = parse_patch(&raw_patch)?;
    let mut changes: Vec<Change> = parse_name_status(&raw_status)?
        .into_iter()
        .map(|kind| Change {
            hunks: hunks.remove(kind.key()).unwrap_or_default(),
            kind,
        })
        .collect();
    if !hunks.is_empty() {
        let orphaned: Vec<&String> = hunks.keys().collect();
        return Err(Error::InvalidDiff {
            detail: format!("hunks without a matching change record: {orphaned:?}"),
        });
    }
    changes.sort_by(|left, right| left.kind.key().cmp(right.kind.key()));
    Ok(changes)
}

/// Parses NUL-separated `--name-status` records into change kinds,
/// refusing any status outside the ratified set.
fn parse_name_status(raw: &str) -> Result<Vec<Kind>, Error> {
    let mut records = raw.split('\u{0}').filter(|record| !record.is_empty());
    let mut kinds = Vec::new();
    while let Some(status) = records.next() {
        let kind = match status {
            "A" => Kind::Added {
                path: next_record(&mut records, status)?,
            },
            "D" => Kind::Deleted {
                path: next_record(&mut records, status)?,
            },
            "M" => Kind::Modified {
                path: next_record(&mut records, status)?,
            },
            other => match other.strip_prefix('R') {
                Some(score_text) => {
                    let score = score_text
                        .parse::<u8>()
                        .map_err(|_error| Error::InvalidDiff {
                            detail: format!("unparseable rename score in status {other}"),
                        })?;
                    Kind::Renamed {
                        from: next_record(&mut records, status)?,
                        to: next_record(&mut records, status)?,
                        score,
                    }
                }
                None => {
                    return Err(Error::InvalidDiff {
                        detail: format!("unsupported change status {other}"),
                    });
                }
            },
        };
        kinds.push(kind);
    }
    Ok(kinds)
}

/// Takes the next path record of one name-status entry.
fn next_record<'raw, Records>(records: &mut Records, status: &str) -> Result<String, Error>
where
    Records: Iterator<Item = &'raw str>,
{
    records
        .next()
        .map(str::to_owned)
        .ok_or_else(|| Error::InvalidDiff {
            detail: format!("status {status} is missing a path record"),
        })
}

/// Parses zero-context patch text into hunks keyed by canonical path:
/// the after-side path, or the before-side path for deletions.
fn parse_patch(raw: &str) -> Result<BTreeMap<String, Vec<Hunk>>, Error> {
    let mut hunks: BTreeMap<String, Vec<Hunk>> = BTreeMap::new();
    let mut before_path: Option<String> = None;
    let mut current: Option<String> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("--- ") {
            before_path = parse_side(rest, "a/");
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            current = parse_side(rest, "b/").or_else(|| before_path.clone());
        } else if let Some(header) = line.strip_prefix("@@ -") {
            let key = current.clone().ok_or_else(|| Error::InvalidDiff {
                detail: format!("hunk header before any file header: {line}"),
            })?;
            hunks
                .entry(key)
                .or_default()
                .push(parse_hunk_header(header)?);
        } else {
            // Patch body and metadata lines carry no range data.
        }
    }
    Ok(hunks)
}

/// Parses one `---`/`+++` side into its repository-relative path;
/// `/dev/null` marks an absent side.
fn parse_side(rest: &str, prefix: &str) -> Option<String> {
    if rest == "/dev/null" {
        None
    } else {
        Some(
            rest.strip_prefix(prefix)
                .map_or_else(|| rest.to_owned(), str::to_owned),
        )
    }
}

/// Parses the ranges of one `@@ -<before> +<after> @@` header with the
/// leading `@@ -` already removed.
fn parse_hunk_header(rest: &str) -> Result<Hunk, Error> {
    let ranges = rest
        .split_once(" @@")
        .ok_or_else(|| Error::InvalidDiff {
            detail: format!("unterminated hunk header: {rest}"),
        })?
        .0;
    let (before, after) = ranges.split_once(" +").ok_or_else(|| Error::InvalidDiff {
        detail: format!("hunk header without both sides: {rest}"),
    })?;
    let (before_start, before_lines) = parse_line_range(before)?;
    let (after_start, after_lines) = parse_line_range(after)?;
    Ok(Hunk {
        before_start,
        before_lines,
        after_start,
        after_lines,
    })
}

/// Parses one `<start>[,<lines>]` range; an omitted count means one
/// line.
fn parse_line_range(text: &str) -> Result<(u32, u32), Error> {
    let (start_text, lines_text) = text.split_once(',').unwrap_or((text, "1"));
    let start = start_text
        .parse::<u32>()
        .map_err(|_error| Error::InvalidDiff {
            detail: format!("unparseable range start in {text}"),
        })?;
    let lines = lines_text
        .parse::<u32>()
        .map_err(|_error| Error::InvalidDiff {
            detail: format!("unparseable range count in {text}"),
        })?;
    Ok((start, lines))
}

#[cfg(test)]
/// Selector-mechanics tests: every ratified selector form, refusal,
/// and drift case against real repositories, grouped by the contract
/// function under test.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {
    use super::{Change, Hunk, Kind};

    /// Deterministic range operations shared by unit and property contracts.
    pub(super) mod range_fixtures {
        use super::super::{Error, RangeOperations, resolve_range_with};
        use crate::capture::EMPTY_TREE_ID;
        use crate::scratch::Error as FixtureError;

        /// One external operation that may refuse.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum Stage {
            EndCommit,
            StartCommit,
            Ancestry,
            StartTree,
            AfterTree,
            Checkout,
            Diff,
        }

        /// One deterministic external refusal.
        fn refusal() -> Error {
            Error::Fixture {
                source: FixtureError::Git {
                    detail: "scripted range refusal".to_owned(),
                },
            }
        }

        /// Builds operations that refuse at one exact stage when requested.
        fn operations(head: &str, start: &str, failure: Option<Stage>) -> RangeOperations<'static> {
            let head_for_commit = head.to_owned();
            let head_for_tree = head.to_owned();
            let start_for_tree = start.to_owned();
            RangeOperations {
                commit: Box::new(move |expression| {
                    let end_expression = expression == "HEAD";
                    if failure == Some(Stage::EndCommit) && end_expression {
                        return Err(refusal());
                    }
                    if failure == Some(Stage::StartCommit) && !end_expression {
                        return Err(refusal());
                    }
                    match expression {
                        "HEAD" | "identity" => Ok(Some(head_for_commit.clone())),
                        "missing-end" | "missing-start" => Ok(None),
                        other => Ok(Some(other.to_owned())),
                    }
                }),
                ancestor: Box::new(move |resolved, _head| {
                    if failure == Some(Stage::Ancestry) {
                        return Err(refusal());
                    }
                    if resolved == "non-ancestor" {
                        Ok(None)
                    } else {
                        Ok(Some(String::new()))
                    }
                }),
                tree: Box::new(move |expression| {
                    if failure == Some(Stage::StartTree) && expression == start_for_tree {
                        return Err(refusal());
                    }
                    if failure == Some(Stage::AfterTree) && expression == head_for_tree {
                        return Err(refusal());
                    }
                    Ok(format!("{expression}-tree"))
                }),
                checkout: Box::new(move || {
                    if failure == Some(Stage::Checkout) {
                        Err(refusal())
                    } else {
                        Ok("checkout-tree".to_owned())
                    }
                }),
                diff: Box::new(move |_before, _after| {
                    if failure == Some(Stage::Diff) {
                        Err(refusal())
                    } else {
                        Ok(Vec::new())
                    }
                }),
            }
        }

        /// Exercises every semantic outcome and fallible operation boundary.
        pub(in crate::selector) fn verify(head: &str, start: &str) {
            let successful = operations(head, start, None);
            let ordinary = resolve_range_with(&successful, head, start, None)
                .expect("the strict ancestor range must resolve");
            assert_eq!(ordinary.before_tree, format!("{start}-tree"));

            let empty = resolve_range_with(&successful, head, EMPTY_TREE_ID, Some("HEAD"))
                .expect("the empty-tree range must resolve");
            assert_eq!(empty.before_tree, EMPTY_TREE_ID);

            let missing_end = resolve_range_with(&successful, head, start, Some("missing-end"))
                .expect_err("an unresolvable end must refuse");
            assert!(matches!(missing_end, Error::UnresolvableExpression { .. }));

            let wrong_end = resolve_range_with(&successful, head, start, Some("other-end"))
                .expect_err("an end other than HEAD must refuse");
            assert!(matches!(wrong_end, Error::EndNotHead { .. }));

            let missing_start = resolve_range_with(&successful, head, "missing-start", None)
                .expect_err("an unresolvable start must refuse");
            assert!(matches!(
                missing_start,
                Error::UnresolvableExpression { .. }
            ));

            let identity = resolve_range_with(&successful, head, "identity", None)
                .expect_err("an identity range must refuse");
            assert!(matches!(identity, Error::EmptyRange { .. }));

            let non_ancestor = resolve_range_with(&successful, head, "non-ancestor", None)
                .expect_err("a non-ancestor range must refuse");
            assert!(matches!(non_ancestor, Error::NonAncestor { .. }));

            for stage in [
                Stage::EndCommit,
                Stage::StartCommit,
                Stage::Ancestry,
                Stage::StartTree,
                Stage::AfterTree,
                Stage::Checkout,
                Stage::Diff,
            ] {
                let refusing = operations(head, start, Some(stage));
                let error = resolve_range_with(&refusing, head, start, None)
                    .expect_err("the scripted external operation must refuse");
                assert!(matches!(error, Error::Fixture { .. }));
            }
        }
    }

    /// Builds one expected change from its kind and hunks.
    fn change(kind: Kind, hunks: &[Hunk]) -> Change {
        Change {
            kind,
            hunks: hunks.to_vec(),
        }
    }

    /// One expected zero-context hunk.
    const fn hunk(
        before_start: u32,
        before_lines: u32,
        after_start: u32,
        after_lines: u32,
    ) -> Hunk {
        Hunk {
            before_start,
            before_lines,
            after_start,
            after_lines,
        }
    }

    /// The expected normalized changes of the linear scenario's second
    /// commit: modify, delete, add, and pure rename in canonical order.
    fn linear_committed_changes() -> Vec<Change> {
        vec![
            change(
                Kind::Modified {
                    path: "alpha.txt".to_owned(),
                },
                &[hunk(2, 1, 2, 1)],
            ),
            change(
                Kind::Deleted {
                    path: "beta.txt".to_owned(),
                },
                &[hunk(1, 1, 0, 0)],
            ),
            change(
                Kind::Added {
                    path: "delta.txt".to_owned(),
                },
                &[hunk(0, 0, 1, 1)],
            ),
            change(
                Kind::Renamed {
                    from: "gamma.txt".to_owned(),
                    to: "moved/gamma.txt".to_owned(),
                    score: 100,
                },
                &[],
            ),
        ]
    }

    pub(super) mod selector {
        mod parse {
            use super::super::super::{Error, Selector};

            #[test]
            fn parses_the_current_change_selector() {
                assert_eq!(
                    Selector::parse("HEAD").expect("HEAD must parse"),
                    Selector::Head
                );
            }

            #[test]
            fn parses_an_explicit_two_dot_range() {
                assert_eq!(
                    Selector::parse("main..HEAD").expect("the range must parse"),
                    Selector::Range {
                        start: "main".to_owned(),
                        end: Some("HEAD".to_owned()),
                    }
                );
            }

            #[test]
            fn normalizes_an_omitted_end_to_none() {
                assert_eq!(
                    Selector::parse("main..").expect("the range must parse"),
                    Selector::Range {
                        start: "main".to_owned(),
                        end: None,
                    }
                );
            }

            #[test]
            fn refuses_a_three_dot_range() {
                let error = Selector::parse("main...HEAD").expect_err("the range must refuse");
                assert!(
                    matches!(error, Error::UnsupportedForm { .. }),
                    "expected an unsupported form: {error}"
                );
            }

            #[test]
            fn refuses_a_standalone_revision() {
                let error = Selector::parse("main").expect_err("the revision must refuse");
                assert!(
                    matches!(error, Error::UnsupportedForm { .. }),
                    "expected an unsupported form: {error}"
                );
            }

            #[test]
            fn refuses_a_missing_start() {
                let error = Selector::parse("..HEAD").expect_err("the range must refuse");
                assert!(
                    matches!(error, Error::MissingStart { .. }),
                    "expected a missing start: {error}"
                );
            }

            #[test]
            fn refuses_whitespace() {
                let error = Selector::parse("main..HEAD extra").expect_err("the text must refuse");
                assert!(
                    matches!(error, Error::UnsupportedForm { .. }),
                    "expected an unsupported form: {error}"
                );
            }

            #[test]
            fn refuses_a_second_range() {
                let error = Selector::parse("a..b..c").expect_err("the text must refuse");
                assert!(
                    matches!(error, Error::UnsupportedForm { .. }),
                    "expected an unsupported form: {error}"
                );
            }
        }
    }

    mod resolve {
        use super::super::{Dispatch, Error, Kind, Selector, resolve};
        use super::range_fixtures::verify;
        use super::{change, hunk, linear_committed_changes};
        use crate::capture::EMPTY_TREE_ID;
        use crate::scenario::{
            Forked, Linear, Merged, Rewritten, Rooted, add_ignored, add_untracked, modify_tracked,
            stage_index_only,
        };

        #[test]
        fn preserves_every_injected_range_operation_outcome() {
            verify("head-object", "start-object");
        }

        #[test]
        fn dispatches_pending_checkout_for_a_tracked_modification() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let resolution =
                resolve(&linear.repo, &Selector::Head).expect("the selector must resolve");
            assert_eq!(resolution.dispatch, Dispatch::PendingCheckout);
            assert_eq!(resolution.after_tree, resolution.checkout);
            assert_eq!(
                resolution.changes,
                [change(
                    Kind::Modified {
                        path: "alpha.txt".to_owned(),
                    },
                    &[hunk(3, 0, 4, 1)],
                )]
            );
        }

        #[test]
        fn dispatches_pending_checkout_for_an_untracked_addition() {
            let linear = Linear::build().expect("the scenario must build");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let resolution =
                resolve(&linear.repo, &Selector::Head).expect("the selector must resolve");
            assert_eq!(resolution.dispatch, Dispatch::PendingCheckout);
            assert_eq!(
                resolution.changes,
                [change(
                    Kind::Added {
                        path: "untracked.txt".to_owned(),
                    },
                    &[hunk(0, 0, 1, 1)],
                )]
            );
        }

        #[test]
        fn treats_an_ignored_only_addition_as_clean() {
            let linear = Linear::build().expect("the scenario must build");
            add_ignored(&linear.repo).expect("the mutation must apply");
            let resolution =
                resolve(&linear.repo, &Selector::Head).expect("the selector must resolve");
            assert_eq!(resolution.dispatch, Dispatch::FirstParent);
        }

        #[test]
        fn treats_an_index_only_change_as_clean() {
            let linear = Linear::build().expect("the scenario must build");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            let resolution =
                resolve(&linear.repo, &Selector::Head).expect("the selector must resolve");
            assert_eq!(resolution.dispatch, Dispatch::FirstParent);
            assert_eq!(
                resolution.checkout, resolution.after_tree,
                "the captured checkout must hold HEAD bytes, not index bytes"
            );
            assert_eq!(resolution.changes, linear_committed_changes());
        }

        #[test]
        fn dispatches_first_parent_for_a_clean_ordinary_head() {
            let linear = Linear::build().expect("the scenario must build");
            let resolution =
                resolve(&linear.repo, &Selector::Head).expect("the selector must resolve");
            assert_eq!(resolution.dispatch, Dispatch::FirstParent);
            assert_eq!(resolution.head, linear.second);
            assert_eq!(resolution.changes, linear_committed_changes());
        }

        #[test]
        fn joins_a_scored_rename_with_its_hunks_by_the_after_path() {
            let rewritten = Rewritten::build().expect("the scenario must build");
            let resolution =
                resolve(&rewritten.repo, &Selector::Head).expect("the selector must resolve");
            assert_eq!(resolution.dispatch, Dispatch::FirstParent);
            assert_eq!(
                resolution.changes,
                [change(
                    Kind::Renamed {
                        from: "epsilon.txt".to_owned(),
                        to: "moved/epsilon.txt".to_owned(),
                        score: 80,
                    },
                    &[hunk(8, 1, 8, 1)],
                )]
            );
        }

        #[test]
        fn dispatches_first_parent_one_for_a_merge_head() {
            let merged = Merged::build().expect("the scenario must build");
            let resolution =
                resolve(&merged.repo, &Selector::Head).expect("the selector must resolve");
            assert_eq!(resolution.dispatch, Dispatch::FirstParent);
            let ours_tree = merged
                .repo
                .git(&[
                    "rev-parse",
                    "--verify",
                    &format!("{}^{{tree}}", merged.ours),
                ])
                .expect("the ours tree must resolve");
            assert_eq!(
                resolution.before_tree, ours_tree,
                "the before snapshot must be parent one, the branch before the merge"
            );
            assert_eq!(
                resolution.changes,
                [change(
                    Kind::Added {
                        path: "feature.txt".to_owned(),
                    },
                    &[hunk(0, 0, 1, 1)],
                )]
            );
        }

        #[test]
        fn dispatches_the_empty_tree_for_a_clean_root_head() {
            let rooted = Rooted::build().expect("the scenario must build");
            let resolution =
                resolve(&rooted.repo, &Selector::Head).expect("the selector must resolve");
            assert_eq!(resolution.dispatch, Dispatch::Root);
            assert_eq!(resolution.before_tree, EMPTY_TREE_ID);
            assert_eq!(
                resolution.changes,
                [change(
                    Kind::Added {
                        path: "alpha.txt".to_owned(),
                    },
                    &[hunk(0, 0, 1, 3)],
                )]
            );
        }

        #[test]
        fn resolves_an_explicit_range_to_the_endpoint_tree_diff() {
            let linear = Linear::build().expect("the scenario must build");
            let selector = Selector::Range {
                start: linear.first.clone(),
                end: Some("HEAD".to_owned()),
            };
            let resolution = resolve(&linear.repo, &selector).expect("the selector must resolve");
            assert_eq!(resolution.dispatch, Dispatch::Range);
            assert_eq!(resolution.changes, linear_committed_changes());
        }

        #[test]
        fn resolves_the_canonical_empty_tree_as_a_range_start() {
            let linear = Linear::build().expect("the scenario must build");
            let selector = Selector::Range {
                start: EMPTY_TREE_ID.to_owned(),
                end: Some("HEAD".to_owned()),
            };
            let resolution =
                resolve(&linear.repo, &selector).expect("the empty-tree range must resolve");
            assert_eq!(resolution.dispatch, Dispatch::Range);
            assert_eq!(resolution.before_tree, EMPTY_TREE_ID);
        }

        #[test]
        fn resolves_equivalent_range_spellings_identically() {
            let linear = Linear::build().expect("the scenario must build");
            let explicit = resolve(
                &linear.repo,
                &Selector::Range {
                    start: linear.first.clone(),
                    end: Some("HEAD".to_owned()),
                },
            )
            .expect("the explicit end must resolve");
            for end in [None, Some("main".to_owned()), Some("@".to_owned())] {
                let alias = resolve(
                    &linear.repo,
                    &Selector::Range {
                        start: linear.first.clone(),
                        end,
                    },
                )
                .expect("the alias end must resolve");
                assert_eq!(alias, explicit);
            }
        }

        #[test]
        fn keeps_pending_changes_out_of_an_explicit_range() {
            let linear = Linear::build().expect("the scenario must build");
            let selector = Selector::Range {
                start: linear.first.clone(),
                end: None,
            };
            let clean = resolve(&linear.repo, &selector).expect("the clean range must resolve");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let dirty = resolve(&linear.repo, &selector).expect("the dirty range must resolve");
            assert_eq!(
                dirty.changes, clean.changes,
                "pending checkout changes must not widen an explicit range"
            );
            assert_ne!(
                dirty.checkout, dirty.after_tree,
                "the dirty checkout must still be captured as an execution input"
            );
        }

        #[test]
        fn resolving_twice_reproduces_the_identical_resolution() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            add_untracked(&linear.repo).expect("the mutation must apply");
            let first =
                resolve(&linear.repo, &Selector::Head).expect("the first pass must resolve");
            let second =
                resolve(&linear.repo, &Selector::Head).expect("the second pass must resolve");
            assert_eq!(first, second);
        }

        #[test]
        fn refuses_an_end_that_is_not_head() {
            let linear = Linear::build().expect("the scenario must build");
            let selector = Selector::Range {
                start: linear.first.clone(),
                end: Some(linear.first.clone()),
            };
            let error = resolve(&linear.repo, &selector).expect_err("the range must refuse");
            assert!(
                matches!(error, Error::EndNotHead { .. }),
                "expected an end-not-HEAD refusal: {error}"
            );
        }

        #[test]
        fn refuses_an_unresolvable_end_expression() {
            let linear = Linear::build().expect("the scenario must build");
            let selector = Selector::Range {
                start: linear.first,
                end: Some("no-such-end".to_owned()),
            };
            let error = resolve(&linear.repo, &selector).expect_err("the range must refuse");
            assert!(
                matches!(error, Error::UnresolvableExpression { .. }),
                "expected an unresolvable expression: {error}"
            );
        }

        #[test]
        fn refuses_an_equal_start_as_an_identity_empty_range() {
            let linear = Linear::build().expect("the scenario must build");
            let selector = Selector::Range {
                start: "HEAD".to_owned(),
                end: None,
            };
            let error = resolve(&linear.repo, &selector).expect_err("the range must refuse");
            assert!(
                matches!(error, Error::EmptyRange { .. }),
                "expected an identity-empty refusal: {error}"
            );
        }

        #[test]
        fn refuses_a_non_ancestor_start() {
            let forked = Forked::build().expect("the scenario must build");
            let selector = Selector::Range {
                start: "side".to_owned(),
                end: None,
            };
            let error = resolve(&forked.repo, &selector).expect_err("the range must refuse");
            assert!(
                matches!(error, Error::NonAncestor { .. }),
                "expected a non-ancestor refusal: {error}"
            );
        }

        #[test]
        fn refuses_the_explicit_first_parent_of_a_root_start() {
            let rooted = Rooted::build().expect("the scenario must build");
            let selector = Selector::Range {
                start: "HEAD^1".to_owned(),
                end: None,
            };
            let error = resolve(&rooted.repo, &selector).expect_err("the range must refuse");
            assert!(
                matches!(error, Error::UnresolvableExpression { .. }),
                "expected an unresolvable expression: {error}"
            );
        }

        #[test]
        fn refuses_an_unknown_start_expression() {
            let linear = Linear::build().expect("the scenario must build");
            let selector = Selector::Range {
                start: "no-such-revision".to_owned(),
                end: None,
            };
            let error = resolve(&linear.repo, &selector).expect_err("the range must refuse");
            assert!(
                matches!(error, Error::UnresolvableExpression { .. }),
                "expected an unresolvable expression: {error}"
            );
        }

        #[test]
        fn refuses_a_non_commit_start_expression() {
            let linear = Linear::build().expect("the scenario must build");
            let selector = Selector::Range {
                start: "HEAD:alpha.txt".to_owned(),
                end: None,
            };
            let error = resolve(&linear.repo, &selector).expect_err("the range must refuse");
            assert!(
                matches!(error, Error::UnresolvableExpression { .. }),
                "expected an unresolvable expression: {error}"
            );
        }
    }

    mod display {
        use super::super::Error;
        use crate::scratch::Error as FixtureError;

        #[test]
        fn renders_an_identity_empty_range_refusal() {
            let error = Error::EmptyRange {
                start: "topic".to_owned(),
                head: "1234567".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "range start topic resolves to the current HEAD 1234567: an identity-empty range \
                 selects nothing"
            );
        }

        #[test]
        fn renders_an_end_not_head_refusal() {
            let error = Error::EndNotHead {
                expression: "topic".to_owned(),
                resolved: "1234567".to_owned(),
                head: "89abcde".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "range end topic resolves to 1234567, not the current HEAD 89abcde"
            );
        }

        #[test]
        fn renders_a_fixture_failure() {
            let error = Error::Fixture {
                source: FixtureError::Git {
                    detail: "git [\"status\"] exited unexpectedly".to_owned(),
                },
            };
            assert_eq!(
                error.to_string(),
                "fixture operation failed: fixture git command failed: git [\"status\"] exited \
                 unexpectedly"
            );
        }

        #[test]
        fn renders_an_invalid_diff_refusal() {
            let error = Error::InvalidDiff {
                detail: "unsupported change status T".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "unexpected diff output: unsupported change status T"
            );
        }

        #[test]
        fn renders_a_missing_start_refusal() {
            let error = Error::MissingStart {
                selector: "..HEAD".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "selector ..HEAD is missing its range start"
            );
        }

        #[test]
        fn renders_a_non_ancestor_refusal() {
            let error = Error::NonAncestor {
                start: "side".to_owned(),
                resolved: "1234567".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "range start side resolves to 1234567, which is not an ancestor of HEAD"
            );
        }

        #[test]
        fn renders_a_stale_input_refusal() {
            let error = Error::StaleInput {
                detail: "HEAD moved from 1234567 to 89abcde".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "a recorded input drifted: HEAD moved from 1234567 to 89abcde"
            );
        }

        #[test]
        fn renders_an_unsupported_form_refusal() {
            let error = Error::UnsupportedForm {
                selector: "main...HEAD".to_owned(),
                reason: "three-dot ranges are outside the initial selector language",
            };
            assert_eq!(
                error.to_string(),
                "selector main...HEAD is unsupported: three-dot ranges are outside the initial \
                 selector language"
            );
        }

        #[test]
        fn renders_an_unresolvable_expression_refusal() {
            let error = Error::UnresolvableExpression {
                expression: "no-such-revision".to_owned(),
            };
            assert_eq!(
                error.to_string(),
                "expression no-such-revision does not resolve to a commit"
            );
        }
    }

    mod postflight {
        use super::super::{Error, Selector, postflight, resolve};
        use crate::scenario::{Linear, add_untracked, modify_tracked, stage_index_only};

        #[test]
        fn accepts_unchanged_inputs() {
            let linear = Linear::build().expect("the scenario must build");
            let resolution =
                resolve(&linear.repo, &Selector::Head).expect("the selector must resolve");
            postflight(&linear.repo, &resolution).expect("unchanged inputs must pass");
        }

        #[test]
        fn accepts_an_index_only_staging_after_resolution() {
            let linear = Linear::build().expect("the scenario must build");
            let resolution =
                resolve(&linear.repo, &Selector::Head).expect("the selector must resolve");
            stage_index_only(&linear.repo).expect("the mutation must apply");
            postflight(&linear.repo, &resolution)
                .expect("an index-only change leaves the executed bytes unchanged");
        }

        #[test]
        fn refuses_a_moved_head() {
            let linear = Linear::build().expect("the scenario must build");
            let resolution =
                resolve(&linear.repo, &Selector::Head).expect("the selector must resolve");
            linear
                .repo
                .write_file("drift.txt", "drift one\n")
                .expect("the drift file must write");
            linear
                .repo
                .commit_all("Move HEAD mid-invocation")
                .expect("the drift commit must succeed");
            let error =
                postflight(&linear.repo, &resolution).expect_err("the moved HEAD must refuse");
            assert!(
                matches!(error, Error::StaleInput { .. }),
                "expected a stale-input refusal: {error}"
            );
        }

        #[test]
        fn refuses_a_dirtied_checkout() {
            let linear = Linear::build().expect("the scenario must build");
            let resolution =
                resolve(&linear.repo, &Selector::Head).expect("the selector must resolve");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let error = postflight(&linear.repo, &resolution)
                .expect_err("the dirtied checkout must refuse");
            assert!(
                matches!(error, Error::StaleInput { .. }),
                "expected a stale-input refusal: {error}"
            );
        }

        #[test]
        fn refuses_snapshot_drift_in_a_pending_checkout() {
            let linear = Linear::build().expect("the scenario must build");
            modify_tracked(&linear.repo).expect("the mutation must apply");
            let resolution =
                resolve(&linear.repo, &Selector::Head).expect("the selector must resolve");
            add_untracked(&linear.repo).expect("the drift mutation must apply");
            let error = postflight(&linear.repo, &resolution)
                .expect_err("the drifted snapshot must refuse");
            assert!(
                matches!(error, Error::StaleInput { .. }),
                "expected a stale-input refusal: {error}"
            );
        }
    }
}

#[cfg(test)]
/// Selector-grammar property tests, grouped by the contract function
/// under test.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "property tests live inline with the code under test"
)]
mod proptests {
    use proptest::prelude::Strategy;
    use proptest::string::string_regex;

    /// A revision expression free of range punctuation and whitespace, as
    /// the initial selector grammar admits between the two dots.
    fn expression() -> impl Strategy<Value = String> {
        string_regex("[A-Za-z0-9_/^~-]{1,12}").expect("the expression pattern must compile")
    }

    pub(super) mod selector {
        mod parse {
            use super::super::super::{Error, Selector};
            use super::super::expression;
            use proptest::prelude::proptest;
            use proptest::prop_assert;
            use proptest::prop_assert_eq;

            proptest! {
                #[test]
                fn round_trips_an_explicit_range(start in expression(), end in expression()) {
                    let parsed = Selector::parse(&format!("{start}..{end}"));
                    prop_assert_eq!(parsed.ok(), Some(Selector::Range { start, end: Some(end) }));
                }

                #[test]
                fn normalizes_every_omitted_end_to_none(start in expression()) {
                    let parsed = Selector::parse(&format!("{start}.."));
                    prop_assert_eq!(parsed.ok(), Some(Selector::Range { start, end: None }));
                }

                #[test]
                fn refuses_every_three_dot_range(start in expression(), end in expression()) {
                    let parsed = Selector::parse(&format!("{start}...{end}"));
                    let refused = matches!(parsed, Err(Error::UnsupportedForm { .. }));
                    prop_assert!(refused);
                }

                #[test]
                fn classifies_head_and_every_generated_standalone_revision(text in expression()) {
                    let head = Selector::parse("HEAD");
                    let parsed = Selector::parse(&text);

                    prop_assert_eq!(head.ok(), Some(Selector::Head));
                    if text == "HEAD" {
                        prop_assert_eq!(parsed.ok(), Some(Selector::Head));
                    } else {
                        let refused = matches!(parsed, Err(Error::UnsupportedForm { .. }));
                        prop_assert!(refused);
                    }
                }

                #[test]
                fn refuses_every_generated_range_without_a_start(end in expression()) {
                    let parsed = Selector::parse(&format!("..{end}"));
                    let refused = matches!(parsed, Err(Error::MissingStart { .. }));

                    prop_assert!(refused);
                }

                #[test]
                fn refuses_every_generated_second_range(
                    start in expression(),
                    middle in expression(),
                    end in expression(),
                ) {
                    let parsed = Selector::parse(&format!("{start}..{middle}..{end}"));
                    let refused = matches!(parsed, Err(Error::UnsupportedForm { .. }));

                    prop_assert!(refused);
                }

                #[test]
                fn never_accepts_arbitrary_text_with_whitespace(
                    start in expression(),
                    end in expression(),
                ) {
                    let parsed = Selector::parse(&format!("{start}..{end} {start}..{end}"));
                    let refused = matches!(parsed, Err(Error::UnsupportedForm { .. }));
                    prop_assert!(refused);
                }

                #[test]
                fn never_panics_on_arbitrary_text(text in ".{0,40}") {
                    drop(Selector::parse(&text));
                }
            }
        }
    }

    mod resolve {
        use super::super::tests::range_fixtures::verify;
        use super::super::{Dispatch, Error, Selector, resolve};
        use crate::capture::EMPTY_TREE_ID;
        use crate::scenario::{Forked, Linear, modify_tracked};
        use proptest::prelude::{ProptestConfig, any, prop_assert, prop_assert_eq, proptest};
        use proptest::string::string_regex;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn preserves_every_range_outcome(dirty_checkout in any::<bool>()) {
                let linear = Linear::build().expect("the scenario must build");
                if dirty_checkout {
                    modify_tracked(&linear.repo).expect("the checkout mutation must apply");
                }

                let ordinary = resolve(
                    &linear.repo,
                    &Selector::Range {
                        start: linear.first.clone(),
                        end: Some("HEAD".to_owned()),
                    },
                )
                .expect("the strict ancestor range must resolve");
                prop_assert_eq!(ordinary.dispatch, Dispatch::Range);

                let omitted_end = resolve(
                    &linear.repo,
                    &Selector::Range {
                        start: EMPTY_TREE_ID.to_owned(),
                        end: None,
                    },
                )
                .expect("the empty-tree range must resolve");
                prop_assert_eq!(omitted_end.before_tree, EMPTY_TREE_ID);

                let missing_end = resolve(
                    &linear.repo,
                    &Selector::Range {
                        start: linear.first.clone(),
                        end: Some("no-such-end".to_owned()),
                    },
                )
                .expect_err("an unresolvable end must refuse");
                let is_missing_end =
                    matches!(missing_end, Error::UnresolvableExpression { .. });
                prop_assert!(is_missing_end);

                let wrong_end = resolve(
                    &linear.repo,
                    &Selector::Range {
                        start: linear.first.clone(),
                        end: Some(linear.first.clone()),
                    },
                )
                .expect_err("an end other than HEAD must refuse");
                let is_wrong_end = matches!(wrong_end, Error::EndNotHead { .. });
                prop_assert!(is_wrong_end);

                let missing_start = resolve(
                    &linear.repo,
                    &Selector::Range {
                        start: "no-such-start".to_owned(),
                        end: None,
                    },
                )
                .expect_err("an unresolvable start must refuse");
                let is_missing_start =
                    matches!(missing_start, Error::UnresolvableExpression { .. });
                prop_assert!(is_missing_start);

                let identity = resolve(
                    &linear.repo,
                    &Selector::Range {
                        start: "HEAD".to_owned(),
                        end: None,
                    },
                )
                .expect_err("an identity range must refuse");
                let is_identity = matches!(identity, Error::EmptyRange { .. });
                prop_assert!(is_identity);

                let forked = Forked::build().expect("the scenario must build");
                let non_ancestor = resolve(
                    &forked.repo,
                    &Selector::Range {
                        start: "side".to_owned(),
                        end: None,
                    },
                )
                .expect_err("a non-ancestor start must refuse");
                let is_non_ancestor = matches!(non_ancestor, Error::NonAncestor { .. });
                prop_assert!(is_non_ancestor);
            }

            #[test]
            fn preserves_every_generated_identity_across_all_outcomes(
                head in string_regex("h[a-z0-9]{1,12}")
                    .expect("the head pattern must compile"),
                start in string_regex("s[a-z0-9]{1,12}")
                    .expect("the start pattern must compile"),
            ) {
                verify(&head, &start);
            }
        }
    }
}
