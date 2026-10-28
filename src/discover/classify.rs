//! Changed-hunk classification (ARCHITECTURE Section 7.3).
//!
//! Every changed file gets an explicit outcome rather than a silent
//! skip. A path no enabled target compiles is unowned, which covers
//! every non-Rust path; a Rust path whose changed ranges touch only a
//! gated test module or parser-confirmed trivia is ignorable; a Rust
//! path whose ranges touch owned active function spans selects those
//! functions; and recognized non-targeting constructs are retained as
//! skipped evidence.
//!
//! One hunk may select several functions and is never reduced to one:
//! a range that spans two adjacent functions selects both.
//!
//! Git attributes no line range to a mode-only modification. A valid
//! current Rust file that carries no hunk is therefore ignorable after
//! parsing proves its syntax; missing or non-text source still fails
//! closed. An exact rename carrying no hunk is ignorable without
//! another read because its content provably did not change.
//!
//! Classification is pure: it reads the after-side source text it is
//! given and never a file or a Git object. Supplying that text is the
//! impure shell's job (ARCHITECTURE Section 5).

#![expect(
    clippy::implicit_return,
    reason = "the classifier uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible classification is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the classification pipeline from change to outcome"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "each classification step is one named single-call helper so the rules stay reviewable"
)]

use crate::cargo::{self, Location, ModuleIndex};
use crate::discover::spans::{self, FileIndex, FunctionProjection, IndexedFunction};
use crate::failure::FailureClass;
use crate::git::blob::SourceProjectionFailure;
use crate::model::function::CfgActivity;
use crate::model::repository::RepositoryPath;
use crate::model::selector::{ChangeKind, FileChange, Hunk, LineSpan};
use crate::source::config::Configuration;
use crate::source::index::Entry;
use crate::source::intersect::{self, Lines, selects, selects_function};
use core::error;
use core::fmt;
use core::ops::Range;

/// One failure while classifying a changed file.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the classification refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The workspace context could not place the path.
    Location {
        /// The underlying workspace failure.
        source: cargo::Error,
    },
    /// The file did not lift into model identity.
    Spans {
        /// The underlying lifting failure.
        source: spans::Error,
    },
    /// A hunk names lines the source does not have.
    Lines {
        /// The file that carries the hunk.
        file: RepositoryPath,
        /// The underlying conversion failure.
        source: intersect::Error,
    },
    /// The after-side source of a change that has one was not
    /// supplied.
    MissingSource {
        /// The file whose source is missing.
        file: RepositoryPath,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match self {
            Self::Location { source } => source.class(),
            Self::Spans { source } => source.class(),
            Self::Lines { .. } | Self::MissingSource { .. } => FailureClass::Discovery,
        }
    }

    /// Separates successful source acquisitions retained by a later location
    /// refusal, or returns this ordinary classification refusal unchanged.
    pub(crate) fn into_source_projection(self) -> Result<SourceProjectionFailure<Self>, Self> {
        match self {
            Self::Location { source } => match source.into_source_projection() {
                Ok(projection) => {
                    let (acquisitions, cause) = projection.into_parts();
                    Ok(acquisitions.refused(Self::Location { source: cause }))
                }
                Err(ordinary_source) => Err(Self::Location {
                    source: ordinary_source,
                }),
            },
            ordinary @ (Self::Spans { .. } | Self::Lines { .. } | Self::MissingSource { .. }) => {
                Err(ordinary)
            }
        }
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Location { source } => write!(f, "{source}"),
            Self::Spans { source } => write!(f, "{source}"),
            Self::Lines { file, source } => write!(f, "{file}: {source}"),
            Self::MissingSource { file } => {
                write!(f, "the current source of {file} was not supplied")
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
            Self::Location { source } => Some(source),
            Self::Spans { source } => Some(source),
            Self::Lines { source, .. } => Some(source),
            Self::MissingSource { .. } => None,
        }
    }
}

impl From<cargo::Error> for Error {
    #[inline]
    fn from(source: cargo::Error) -> Self {
        Self::Location { source }
    }
}

impl From<spans::Error> for Error {
    #[inline]
    fn from(source: spans::Error) -> Self {
        Self::Spans { source }
    }
}

/// One recognized construct that changed without selecting a current
/// verification target.
#[expect(
    clippy::exhaustive_structs,
    reason = "a skipped construct is exactly its description and owned range"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// The stable source-index description.
    pub description: String,
    /// The construct's owned byte range.
    pub span: Range<usize>,
}

/// The explicit classification of one changed file's current side.
#[expect(
    clippy::exhaustive_enums,
    reason = "the classification set is closed by ARCHITECTURE Section 7.3: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No enabled target compiles the path, so it selects nothing.
    Unowned,
    /// The path exists only on the before side, so only the
    /// historical pass can say anything about it.
    Historical,
    /// Every changed range was explicitly ignorable: a gated test
    /// module, parser-confirmed trivia, or provably unchanged content.
    Ignorable,
    /// The changed ranges selected no function but touched recognized
    /// non-targeting constructs.
    Skipped {
        /// The parsed and lifted current file.
        index: FileIndex,
        /// The skipped constructs, in discovery order.
        constructs: Vec<Skipped>,
    },
    /// The changed ranges select these current functions, in
    /// discovery order, while retaining any non-targeting constructs
    /// touched by the same change.
    Selected {
        /// The parsed and lifted current file.
        index: FileIndex,
        /// The selected functions, in discovery order.
        functions: Vec<IndexedFunction>,
        /// The skipped constructs, in discovery order.
        skipped: Vec<Skipped>,
    },
}

impl Outcome {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Unowned => "unowned",
            Self::Historical => "historical",
            Self::Ignorable => "ignorable",
            Self::Skipped { .. } => "skipped",
            Self::Selected { .. } => "selected",
        }
    }
}

/// Classifies the current side of one normalized file change.
///
/// `source` is the after-side text of the path, or `None` when the
/// change has no after side.
///
/// # Errors
///
/// Returns a refusal when the path cannot be placed, the file does not
/// index, a hunk names lines the source does not have, the raw-to-projection
/// correspondence is corrupt, or a content-carrying Rust change attributes
/// no line range.
#[inline]
pub fn classify(
    change: &FileChange,
    index: &ModuleIndex,
    source: Option<&str>,
    configuration: &Configuration,
) -> Result<Outcome, Error> {
    let path = change.kind().key();
    if matches!(change.kind(), ChangeKind::Deleted(_)) {
        return Ok(Outcome::Historical);
    }
    let Some(location) = index.locate(path)? else {
        return Ok(Outcome::Unowned);
    };
    if change.hunks().is_empty() {
        return unchanged(change, path, source, location, configuration);
    }
    let text = source.ok_or_else(|| Error::MissingSource { file: path.clone() })?;
    let parsed = FileIndex::parse(text, path.clone(), location, configuration)?;
    classify_hunks(parsed, change.hunks(), text, path)
}

/// Classifies the changed ranges of one already parsed current file.
fn classify_hunks(
    parsed: FileIndex,
    hunks: &[Hunk],
    text: &str,
    path: &RepositoryPath,
) -> Result<Outcome, Error> {
    let lines = Lines::new(text);
    let mut selected: Vec<IndexedFunction> = Vec::new();
    let mut skipped: Vec<Skipped> = Vec::new();
    for hunk in hunks {
        let range = byte_range(&lines, hunk.after(), path)?;
        let (functions, constructs) = touched(&parsed, &range)?;
        for function in functions {
            if !selected
                .iter()
                .any(|chosen| chosen.id.key == function.id.key)
            {
                selected.push(function);
            }
        }
        for construct in constructs {
            if !skipped.contains(&construct) {
                skipped.push(construct);
            }
        }
    }
    if selected.is_empty() {
        if !skipped.is_empty() {
            return Ok(Outcome::Skipped {
                index: parsed,
                constructs: skipped,
            });
        }
        return Ok(Outcome::Ignorable);
    }
    Ok(Outcome::Selected {
        index: parsed,
        functions: selected,
        skipped,
    })
}

/// The outcome of a Rust change Git attributed no line range to.
///
/// An exact rename provably did not change content. Every other
/// current-side shape must carry valid Rust text before a zero-hunk
/// change can be ignored.
fn unchanged(
    change: &FileChange,
    path: &RepositoryPath,
    source: Option<&str>,
    location: Location,
    configuration: &Configuration,
) -> Result<Outcome, Error> {
    match change.kind() {
        ChangeKind::Renamed(rename) if rename.score().is_exact() => Ok(Outcome::Ignorable),
        ChangeKind::Added(_) | ChangeKind::Modified(_) | ChangeKind::Renamed(_) => {
            let text = source.ok_or_else(|| Error::MissingSource { file: path.clone() })?;
            FileIndex::parse(text, path.clone(), location, configuration)?;
            Ok(Outcome::Ignorable)
        }
        ChangeKind::Deleted(_) => Ok(Outcome::Historical),
    }
}

/// The functions and recognized non-targeting constructs one changed
/// byte range selects.
fn touched(
    parsed: &FileIndex,
    range: &Range<usize>,
) -> Result<(Vec<IndexedFunction>, Vec<Skipped>), Error> {
    let mut selected = Vec::new();
    let mut skipped = Vec::new();
    for entry in parsed.raw().entries() {
        match entry {
            Entry::Function(function) => {
                if selects_function(function, range) {
                    match parsed.projection(function)? {
                        FunctionProjection::Lifted(lifted) => match lifted.activity {
                            CfgActivity::Active => selected.push(lifted.clone()),
                            CfgActivity::Inactive { .. } | CfgActivity::Unsupported { .. } => {
                                skipped.push(Skipped {
                                    description: format!(
                                        "function {} is {}",
                                        lifted.id.key.qualified(),
                                        lifted.activity.describe()
                                    ),
                                    span: function.span.clone(),
                                });
                            }
                        },
                        FunctionProjection::Unsupported(unsupported) => {
                            skipped.push(Skipped {
                                description: unsupported.description.clone(),
                                span: unsupported.span.clone(),
                            });
                        }
                    }
                }
            }
            Entry::TestModule { .. } => {}
            Entry::ModuleIdentity { span, description }
            | Entry::ModuleLevel { span, description } => {
                if selects(span, range) {
                    skipped.push(Skipped {
                        description: description.clone(),
                        span: span.clone(),
                    });
                }
            }
            Entry::Macro { span } => {
                if selects(span, range) {
                    skipped.push(Skipped {
                        description: "macro definition or invocation".to_owned(),
                        span: span.clone(),
                    });
                }
            }
        }
    }
    Ok((selected, skipped))
}

/// The byte range one hunk side names.
///
/// An absent side is a pure deletion point attached after the reported
/// line, so it converts to the zero-width point at the start of the
/// following line; the intersection arithmetic then selects any span
/// it touches, which over-selects rather than under-selects.
///
/// # Errors
///
/// Returns an error when the side names lines the text does not have.
#[inline]
pub fn byte_range(
    lines: &Lines,
    side: LineSpan,
    file: &RepositoryPath,
) -> Result<Range<usize>, Error> {
    byte_range_with(lines, side, file, &mut |value| usize::try_from(value).ok())
}

/// Converts one hunk side with an injectable address-width boundary.
fn byte_range_with(
    lines: &Lines,
    side: LineSpan,
    file: &RepositoryPath,
    convert: &mut dyn FnMut(u32) -> Option<usize>,
) -> Result<Range<usize>, Error> {
    /// The number of lines a deletion point sits past its reported
    /// attachment line.
    const FOLLOWING: usize = 1;

    let unusable = |source| Error::Lines {
        file: file.clone(),
        source,
    };
    match side {
        LineSpan::Absent { after } => {
            let attachment = convert(after)
                .and_then(|line| line.checked_add(FOLLOWING))
                .ok_or_else(|| unusable(intersect::Error::OutOfBounds { line: 0 }))?;
            lines.byte_range(attachment, 0).map_err(unusable)
        }
        LineSpan::Present { start, count } => {
            let first = convert(start.get())
                .ok_or_else(|| unusable(intersect::Error::OutOfBounds { line: 0 }))?;
            let span = convert(count.get())
                .ok_or_else(|| unusable(intersect::Error::OutOfBounds { line: first }))?;
            lines.byte_range(first, span).map_err(unusable)
        }
    }
}

/// Whether one hunk names any line on the current side.
#[inline]
#[must_use]
pub const fn touches_current(hunk: Hunk) -> bool {
    matches!(hunk.after(), LineSpan::Present { .. })
}

#[cfg(test)]
/// Classification tests: the explicit outcome every changed shape
/// produces and the constructs that fail closed, grouped by contract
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
    use super::{Outcome, Skipped, classify};
    use crate::cargo::{ModuleIndex, SourceTarget};
    use crate::model::function::{CargoTarget, PackageName, TargetKind, TargetName};
    use crate::model::repository::RepositoryPath;
    use crate::model::selector::{ChangeKind, FileChange, Hunk, LineSpan};
    use crate::source::config::Configuration;
    use core::num::NonZeroU32;
    use core::ops::Range;
    use fixture_harness::source::Assembly;

    /// The library target every fixture file belongs to.
    pub(super) fn targets() -> ModuleIndex {
        let target = SourceTarget {
            target: CargoTarget {
                package: PackageName::parse("alpha").expect("the package must parse"),
                name: TargetName::parse("alpha").expect("the target must parse"),
                kind: TargetKind::Library,
            },
            root: path("src/lib.rs"),
        };
        let source = |file: &RepositoryPath| match file.to_string().as_str() {
            "src/lib.rs" => Some("mod model; mod old;".to_owned()),
            "src/model.rs" | "src/old.rs" => Some(String::new()),
            _ => None,
        };
        let configuration = configuration();
        let configured = |_package: &PackageName| Some(&configuration);
        ModuleIndex::from_sources(vec![target], &source, &source, &configured)
            .expect("the graph must resolve")
    }

    /// The evaluation set every test classifies under.
    pub(super) fn configuration() -> Configuration {
        Configuration::new(&["unix"], &[], &[]).expect("the configuration must build")
    }

    /// One canonical repository path.
    fn path(text: &str) -> RepositoryPath {
        RepositoryPath::parse(text).expect("the path must parse")
    }

    /// One hunk that changes `count` lines starting at `start` on both
    /// sides.
    pub(super) fn hunk(start: u32, count: u32) -> Hunk {
        let side = LineSpan::Present {
            start: NonZeroU32::new(start).expect("a hunk starts at a positive line"),
            count: NonZeroU32::new(count).expect("a hunk names at least one line"),
        };
        Hunk::new(side, side).expect("the hunk must build")
    }

    /// One modification of `src/model.rs` carrying the given hunks.
    pub(super) fn modified(hunks: Vec<Hunk>) -> FileChange {
        FileChange::new(ChangeKind::Modified(path("src/model.rs")), hunks)
            .expect("the change must build")
    }

    /// The one-based line the given snippet starts on inside the
    /// assembled text.
    fn line_of(text: &str, snippet: &str) -> u32 {
        let offset = text.find(snippet).expect("the snippet must appear");
        let before = text.get(..offset).expect("the prefix must slice");
        let counted = before
            .matches('\n')
            .count()
            .checked_add(1)
            .expect("the line count must not overflow");
        u32::try_from(counted).expect("the line must convert")
    }

    /// The exact byte range of one fixture snippet.
    pub(super) fn span_of(text: &str, snippet: &str) -> Range<usize> {
        let start = text.find(snippet).expect("the snippet must appear");
        let end = start
            .checked_add(snippet.len())
            .expect("the snippet end must not overflow");
        start..end
    }

    /// The classification of one change against the assembled source.
    fn outcome(change: &FileChange, assembly: &Assembly) -> Outcome {
        let text = assembly.text();
        classify(change, &targets(), Some(&text), &configuration())
            .expect("the change must classify")
    }

    /// The selected functions' qualified renderings.
    pub(super) fn selected(outcome: &Outcome) -> Vec<String> {
        match outcome {
            Outcome::Selected { functions, .. } => functions
                .iter()
                .map(|function| function.id.key.qualified())
                .collect(),
            Outcome::Unowned
            | Outcome::Historical
            | Outcome::Ignorable
            | Outcome::Skipped { .. } => Vec::new(),
        }
    }

    /// The skipped constructs carried by a skipped classification.
    pub(super) fn skipped(outcome: Outcome) -> Vec<Skipped> {
        match outcome {
            Outcome::Skipped { constructs, .. } => constructs,
            other @ (Outcome::Unowned
            | Outcome::Historical
            | Outcome::Ignorable
            | Outcome::Selected { .. }) => {
                assert_eq!(other.name(), "skipped");
                Vec::new()
            }
        }
    }

    /// The skipped constructs carried beside a selected classification.
    fn selected_skips(outcome: &Outcome) -> Vec<Skipped> {
        match outcome {
            Outcome::Selected { skipped, .. } => skipped.clone(),
            other @ (Outcome::Unowned
            | Outcome::Historical
            | Outcome::Ignorable
            | Outcome::Skipped { .. }) => {
                assert_eq!(other.name(), "selected");
                Vec::new()
            }
        }
    }

    /// Error taxonomy and invariant-boundary tests.
    mod boundary_contract {
        use super::super::{Error, byte_range_with, touches_current, unchanged};
        use super::{configuration, hunk, path, targets};
        use crate::cargo;
        use crate::discover::spans;
        use crate::failure::FailureClass;
        use crate::model::selector::{ChangeKind, FileChange, Hunk, LineSpan};
        use crate::source::index;
        use crate::source::intersect::{self, Lines};
        use core::error::Error as _;
        use core::num::NonZeroU32;

        #[test]
        fn error_variants_retain_their_classes_sources_and_renderings() {
            let errors = [
                Error::from(cargo::Error::DuplicateTarget {
                    target: "alpha".to_owned(),
                }),
                Error::from(spans::Error::Index {
                    file: path("src/model.rs"),
                    source: index::Error::Parse {
                        message: "broken".to_owned(),
                    },
                }),
                Error::Lines {
                    file: path("src/model.rs"),
                    source: intersect::Error::OutOfBounds { line: 99 },
                },
                Error::MissingSource {
                    file: path("src/model.rs"),
                },
            ];
            for (position, error) in errors.into_iter().enumerate() {
                assert_eq!(error.class(), FailureClass::Discovery);
                assert_eq!(error.source().is_some(), position < 3);
                assert!(!error.to_string().is_empty());
            }
        }

        #[test]
        fn converts_absent_and_present_hunk_sides() {
            let lines = Lines::new("one\ntwo\n");
            let file = path("src/model.rs");
            let mut convert = |value| usize::try_from(value).ok();
            let absent =
                byte_range_with(&lines, LineSpan::Absent { after: 0 }, &file, &mut convert)
                    .expect("an attachment point must convert");
            assert_eq!(absent, 0..0);
            let present = byte_range_with(
                &lines,
                LineSpan::Present {
                    start: NonZeroU32::MIN,
                    count: NonZeroU32::MIN,
                },
                &file,
                &mut convert,
            )
            .expect("a present line must convert");
            assert_eq!(present, 0..4);
        }

        #[test]
        fn refuses_each_address_conversion_failure() {
            let lines = Lines::new("one\n");
            let file = path("src/model.rs");
            let present = LineSpan::Present {
                start: NonZeroU32::MIN,
                count: NonZeroU32::MIN,
            };
            let mut never = |_value| None;
            byte_range_with(&lines, LineSpan::Absent { after: 0 }, &file, &mut never)
                .expect_err("an unaddressable attachment must refuse");
            byte_range_with(&lines, present, &file, &mut never)
                .expect_err("an unaddressable start must refuse");
            let mut calls: u8 = 0;
            let mut second_fails = |_value| {
                calls = calls.wrapping_add(1);
                (calls == 1).then_some(1)
            };
            byte_range_with(&lines, present, &file, &mut second_fails)
                .expect_err("an unaddressable count must refuse");
            let mut overflow = |_value| Some(usize::MAX);
            byte_range_with(&lines, LineSpan::Absent { after: 0 }, &file, &mut overflow)
                .expect_err("an overflowing attachment must refuse");
        }

        #[test]
        fn reports_whether_a_hunk_touches_current_source() {
            assert!(touches_current(hunk(1, 1)));
            let before = LineSpan::Present {
                start: NonZeroU32::MIN,
                count: NonZeroU32::MIN,
            };
            let deletion = Hunk::new(before, LineSpan::Absent { after: 0 })
                .expect("the deletion hunk must build");
            assert!(!touches_current(deletion));
        }

        #[test]
        fn unchanged_retains_the_historical_deletion_rule() {
            let file = path("src/model.rs");
            let location = targets()
                .locate(&file)
                .expect("the path must locate")
                .expect("the target must own the path");
            let change = FileChange::new(ChangeKind::Deleted(file.clone()), Vec::new())
                .expect("the deletion must build");
            let outcome = unchanged(&change, &file, None, location, &configuration())
                .expect("the deletion must remain historical");
            assert_eq!(outcome.name(), "historical");
        }
    }

    mod classify {
        use super::super::{Error, classify, classify_hunks};
        use super::{
            Assembly, Outcome, Skipped, configuration, hunk, line_of, modified, outcome, path,
            selected, selected_skips, skipped, span_of, targets,
        };
        use crate::discover::spans::FileIndex;
        use crate::model::selector::{
            ChangeKind, FileChange, Hunk, LineSpan, Rename, SimilarityScore,
        };
        use fixture_harness::source::{
            ALPHA_IMPL, CFG_CUSTOM_FUNCTION, CFG_WINDOWS_FUNCTION, FREE_FUNCTION, LINE_COMMENT,
            MACRO_DEFINITION, MODULE_ITEMS, TEST_MODULE, TYPE_ITEMS,
        };

        #[test]
        fn classification_refuses_a_broken_raw_to_lifted_correspondence() {
            let assembly = Assembly::new().with(FREE_FUNCTION);
            let text = assembly.text();
            let file = path("src/model.rs");
            let location = targets()
                .locate(&file)
                .expect("the path must locate")
                .expect("the target must own the path");
            let parsed = FileIndex::parse(&text, file.clone(), location, &configuration())
                .expect("the file must parse")
                .without_lifted_functions();
            let hunks = [hunk(line_of(&text, "    value * 2"), 1)];
            let error = classify_hunks(parsed, &hunks, &text, &file)
                .expect_err("a broken index correspondence must refuse");
            assert!(matches!(error, Error::Spans { .. }));
        }

        #[test]
        fn impl_header_changes_select_all_methods_without_widening_body_selection() {
            let source = "#[allow(dead_code)]\nimpl<'a> Convert<&'a Input> for Target {\n    fn first() -> u8 {\n        1\n    }\n    fn second() -> u8 {\n        2\n    }\n}\n";
            for (line, names) in [
                (1, vec!["first", "second"]),
                (2, vec!["first", "second"]),
                (4, vec!["first"]),
                (7, vec!["second"]),
            ] {
                let result = classify(
                    &modified(vec![hunk(line, 1)]),
                    &targets(),
                    Some(source),
                    &configuration(),
                )
                .expect("the impl change must classify");
                assert_eq!(
                    selected(&result),
                    names
                        .into_iter()
                        .map(|name| format!("model::<Convert<&'a Input> for Target>::{name}"))
                        .collect::<Vec<_>>()
                );
            }
        }

        #[test]
        fn deletion_at_an_impl_header_start_selects_its_methods_fail_safe() {
            let source = "impl Convert<&Input> for Target {\n    fn first() {}\n    fn second() {}\n}\nimpl Convert<Owned> for Target {\n    fn untouched() {}\n}\n";
            let deletion = Hunk::new(hunk(1, 1).before(), LineSpan::Absent { after: 0 })
                .expect("the removed preceding item leaves a boundary point");
            let result = classify(
                &modified(vec![deletion]),
                &targets(),
                Some(source),
                &configuration(),
            )
            .expect("the deletion boundary must classify");
            assert_eq!(
                selected(&result),
                [
                    "model::<Convert<&Input> for Target>::first",
                    "model::<Convert<&Input> for Target>::second"
                ]
            );
        }

        #[test]
        fn inner_impl_attributes_select_methods_without_selecting_an_adjacent_impl() {
            let source = "impl Convert<&Input> for Target {\n    #![allow(dead_code)]\n    fn first() {}\n    fn second() {}\n}\nimpl Convert<Owned> for Target {\n    fn untouched() {}\n}\n";
            let result = classify(
                &modified(vec![hunk(2, 1)]),
                &targets(),
                Some(source),
                &configuration(),
            )
            .expect("the inner attribute must classify");
            assert_eq!(
                selected(&result),
                [
                    "model::<Convert<&Input> for Target>::first",
                    "model::<Convert<&Input> for Target>::second"
                ]
            );
        }

        #[test]
        fn inactive_impl_header_changes_keep_explicit_method_skips() {
            let source = "#[cfg(windows)]\nimpl Convert<&Input> for Target {\n    fn first() {}\n    fn second() {}\n}\n";
            let result = classify(
                &modified(vec![hunk(1, 1)]),
                &targets(),
                Some(source),
                &configuration(),
            )
            .expect("the inactive header must classify");
            assert_eq!(
                skipped(result)
                    .iter()
                    .map(|skip| skip.description.as_str())
                    .collect::<Vec<_>>(),
                [
                    "function model::<Convert<&Input> for Target>::first is inactive",
                    "function model::<Convert<&Input> for Target>::second is inactive"
                ]
            );
        }

        #[test]
        fn selects_the_function_whose_body_changed() {
            let assembly = Assembly::new().with(FREE_FUNCTION).with(TEST_MODULE);
            let text = assembly.text();
            let line = line_of(&text, "    value * 2");
            let change = modified(vec![hunk(line, 1)]);
            let classification = outcome(&change, &assembly);
            assert_eq!(classification.name(), "selected");
            assert_eq!(selected(&classification), vec!["model::double"]);
        }

        #[test]
        fn selects_the_function_whose_attribute_changed() {
            let assembly = Assembly::new().with(FREE_FUNCTION);
            let text = assembly.text();
            let line = line_of(&text, "#[must_use]");
            let change = modified(vec![hunk(line, 1)]);
            assert_eq!(
                selected(&outcome(&change, &assembly)),
                vec!["model::double"]
            );
        }

        #[test]
        fn selects_the_function_whose_documentation_changed() {
            let assembly = Assembly::new().with(FREE_FUNCTION);
            let text = assembly.text();
            let line = line_of(&text, "/// Doubles the value.");
            let change = modified(vec![hunk(line, 1)]);
            assert_eq!(
                selected(&outcome(&change, &assembly)),
                vec!["model::double"]
            );
        }

        #[test]
        fn selects_every_function_one_hunk_spans() {
            let assembly = Assembly::new().with(TYPE_ITEMS).with(ALPHA_IMPL);
            let text = assembly.text();
            let first = line_of(&text, "    pub fn name(&self) -> &'static str {");
            let last = line_of(&text, "    fn helper(&self) -> u8 {");
            let span = last
                .checked_sub(first)
                .and_then(|difference| difference.checked_add(1))
                .expect("the snippets must be ordered");
            let change = modified(vec![hunk(first, span)]);
            assert_eq!(
                selected(&outcome(&change, &assembly)),
                vec![
                    "model::Alpha::name".to_owned(),
                    "model::Alpha::helper".to_owned()
                ]
            );
        }

        #[test]
        fn selects_one_function_touched_by_several_hunks() {
            let assembly = Assembly::new().with(FREE_FUNCTION);
            let text = assembly.text();
            let attribute = line_of(&text, "#[must_use]");
            let body = line_of(&text, "    value * 2");
            let change = modified(vec![hunk(attribute, 1), hunk(body, 1)]);
            assert_eq!(
                selected(&outcome(&change, &assembly)),
                vec!["model::double"]
            );
        }

        #[test]
        fn ignores_a_change_inside_a_gated_test_module() {
            let assembly = Assembly::new().with(FREE_FUNCTION).with(TEST_MODULE);
            let text = assembly.text();
            let line = line_of(&text, "        assert_eq!(super::double(2), 4);");
            let change = modified(vec![hunk(line, 1)]);
            assert_eq!(outcome(&change, &assembly).name(), "ignorable");
        }

        #[test]
        fn ignores_a_change_to_an_inert_comment() {
            let assembly = Assembly::new().with(LINE_COMMENT).with(FREE_FUNCTION);
            let text = assembly.text();
            let line = line_of(&text, LINE_COMMENT);
            let change = modified(vec![hunk(line, 1)]);
            assert_eq!(outcome(&change, &assembly).name(), "ignorable");
        }

        #[test]
        fn reports_a_path_no_target_compiles_as_unowned() {
            let change = FileChange::new(ChangeKind::Modified(path("docs/PLAN.md")), Vec::new())
                .expect("the change must build");
            let classification = classify(&change, &targets(), None, &configuration())
                .expect("a non-Rust path must classify");
            assert_eq!(classification, Outcome::Unowned);
            assert_eq!(classification.name(), "unowned");
        }

        #[test]
        fn reports_a_deletion_as_historical() {
            let change = FileChange::new(ChangeKind::Deleted(path("src/model.rs")), Vec::new())
                .expect("the change must build");
            let classification = classify(&change, &targets(), None, &configuration())
                .expect("a deletion must classify");
            assert_eq!(classification, Outcome::Historical);
            assert_eq!(classification.name(), "historical");
        }

        #[test]
        fn ignores_an_exact_rename_that_changed_no_content() {
            let rename = Rename::new(
                path("src/old.rs"),
                path("src/model.rs"),
                SimilarityScore::new(100).expect("the score must build"),
            )
            .expect("the rename must build");
            let change = FileChange::new(ChangeKind::Renamed(rename), Vec::new())
                .expect("the change must build");
            let classification = classify(&change, &targets(), None, &configuration())
                .expect("an exact rename must classify");
            assert_eq!(classification, Outcome::Ignorable);
        }

        #[test]
        fn ignores_a_valid_rust_modification_with_no_changed_range() {
            let assembly = Assembly::new().with(FREE_FUNCTION);
            let text = assembly.text();
            let change = modified(Vec::new());

            let classification = classify(&change, &targets(), Some(&text), &configuration())
                .expect("a valid mode-only Rust change must be admissible");

            assert_eq!(classification, Outcome::Ignorable);
        }

        #[test]
        fn refuses_invalid_rust_with_no_changed_range() {
            let change = modified(Vec::new());

            let error = classify(&change, &targets(), Some("pub fn {"), &configuration())
                .expect_err("invalid mode-only Rust source must fail closed");

            assert!(matches!(error, Error::Spans { .. }));
        }

        #[test]
        fn refuses_invalid_rust_with_a_changed_range() {
            let change = modified(vec![hunk(1, 1)]);
            let error = classify(&change, &targets(), Some("pub fn {"), &configuration())
                .expect_err("invalid changed Rust source must fail closed");
            assert!(matches!(error, Error::Spans { .. }));
        }

        #[test]
        fn retains_an_ambiguous_path_location_failure() {
            use crate::cargo::{ModuleIndex, SourceTarget};
            use crate::model::function::{CargoTarget, PackageName, TargetKind, TargetName};

            let target = |name: &str| SourceTarget {
                target: CargoTarget {
                    package: PackageName::parse("alpha").expect("the package must parse"),
                    name: TargetName::parse(name).expect("the target must parse"),
                    kind: TargetKind::Binary,
                },
                root: path("src/model.rs"),
            };
            let index = ModuleIndex::new(vec![target("first"), target("second")])
                .expect("distinct targets must index");
            let error = classify(&modified(Vec::new()), &index, None, &configuration())
                .expect_err("an ambiguous path must refuse");
            assert!(matches!(error, Error::Location { .. }));
        }

        #[test]
        fn refuses_a_zero_hunk_rust_change_whose_source_is_missing() {
            let change = modified(Vec::new());

            let error = classify(&change, &targets(), None, &configuration())
                .expect_err("missing Rust source must fail closed");

            assert!(
                error.to_string().contains("was not supplied"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn skips_a_change_to_a_module_level_item() {
            let assembly = Assembly::new().with(MODULE_ITEMS);
            let text = assembly.text();
            let line = line_of(&text, "pub const LIMIT: u8 = 8;");
            let change = modified(vec![hunk(line, 1)]);

            let classification = classify(&change, &targets(), Some(&text), &configuration())
                .expect("a module-level change must be admissible");

            assert_eq!(classification.name(), "skipped");
            let constructs = skipped(classification);
            assert_eq!(
                constructs,
                vec![Skipped {
                    description: "constant".to_owned(),
                    span: span_of(&text, "pub const LIMIT: u8 = 8;"),
                }]
            );
        }

        #[test]
        fn deduplicates_a_macro_touched_by_several_hunks() {
            let assembly = Assembly::new().with(MACRO_DEFINITION);
            let text = assembly.text();
            let change = modified(vec![
                hunk(line_of(&text, "        fn answer() -> u8 {"), 1),
                hunk(line_of(&text, "            42"), 1),
            ]);

            let classification = classify(&change, &targets(), Some(&text), &configuration())
                .expect("a macro change must be admissible");

            assert_eq!(
                skipped(classification),
                vec![Skipped {
                    description: "macro definition or invocation".to_owned(),
                    span: span_of(&text, MACRO_DEFINITION),
                }]
            );
        }

        #[test]
        fn ignores_an_untouched_macro_while_selecting_a_function() {
            let assembly = Assembly::new().with(MACRO_DEFINITION).with(FREE_FUNCTION);
            let text = assembly.text();
            let change = modified(vec![hunk(line_of(&text, "    value * 2"), 1)]);
            let classification = outcome(&change, &assembly);
            match classification {
                Outcome::Selected {
                    functions, skipped, ..
                } => {
                    assert_eq!(functions.len(), 1);
                    assert!(skipped.is_empty());
                }
                other @ (Outcome::Unowned
                | Outcome::Historical
                | Outcome::Ignorable
                | Outcome::Skipped { .. }) => assert_eq!(other.name(), "selected"),
            }
        }

        #[test]
        fn skips_a_change_to_a_macro_definition() {
            let assembly = Assembly::new().with(MACRO_DEFINITION);
            let text = assembly.text();
            let line = line_of(&text, "        fn answer() -> u8 {");
            let change = modified(vec![hunk(line, 1)]);

            let classification = classify(&change, &targets(), Some(&text), &configuration())
                .expect("a macro change must be admissible");

            let constructs = skipped(classification);
            assert_eq!(
                constructs,
                vec![Skipped {
                    description: "macro definition or invocation".to_owned(),
                    span: span_of(&text, MACRO_DEFINITION),
                }]
            );
        }

        #[test]
        fn skips_a_change_to_an_inactive_function() {
            let assembly = Assembly::new().with(CFG_WINDOWS_FUNCTION);
            let text = assembly.text();
            let line = line_of(&text, "fn when_windows() -> u8 {");
            let change = modified(vec![hunk(line, 1)]);

            let classification = classify(&change, &targets(), Some(&text), &configuration())
                .expect("an inactive function must be admissible");

            let constructs = skipped(classification);
            assert_eq!(
                constructs,
                vec![Skipped {
                    description: "function model::when_windows is inactive".to_owned(),
                    span: span_of(&text, CFG_WINDOWS_FUNCTION),
                }]
            );
        }

        #[test]
        fn skips_a_change_to_an_undecidable_function() {
            let assembly = Assembly::new().with(CFG_CUSTOM_FUNCTION);
            let text = assembly.text();
            let line = line_of(&text, "fn when_custom() -> u8 {");
            let change = modified(vec![hunk(line, 1)]);

            let classification = classify(&change, &targets(), Some(&text), &configuration())
                .expect("an undecidable function must be admissible");

            let constructs = skipped(classification);
            assert_eq!(
                constructs,
                vec![Skipped {
                    description: "function model::when_custom is of undecidable activity"
                        .to_owned(),
                    span: span_of(&text, CFG_CUSTOM_FUNCTION),
                }]
            );
        }

        #[test]
        fn skips_a_changed_raw_identifier_function() {
            let text = "pub fn r#type() {}\n";
            let change = modified(vec![hunk(1, 1)]);

            let classification = classify(&change, &targets(), Some(text), &configuration())
                .expect("a parser-confirmed raw identifier must be admissible");

            assert_eq!(
                skipped(classification),
                vec![Skipped {
                    description: "function model::r#type has an unsupported identity: src/model.rs names an unusable function name r#type: identifier is malformed: character '#' is not allowed in an identifier".to_owned(),
                    span: span_of(text, "pub fn r#type() {}"),
                }]
            );
        }

        #[test]
        fn selects_a_supported_sibling_beside_a_non_ascii_function() {
            let text = "pub fn caf\u{e9}() {}\npub fn run() {}\n";
            let change = modified(vec![hunk(1, 2)]);

            let classification = classify(&change, &targets(), Some(text), &configuration())
                .expect("one unsupported identity must not hide its supported sibling");

            assert_eq!(selected(&classification), vec!["model::run"]);
            assert_eq!(
                selected_skips(&classification),
                vec![Skipped {
                    description: "function model::caf\u{e9} has an unsupported identity: src/model.rs names an unusable function name caf\u{e9}: identifier is malformed: character '\u{e9}' is not allowed in an identifier".to_owned(),
                    span: span_of(text, "pub fn caf\u{e9}() {}"),
                }]
            );
        }

        #[test]
        fn skips_a_changed_inline_module_identity_token() {
            let text = "mod r#type\n{\n    pub fn run() {}\n}\n";
            let change = modified(vec![hunk(1, 1)]);

            let classification = classify(&change, &targets(), Some(text), &configuration())
                .expect("a parser-confirmed raw module identifier must be admissible");

            assert_eq!(
                skipped(classification),
                vec![Skipped {
                    description: "inline module r#type declaration".to_owned(),
                    span: span_of(text, "r#type"),
                }]
            );
        }

        #[test]
        fn refuses_a_hunk_naming_lines_the_source_does_not_have() {
            let assembly = Assembly::new().with(FREE_FUNCTION);
            let text = assembly.text();
            let change = modified(vec![hunk(999, 1)]);
            let error = classify(&change, &targets(), Some(&text), &configuration())
                .expect_err("an out-of-bounds hunk must fail closed");
            assert!(
                error.to_string().contains("outside the indexed text"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_a_change_whose_current_source_is_missing() {
            let assembly = Assembly::new().with(FREE_FUNCTION);
            let text = assembly.text();
            let line = line_of(&text, "    value * 2");
            let change = modified(vec![hunk(line, 1)]);
            let error = classify(&change, &targets(), None, &configuration())
                .expect_err("a missing current source must fail closed");
            assert!(
                error.to_string().contains("was not supplied"),
                "unexpected rendering: {error}"
            );
        }
    }
}

#[cfg(test)]
/// Generated classification contracts for selected, skipped, and refused source.
mod proptests {
    mod classify {
        use super::super::tests::{
            configuration, hunk, modified, selected, skipped, span_of, targets,
        };
        use super::super::{Error, Outcome, Skipped, classify, classify_hunks};
        use crate::discover::spans::{self, FileIndex};
        use crate::model::repository::RepositoryPath;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn generated_hunks_retain_only_touched_constructs(suffix in "[a-z]{1,8}") {
                enum Expected {
                    Selected,
                    Skipped { description: String, span_text: String },
                    Ignorable,
                }
                let inactive = format!("#[cfg(windows)] fn inactive_{suffix}() {{}}");
                let unknown = format!("#[cfg(custom)] fn unknown_{suffix}() {{}}");
                let constant = format!("const LIMIT_{suffix}: u8 = 1;");
                let macro_definition = format!("macro_rules! generated_{suffix} {{ () => {{}} }}");
                let cases = [
                    (format!("fn active_{suffix}() {{}}"), Expected::Selected),
                    (inactive.clone(), Expected::Skipped {
                        description: format!("function model::inactive_{suffix} is inactive"),
                        span_text: inactive,
                    }),
                    (unknown.clone(), Expected::Skipped {
                        description: format!("function model::unknown_{suffix} is of undecidable activity"),
                        span_text: unknown,
                    }),
                    (constant.clone(), Expected::Skipped {
                        description: "constant".to_owned(),
                        span_text: constant,
                    }),
                    (format!("mod nested_{suffix} {{}}"), Expected::Skipped {
                        description: format!("inline module nested_{suffix} declaration"),
                        span_text: format!("nested_{suffix}"),
                    }),
                    (macro_definition.clone(), Expected::Skipped {
                        description: "macro definition or invocation".to_owned(),
                        span_text: macro_definition,
                    }),
                    ("#[cfg(test)] mod tests { fn witness() {} }".to_owned(), Expected::Ignorable),
                    ("// inert trailing comment".to_owned(), Expected::Ignorable),
                ];
                let source = cases.iter().map(|(declaration, _)| declaration.as_str()).collect::<Vec<_>>().join("\n");
                for (line, (_, expected)) in (1..).zip(cases.iter()) {
                    let result = classify(&modified(vec![hunk(line, 1)]), &targets(), Some(&source), &configuration())
                        .map_err(|error| TestCaseError::fail(error.to_string()))?;
                    match expected {
                        Expected::Selected => {
                            prop_assert_eq!(selected(&result), vec![format!("model::active_{suffix}")]);
                            let Outcome::Selected { skipped, .. } = result else {
                                return Err(TestCaseError::fail("the active function must be selected"));
                            };
                            prop_assert!(skipped.is_empty());
                        }
                        Expected::Skipped { description, span_text } => {
                            prop_assert_eq!(skipped(result), vec![Skipped {
                                description: description.clone(),
                                span: span_of(&source, span_text),
                            }]);
                        }
                        Expected::Ignorable => prop_assert_eq!(result, Outcome::Ignorable),
                    }
                }
            }

            #[test]
            fn generated_projection_mismatches_refuse(suffix in "[a-z]{1,8}") {
                let declaration = format!("fn active_{suffix}() {{}}");
                let source = format!("{declaration}\n");
                let file = RepositoryPath::parse("src/model.rs").map_err(|error| TestCaseError::fail(error.to_string()))?;
                let location = targets().locate(&file).map_err(|error| TestCaseError::fail(error.to_string()))?
                    .ok_or_else(|| TestCaseError::fail("the target must own the generated file"))?;
                let parsed = FileIndex::parse(&source, file.clone(), location, &configuration())
                    .map_err(|error| TestCaseError::fail(error.to_string()))?.without_lifted_functions();
                let result = classify_hunks(parsed, &[hunk(1, 1)], &source, &file);
                prop_assert_eq!(result, Err(Error::Spans {
                    source: spans::Error::Correspondence {
                        file,
                        span: span_of(&source, &declaration),
                        raw_matches: 1,
                        projected_matches: 0,
                    },
                }));
            }

            #[test]
            fn generated_impl_headers_select_siblings_but_bodies_do_not(suffix in "[a-z]{1,8}") {
                let source = format!("impl<'life> Convert<&'life Input> for Target {{\n    fn first_{suffix}() -> u8 {{\n        1\n    }}\n    fn second_{suffix}() -> u8 {{\n        2\n    }}\n}}\n");
                for (line, names) in [(1, vec!["first", "second"]), (3, vec!["first"])] {
                    let result = classify(&modified(vec![hunk(line, 1)]), &targets(), Some(&source), &configuration())
                        .map_err(|error| TestCaseError::fail(error.to_string()))?;
                    let expected = names.into_iter().map(|name| format!("model::<Convert<&'life Input> for Target>::{name}_{suffix}")).collect::<Vec<_>>();
                    prop_assert_eq!(selected(&result), expected);
                }
            }

            #[test]
            fn skips_every_generated_non_ascii_function_name(suffix in "[a-z0-9_]{0,15}") {
                let name = format!("caf\u{e9}_{suffix}");
                let declaration = format!("pub fn {name}() {{}}");
                let source = format!("{declaration}\n");
                let change = modified(vec![hunk(1, 1)]);

                let classification = match classify(
                    &change,
                    &targets(),
                    Some(&source),
                    &configuration(),
                ) {
                    Ok(classification) => classification,
                    Err(error) => return Err(TestCaseError::fail(format!(
                        "a parser-confirmed non-ASCII identifier must be admissible: {error}",
                    ))),
                };

                prop_assert_eq!(
                    skipped(classification),
                    vec![Skipped {
                        description: format!(
                            "function model::{name} has an unsupported identity: src/model.rs names an unusable function name {name}: identifier is malformed: character '\u{e9}' is not allowed in an identifier"
                        ),
                        span: span_of(&source, &declaration),
                    }]
                );
            }
        }
    }
}
