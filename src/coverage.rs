//! The pinned LLVM coverage export (ARCHITECTURE Section 10.2).
//!
//! The export document carries its own type and version, and this
//! parser accepts exactly the one the Stage 0.5 spike proved:
//! `llvm.coverage.json.export` version 3.1.0. Anything else fails
//! closed, because a coverage verdict read from an unproven schema
//! would be a guess about which numbers mean what.
//!
//! The retained fields are the ones a verdict depends on — each file's
//! name, segments, and branch records, and each generated function's
//! identity, execution count, regions, branch records, and referenced
//! file names. The summaries the document also carries are deliberately
//! ignored: percentages and tallies never decide or describe a verdict
//! (IDEA Section 5.5), so reading them here would only invite their use.
//!
//! Function names are mangled, and one source function may appear
//! several times once monomorphized. This module retains that identity
//! as evidence but does not use it for source attribution.
//!
//! A branch record carries a taken count and a not-taken count, and
//! each zero side is one enforceable finding. Without the pinned
//! nightly the arrays are empty and every count reads zero, which is
//! indistinguishable from branch-free code — so this module records
//! what the document says and only attributes or judges it while
//! borrowing the capability minted after the exact Stage 0 probes.
//! That capability proves passage through the in-process policy; it
//! does not authenticate the provenance of a child-process export.

#![expect(
    clippy::implicit_return,
    reason = "the parser uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible parsing is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the export document from root to leaf records"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 10.2 names the per-file record; the parser keeps the documented spelling"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]
use crate::failure::FailureClass;
use crate::model::function::SourceRange;
use crate::model::repository::{AbsolutePath, PathSegment};
use crate::model::task::{
    BranchSide, CoverageClaim, CoverageDimension, Error as TaskError, Observation, SourceLocation,
    SourcePosition, TaskFailure, TerminalState, UncoveredItem, UncoveredItems,
};
use crate::plan::CoverageCapability;
use core::error;
use core::fmt;
use core::fmt::Write as _;
use core::num::{NonZeroU32, NonZeroUsize};
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::collections::{BTreeMap, BTreeSet};

/// The one accepted export document type.
pub const EXPORT_TYPE: &str = "llvm.coverage.json.export";

/// The one accepted export document version.
pub const EXPORT_VERSION: &str = "3.1.0";

/// One failure while reading a coverage export.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the coverage refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The document did not match the proven schema.
    Schema {
        /// The rendered deserialization failure.
        detail: String,
    },
    /// The document declared a type or version this build cannot read.
    UnsupportedSchema {
        /// The declared type.
        kind: String,
        /// The declared version.
        version: String,
    },
    /// A target's owned span does not address the source it was taken
    /// from.
    Span {
        /// The target's file.
        file: String,
        /// The span's first byte.
        start: u32,
        /// The span's last byte.
        end: u32,
    },
    /// A coverage record carried an invalid source location.
    Location {
        /// The record kind.
        record: &'static str,
        /// The rendered source-model refusal.
        detail: String,
    },
    /// An export or target path was not a canonical absolute path.
    Path {
        /// The record field that carried the path.
        record: &'static str,
        /// The path exactly as received.
        value: String,
        /// The rendered repository-model refusal.
        detail: String,
    },
    /// A function record referred outside its filename table.
    FileIndex {
        /// The record carrying the index.
        record: &'static str,
        /// The indexed field.
        field: &'static str,
        /// The refused raw index.
        index: u64,
        /// The filename table's length.
        filenames: usize,
    },
    /// A record carried a non-zero index in an unused index field.
    IndexSentinel {
        /// The record carrying the index.
        record: &'static str,
        /// The refused non-zero value.
        index: u64,
    },
    /// A record appeared in an array for another known LLVM kind.
    UnexpectedKind {
        /// The record array carrying the kind.
        record: &'static str,
        /// The refused known kind.
        kind: u64,
    },
    /// A record carried an LLVM kind outside the pinned enumeration.
    UnsupportedKind {
        /// The record carrying the kind.
        record: &'static str,
        /// The unproven kind.
        kind: u64,
    },
    /// No generated function has an exact code region in the target.
    NoGeneratedFunction {
        /// The exact target file.
        file: AbsolutePath,
        /// The exact target location.
        location: SourceLocation,
    },
    /// Summing generated-function execution counts overflowed.
    ExecutionCountOverflow,
    /// Summing one exact region's counts overflowed.
    RegionCountOverflow {
        /// The exact region whose union overflowed.
        location: SourceLocation,
    },
    /// Summing one exact branch side's counts overflowed.
    BranchCountOverflow {
        /// The exact branch condition whose union overflowed.
        location: SourceLocation,
        /// The branch side whose count overflowed.
        side: BranchSide,
    },
}

impl Error {
    /// The broad failure class this refusal belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        FailureClass::Tooling
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Schema { detail } => {
                write!(
                    f,
                    "the coverage export did not match the proven schema: {detail}"
                )
            }
            Self::UnsupportedSchema { kind, version } => write!(
                f,
                "the coverage export declares {kind} {version}; only {EXPORT_TYPE} \
                 {EXPORT_VERSION} is proven"
            ),
            Self::Span { file, start, end } => write!(
                f,
                "the owned span {start}..{end} does not address the current {file}"
            ),
            Self::Location { record, detail } => {
                write!(
                    f,
                    "a {record} record carries an invalid source location: {detail}"
                )
            }
            Self::Path {
                record,
                value,
                detail,
            } => write!(
                f,
                "the {record} path '{value}' is not a canonical absolute path: {detail}"
            ),
            Self::FileIndex {
                record,
                field,
                index,
                filenames,
            } => write!(
                f,
                "the {record} {field} {index} is outside its {filenames}-entry filename table"
            ),
            Self::IndexSentinel { record, index } => write!(
                f,
                "the {record} expanded_file_id must be zero without an expansion, not {index}"
            ),
            Self::UnexpectedKind { record, kind } => {
                write!(f, "the {record} array cannot carry known LLVM kind {kind}")
            }
            Self::UnsupportedKind { record, kind } => write!(
                f,
                "the {record} record carries unproven LLVM kind {kind}; the pinned enumeration ends at 6"
            ),
            Self::NoGeneratedFunction { file, location } => write!(
                f,
                "no generated function has a code region intersecting {file}:{location}"
            ),
            Self::ExecutionCountOverflow => {
                f.write_str("generated-function execution counts exceed u64::MAX")
            }
            Self::RegionCountOverflow { location } => {
                write!(
                    f,
                    "the source-level count for region {location} exceeds u64::MAX"
                )
            }
            Self::BranchCountOverflow { location, side } => write!(
                f,
                "the source-level count for branch {side} at {location} exceeds u64::MAX"
            ),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// One exact source region and the number of times it executed.
#[expect(
    clippy::exhaustive_structs,
    reason = "a region is exactly its location, count, indexes, and kind: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Region {
    /// The region's exact half-open source location.
    pub location: SourceLocation,
    /// The number of times the region executed.
    pub count: u64,
    /// The exact source file resolved through the generated
    /// function's filename table.
    pub file: AbsolutePath,
    /// The index of the region's source file in the generated
    /// function's file-name table. The raw identity is retained even
    /// when more than one index names the same path.
    pub file_id: u64,
    /// The index of the region's expanded source file.
    pub expanded_file_id: u64,
    /// The classified LLVM region kind.
    pub kind: RegionKind,
}

/// One LLVM function-region kind accepted from the pinned enumeration.
#[expect(
    clippy::exhaustive_enums,
    reason = "the pinned LLVM 22 enumeration closes the accepted region kinds"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RegionKind {
    /// Executable source code.
    Code,
    /// A macro or include expansion into another resolved file.
    Expansion {
        /// The expanded file resolved through the same filename table.
        file: AbsolutePath,
    },
    /// Source skipped by preprocessing or an equivalent mechanism.
    Skipped,
    /// A gap that participates only in LLVM line semantics.
    Gap,
}

impl RegionKind {
    /// The exact LLVM 22 numeric identity this typed kind retains.
    #[inline]
    #[must_use]
    pub const fn as_raw(&self) -> u64 {
        match self {
            Self::Code => 0,
            Self::Expansion { .. } => 1,
            Self::Skipped => 2,
            Self::Gap => 3,
        }
    }
}

/// One LLVM branch kind accepted from the pinned enumeration.
#[expect(
    clippy::exhaustive_enums,
    reason = "the pinned LLVM 22 enumeration closes the accepted branch kinds"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BranchKind {
    /// A leaf boolean expression with true and false counters.
    Branch,
    /// A branch extended with MC/DC identifiers.
    McdcBranch,
}

impl BranchKind {
    /// The exact LLVM 22 numeric identity this typed kind retains.
    #[inline]
    #[must_use]
    pub const fn as_raw(self) -> u64 {
        match self {
            Self::Branch => 4,
            Self::McdcBranch => 6,
        }
    }
}

impl Region {
    /// Whether the region never executed.
    #[inline]
    #[must_use]
    pub const fn is_uncovered(&self) -> bool {
        self.count == 0
    }
}

/// One exact branch condition and both of its side counts.
#[expect(
    clippy::exhaustive_structs,
    reason = "a branch is exactly its location, side counts, indexes, and kind: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Branch {
    /// The condition's exact half-open source location.
    pub location: SourceLocation,
    /// The taken side's execution count.
    pub taken: u64,
    /// The not-taken side's execution count.
    pub not_taken: u64,
    /// The exact source file attributed through the owning record.
    pub file: AbsolutePath,
    /// The index of the branch's source file in the generated
    /// function's file-name table. File-level records retain this as
    /// opaque evidence because their file object has no index table.
    pub file_id: u64,
    /// The index of the branch's expanded source file.
    pub expanded_file_id: u64,
    /// The classified LLVM branch kind.
    pub kind: BranchKind,
}

impl Branch {
    /// The number of this condition's two sides that never executed;
    /// each uncovered side is one enforceable finding.
    #[inline]
    #[must_use]
    pub const fn uncovered_sides(&self) -> u64 {
        match (self.taken == 0, self.not_taken == 0) {
            (true, true) => 2,
            (true, false) | (false, true) => 1,
            (false, false) => 0,
        }
    }
}

/// One generated function's coverage.
///
/// The mangled symbol name distinguishes generated instances but is
/// not source attribution: later stages still attribute through the
/// referenced file indexes and exact region spans.
#[expect(
    clippy::exhaustive_structs,
    reason = "the record is exactly what later verdict stages inspect: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedFunction {
    /// The generated function's mangled identity.
    pub name: String,
    /// The number of times the generated function executed.
    pub count: u64,
    /// The function's regions.
    pub regions: Vec<Region>,
    /// The function's branch conditions.
    pub branches: Vec<Branch>,
    /// The source files the function's regions reference.
    pub filenames: Vec<AbsolutePath>,
}

/// One instrumented source file's coverage.
#[expect(
    clippy::exhaustive_structs,
    reason = "the record is exactly what later verdict stages inspect: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCoverage {
    /// The absolute source path the tool recorded.
    pub filename: AbsolutePath,
    /// The file's branch conditions.
    pub branches: Vec<Branch>,
    /// The file's line-granular coverage segments.
    pub segments: Vec<Segment>,
}

/// One line-granular coverage segment.
#[expect(
    clippy::exhaustive_structs,
    reason = "a segment is exactly the six values in the pinned export record"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Segment {
    /// The segment's line.
    pub line: u64,
    /// The segment's column.
    pub column: u64,
    /// The segment's execution count.
    pub count: u64,
    /// Whether the segment carries an execution count.
    pub has_count: bool,
    /// Whether the segment enters a region.
    pub is_region_entry: bool,
    /// Whether the segment belongs to a gap region.
    pub is_gap_region: bool,
}

/// One parsed coverage export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Export {
    /// Every instrumented file, in document order.
    files: Vec<FileCoverage>,
    /// Every generated function, in document order.
    functions: Vec<GeneratedFunction>,
}

impl Export {
    /// Every instrumented file, in document order.
    #[inline]
    #[must_use]
    pub fn files(&self) -> &[FileCoverage] {
        &self.files
    }

    /// Every generated function, in document order.
    #[inline]
    #[must_use]
    pub fn functions(&self) -> &[GeneratedFunction] {
        &self.functions
    }
}

/// One raw export document.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExport {
    /// The export payloads.
    data: Vec<RawData>,
    /// The declared document type.
    #[serde(rename = "type")]
    kind: String,
    /// The declared document version.
    version: String,
    /// cargo-llvm-cov provenance, explicitly ignored because it does
    /// not contribute to an item verdict.
    #[serde(rename = "cargo_llvm_cov")]
    _cargo_llvm_cov: IgnoredAny,
}

/// One raw payload.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawData {
    /// Per-file coverage.
    files: Vec<RawFile>,
    /// Per-generated-function coverage.
    functions: Vec<RawFunction>,
    /// Payload summary tallies, explicitly ignored because percentage
    /// and aggregate values do not contribute to an item verdict.
    #[serde(rename = "totals")]
    _totals: IgnoredAny,
}

/// One raw file record.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    /// The file's branch records.
    branches: Vec<RawBranch>,
    /// MCDC records, explicitly ignored because MCDC is not one of
    /// the four enforced dimensions.
    #[serde(rename = "mcdc_records")]
    _mcdc_records: Vec<IgnoredAny>,
    /// Macro expansion records, explicitly ignored because source
    /// attribution consumes the indexes retained on regions.
    #[serde(rename = "expansions")]
    _expansions: Vec<IgnoredAny>,
    /// The absolute source path.
    filename: String,
    /// The file's line-granular coverage segments.
    segments: Vec<RawSegment>,
    /// Per-file summary tallies, explicitly ignored because aggregate
    /// values do not contribute to an item verdict.
    #[serde(rename = "summary")]
    _summary: IgnoredAny,
}

/// One raw function record.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFunction {
    /// The function's branch records.
    branches: Vec<RawBranch>,
    /// MCDC records, explicitly ignored because MCDC is not one of
    /// the four enforced dimensions.
    #[serde(rename = "mcdc_records")]
    _mcdc_records: Vec<IgnoredAny>,
    /// The function's execution count.
    count: u64,
    /// The referenced source file names.
    filenames: Vec<String>,
    /// The generated function's mangled identity.
    name: String,
    /// The function's region records.
    regions: Vec<RawRegion>,
}

/// One exact-width function-region record.
#[derive(Deserialize)]
struct RawRegion(u64, u64, u64, u64, u64, u64, u64, u64);

impl RawRegion {
    /// Resolves the primary file index without interpreting the other
    /// raw index or kind fields.
    #[inline]
    fn resolve(self, filenames: &[AbsolutePath]) -> Result<Region, Error> {
        let Self(
            line_start,
            column_start,
            line_end,
            column_end,
            count,
            file_id,
            expanded_file_id,
            raw_kind,
        ) = self;
        let file = file_at(filenames, file_id, "region", "file_id")?;
        let kind = region_kind(raw_kind, expanded_file_id, filenames)?;
        Ok(Region {
            location: source_location(line_start, column_start, line_end, column_end, "region")?,
            count,
            file,
            file_id,
            expanded_file_id,
            kind,
        })
    }
}

/// One exact-width branch record.
#[derive(Deserialize)]
struct RawBranch(u64, u64, u64, u64, u64, u64, u64, u64, u64);

impl RawBranch {
    /// Resolves a generated-function branch's primary file index.
    #[inline]
    fn resolve(self, filenames: &[AbsolutePath]) -> Result<Branch, Error> {
        let file = file_at(filenames, self.6, "branch", "file_id")?;
        self.with_file(file)
    }

    /// Attributes a file-level branch to its owning file while
    /// retaining its raw file index as opaque evidence.
    #[inline]
    fn in_file(self, file: &AbsolutePath) -> Result<Branch, Error> {
        self.with_file(file.clone())
    }

    /// Builds one branch after its owning path has been established.
    #[inline]
    fn with_file(self, file: AbsolutePath) -> Result<Branch, Error> {
        let Self(
            line_start,
            column_start,
            line_end,
            column_end,
            taken,
            not_taken,
            file_id,
            expanded_file_id,
            raw_kind,
        ) = self;
        let kind = branch_kind(raw_kind, expanded_file_id)?;
        Ok(Branch {
            location: source_location(line_start, column_start, line_end, column_end, "branch")?,
            taken,
            not_taken,
            file,
            file_id,
            expanded_file_id,
            kind,
        })
    }
}

/// One exact-width line segment record.
#[derive(Deserialize)]
struct RawSegment(u64, u64, u64, bool, bool, bool);

impl From<RawSegment> for Segment {
    #[inline]
    fn from(raw: RawSegment) -> Self {
        let RawSegment(line, column, count, has_count, is_region_entry, is_gap_region) = raw;
        Self {
            line,
            column,
            count,
            has_count,
            is_region_entry,
            is_gap_region,
        }
    }
}

/// Parses one coverage export produced by the pinned toolchain.
///
/// # Errors
///
/// Returns an error when the document does not deserialize, declares
/// an unproven type or version, or carries a record outside the exact
/// proven layout.
#[inline]
pub fn parse(json: &str) -> Result<Export, Error> {
    let raw: RawExport = serde_json::from_str(json).map_err(|source| Error::Schema {
        detail: source.to_string(),
    })?;
    if raw.kind != EXPORT_TYPE || raw.version != EXPORT_VERSION {
        return Err(Error::UnsupportedSchema {
            kind: raw.kind,
            version: raw.version,
        });
    }
    let mut files: Vec<FileCoverage> = Vec::new();
    let mut functions: Vec<GeneratedFunction> = Vec::new();
    for payload in raw.data {
        for file in payload.files {
            let filename = absolute_path(file.filename, "file filename")?;
            files.push(FileCoverage {
                branches: file
                    .branches
                    .into_iter()
                    .map(|branch| branch.in_file(&filename))
                    .collect::<Result<Vec<_>, _>>()?,
                filename,
                segments: file.segments.into_iter().map(Segment::from).collect(),
            });
        }
        for function in payload.functions {
            let filenames = function
                .filenames
                .into_iter()
                .map(|filename| absolute_path(filename, "function filename"))
                .collect::<Result<Vec<_>, _>>()?;
            functions.push(GeneratedFunction {
                name: function.name,
                count: function.count,
                regions: function
                    .regions
                    .into_iter()
                    .map(|region| region.resolve(&filenames))
                    .collect::<Result<Vec<_>, _>>()?,
                branches: function
                    .branches
                    .into_iter()
                    .map(|branch| branch.resolve(&filenames))
                    .collect::<Result<Vec<_>, _>>()?,
                filenames,
            });
        }
    }
    Ok(Export { files, functions })
}

/// Converts one external path into the shared lexical absolute-path carrier.
fn absolute_path(value: String, record: &'static str) -> Result<AbsolutePath, Error> {
    let mut segments = Vec::new();
    let normalized = value.strip_prefix('/').map(|relative| {
        for segment in relative.split('/') {
            if segment == ".." {
                if segments.pop().is_none() {
                    return value.clone();
                }
            } else if PathSegment::parse(segment).is_err() {
                return value.clone();
            } else {
                segments.push(segment);
            }
        }
        format!("/{}", segments.join("/"))
    });
    let path = normalized.as_deref().unwrap_or(&value);

    AbsolutePath::parse(path).map_err(|source| Error::Path {
        record,
        value,
        detail: source.to_string(),
    })
}

/// Resolves one LLVM primary file index without narrowing or truncation.
fn file_at(
    filenames: &[AbsolutePath],
    index: u64,
    record: &'static str,
    field: &'static str,
) -> Result<AbsolutePath, Error> {
    usize::try_from(index)
        .ok()
        .and_then(|offset| filenames.get(offset))
        .cloned()
        .ok_or(Error::FileIndex {
            record,
            field,
            index,
            filenames: filenames.len(),
        })
}

/// Classifies one function region through the pinned LLVM 22 kinds.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "test tables also call this isolated wire classifier"
    )
)]
fn region_kind(
    kind: u64,
    expanded_file_id: u64,
    filenames: &[AbsolutePath],
) -> Result<RegionKind, Error> {
    match kind {
        0 => {
            zero_expansion(expanded_file_id, "region")?;
            Ok(RegionKind::Code)
        }
        1 => Ok(RegionKind::Expansion {
            file: file_at(filenames, expanded_file_id, "region", "expanded_file_id")?,
        }),
        2 => {
            zero_expansion(expanded_file_id, "region")?;
            Ok(RegionKind::Skipped)
        }
        3 => {
            zero_expansion(expanded_file_id, "region")?;
            Ok(RegionKind::Gap)
        }
        4..=6 => Err(Error::UnexpectedKind {
            record: "region",
            kind,
        }),
        _ => Err(Error::UnsupportedKind {
            record: "region",
            kind,
        }),
    }
}

/// Classifies one branch through the pinned LLVM 22 kinds.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "test tables also call this isolated wire classifier"
    )
)]
fn branch_kind(kind: u64, expanded_file_id: u64) -> Result<BranchKind, Error> {
    zero_expansion(expanded_file_id, "branch")?;
    match kind {
        4 => Ok(BranchKind::Branch),
        6 => Ok(BranchKind::McdcBranch),
        0..=3 | 5 => Err(Error::UnexpectedKind {
            record: "branch",
            kind,
        }),
        _ => Err(Error::UnsupportedKind {
            record: "branch",
            kind,
        }),
    }
}

/// Validates LLVM's zero sentinel when no expansion file is named.
const fn zero_expansion(index: u64, record: &'static str) -> Result<(), Error> {
    if index == 0 {
        Ok(())
    } else {
        Err(Error::IndexSentinel { record, index })
    }
}

/// The exact half-open source location in one raw coverage record.
fn source_location(
    line_start: u64,
    column_start: u64,
    line_end: u64,
    column_end: u64,
    record: &'static str,
) -> Result<SourceLocation, Error> {
    let detail = |source: TaskError| Error::Location {
        record,
        detail: source.to_string(),
    };
    let start = SourcePosition::new(line_start, column_start).map_err(&detail)?;
    let end = SourcePosition::new(line_end, column_end).map_err(&detail)?;
    SourceLocation::new(start, end).map_err(detail)
}
#[cfg(test)]
/// Export tests: the schema gate, the retained records, and parity
/// with the ratified Stage 0.5 reference parser, grouped by contract
/// function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
#[expect(
    clippy::panic,
    reason = "let-else destructuring in tests refuses with a panic by design"
)]
mod tests {
    use crate::plan::CoveragePlan;

    /// The checked-in export captured on the pinned nightly with
    /// branch instrumentation.
    const BRANCH_NIGHTLY: &str =
        include_str!("../fixture-harness/fixtures/coverage/branch-nightly.json");

    /// The checked-in export captured on pinned stable without branch
    /// instrumentation.
    const NO_BRANCH_STABLE: &str =
        include_str!("../fixture-harness/fixtures/coverage/no-branch-stable.json");

    mod boundary_contract {
        use crate::coverage::{Branch, BranchKind, Error, Region, RegionKind};
        use crate::failure::FailureClass;
        use crate::model::repository::AbsolutePath;
        use crate::model::task::{BranchSide, SourceLocation, SourcePosition};

        fn location() -> SourceLocation {
            SourceLocation::new(
                SourcePosition::new(1, 1).expect("the start must build"),
                SourcePosition::new(1, 2).expect("the end must build"),
            )
            .expect("the location must build")
        }

        fn file() -> AbsolutePath {
            AbsolutePath::parse("/repo/src/lib.rs").expect("the file must parse")
        }

        #[test]
        fn errors_retain_their_class_and_rendering() {
            let location = location();
            let errors = [
                Error::Schema {
                    detail: "missing data".to_owned(),
                },
                Error::UnsupportedSchema {
                    kind: "invented.export".to_owned(),
                    version: "2.0.0".to_owned(),
                },
                Error::Span {
                    file: "/repo/src/lib.rs".to_owned(),
                    start: 4,
                    end: 8,
                },
                Error::Location {
                    record: "region",
                    detail: "the start follows the end".to_owned(),
                },
                Error::Path {
                    record: "function filename",
                    value: "src/lib.rs".to_owned(),
                    detail: "the path is relative".to_owned(),
                },
                Error::FileIndex {
                    record: "region",
                    field: "file_id",
                    index: 2,
                    filenames: 1,
                },
                Error::IndexSentinel {
                    record: "branch",
                    index: 1,
                },
                Error::UnexpectedKind {
                    record: "region",
                    kind: 4,
                },
                Error::UnsupportedKind {
                    record: "branch",
                    kind: 7,
                },
                Error::NoGeneratedFunction {
                    file: file(),
                    location,
                },
                Error::ExecutionCountOverflow,
                Error::RegionCountOverflow { location },
                Error::BranchCountOverflow {
                    location,
                    side: BranchSide::Taken,
                },
            ];

            for error in errors {
                assert_eq!(error.class(), FailureClass::Tooling);
                assert!(!error.to_string().is_empty());
            }
        }

        #[test]
        fn regions_and_branches_report_each_uncovered_shape() {
            let region = |count| Region {
                location: location(),
                count,
                file: file(),
                file_id: 0,
                expanded_file_id: 0,
                kind: RegionKind::Code,
            };
            assert!(region(0).is_uncovered());
            assert!(!region(1).is_uncovered());

            let branch = |taken, not_taken| Branch {
                location: location(),
                taken,
                not_taken,
                file: file(),
                file_id: 0,
                expanded_file_id: 0,
                kind: BranchKind::Branch,
            };
            assert_eq!(branch(0, 0).uncovered_sides(), 2);
            assert_eq!(branch(0, 1).uncovered_sides(), 1);
            assert_eq!(branch(1, 0).uncovered_sides(), 1);
            assert_eq!(branch(1, 1).uncovered_sides(), 0);
        }
    }

    /// A coverage plan minted through the exact production policy.
    fn coverage_plan() -> CoveragePlan {
        use crate::contracts::inventory::{SUPPORTED_RUNNER, parse as parse_inventory};
        use crate::contracts::map::map_all;
        use crate::model::repository::{ToolName, ToolProbe, ToolVersions, Version};
        use crate::model::task::JobLimit;
        use crate::plan::plan_coverage;
        use core::num::NonZeroUsize;

        let runner = Version::parse(SUPPORTED_RUNNER).expect("the runner version must parse");
        let inventory = parse_inventory(r#"{"test-count":0,"rust-suites":{}}"#, &runner)
            .expect("the empty inventory must parse");
        let contracts = map_all(&[], &[], &inventory).expect("the empty map must build");
        let versions = ToolVersions::from_probes(vec![
            ToolProbe::parse(ToolName::Cargo, "cargo 1.98.1 (797e8a9bc 2026-08-05)")
                .expect("the Cargo probe must parse"),
            ToolProbe::parse(
                ToolName::CargoBranchCoverage,
                "cargo 1.100.0-nightly (b2e9d5f9d 2026-09-02)",
            )
            .expect("the branch Cargo probe must parse"),
            ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                .expect("the compiler probe must parse"),
            ToolProbe::parse(
                ToolName::CargoNextest,
                "cargo-nextest 0.9.122 (14513ce84 2026-01-14)",
            )
            .expect("the runner probe must parse"),
            ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.7")
                .expect("the coverage-driver probe must parse"),
            ToolProbe::parse(
                ToolName::RustcBranchCoverage,
                "rustc 1.100.0-nightly (2e2b193f8 2026-09-02)",
            )
            .expect("the branch-compiler probe must parse"),
        ])
        .expect("the tool table must build");
        let jobs = JobLimit::new(NonZeroUsize::MIN).expect("one job must be valid");

        plan_coverage(&[], &contracts, &versions, jobs, false)
            .expect("the exact coverage plan must build")
    }

    mod display {
        use crate::coverage::Error;
        use crate::model::task::{BranchSide, SourceLocation, SourcePosition};

        #[test]
        fn renders_a_branch_count_overflow() {
            let location = SourceLocation::new(
                SourcePosition::new(4, 1).expect("the start must build"),
                SourcePosition::new(4, 9).expect("the end must build"),
            )
            .expect("the location must build");
            let error = Error::BranchCountOverflow {
                location,
                side: BranchSide::Taken,
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "the source-level count for branch taken at 4:1-4:9 exceeds u64::MAX"
            );
        }
    }

    mod parse {
        use super::{BRANCH_NIGHTLY, NO_BRANCH_STABLE};
        use crate::coverage::{Error, RegionKind, branch_kind, parse, region_kind};
        use crate::model::repository::AbsolutePath;

        /// One exact synthetic 3.1.0 document whose records carry
        /// distinct values in every wire position.
        const DISTINCT_RECORDS: &str = r#"{"data":[{"files":[{
            "branches":[[11,12,13,14,15,16,1,0,4]],"mcdc_records":[],
            "expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[[17,18,19,true,false,true]],"summary":{}}],
            "functions":[{"branches":[[21,22,23,24,25,26,1,0,4]],
            "mcdc_records":[],"count":31,
            "filenames":["/repo/src/a.rs","/repo/src/b.rs"],"name":"symbol",
            "regions":[[32,33,34,35,36,1,0,0]]}],"totals":{}}],
            "type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// One canonical fixture path.
        fn path(value: &str) -> AbsolutePath {
            AbsolutePath::parse(value).expect("the fixture path must parse")
        }

        #[test]
        fn reads_every_instrumented_file_and_generated_function() {
            let export = parse(BRANCH_NIGHTLY).expect("the export must parse");

            assert!(
                !export.files().is_empty() && !export.functions().is_empty(),
                "the capture instruments a workspace"
            );
        }

        #[test]
        fn keeps_the_branch_records_of_an_instrumented_capture() {
            let export = parse(BRANCH_NIGHTLY).expect("the export must parse");

            let recorded: usize = export.files().iter().map(|file| file.branches.len()).sum();

            assert!(recorded > 0, "the nightly capture carries branch records");
        }

        #[test]
        fn reports_no_branch_records_for_a_stable_capture() {
            let export = parse(NO_BRANCH_STABLE).expect("the export must parse");

            let recorded: usize = export.files().iter().map(|file| file.branches.len()).sum();

            assert_eq!(
                recorded, 0,
                "without the pinned nightly the arrays are empty, not branch-free"
            );
        }

        #[test]
        fn resolves_primary_indexes_without_losing_raw_identity() {
            let export = parse(DISTINCT_RECORDS).expect("the export must parse");
            let function = export.functions().first().expect("one function");
            let region = function.regions.first().expect("one region");
            let branch = function.branches.first().expect("one function branch");
            let file_branch = export
                .files()
                .first()
                .expect("one file")
                .branches
                .first()
                .expect("one file branch");

            assert_eq!((&region.file, region.file_id), (&path("/repo/src/b.rs"), 1));
            assert_eq!((&branch.file, branch.file_id), (&path("/repo/src/b.rs"), 1));
            assert_eq!(
                (&file_branch.file, file_branch.file_id),
                (&path("/repo/src/lib.rs"), 1),
                "the file-level ID remains opaque rather than resolved"
            );
            assert_eq!(
                (region.expanded_file_id, region.kind.as_raw()),
                (0, 0),
                "the typed kind preserves the raw numeric identity"
            );
        }

        #[test]
        fn refuses_each_out_of_table_primary_function_index() {
            let cases = [
                ("region", "[32,33,34,35,36,1,0,0]", "[32,33,34,35,36,2,0,0]"),
                (
                    "branch",
                    "[21,22,23,24,25,26,1,0,4]",
                    "[21,22,23,24,25,26,2,0,4]",
                ),
            ];

            for (record, accepted, refused) in cases {
                let document = DISTINCT_RECORDS.replace(accepted, refused);

                let error = parse(&document).expect_err("the invalid index must fail closed");

                assert_eq!(
                    error,
                    Error::FileIndex {
                        record,
                        field: "file_id",
                        index: 2,
                        filenames: 2,
                    }
                );
            }
        }

        #[test]
        fn resolves_an_expansion_through_the_same_filename_table() {
            let document =
                DISTINCT_RECORDS.replace("[32,33,34,35,36,1,0,0]", "[32,33,34,35,36,0,1,1]");

            let export = parse(&document).expect("the expansion must resolve");
            let region = export
                .functions()
                .first()
                .and_then(|function| function.regions.first())
                .expect("the fixture must carry one region");

            assert_eq!(region.expanded_file_id, 1);
            assert_eq!(region.kind.as_raw(), 1);
            assert_eq!(
                region.kind,
                RegionKind::Expansion {
                    file: path("/repo/src/b.rs")
                }
            );
        }

        #[test]
        fn classifies_only_the_pinned_per_array_kind_sets() {
            let filenames = [path("/repo/src/a.rs"), path("/repo/src/b.rs")];
            let regions = [0, 2, 3].map(|kind| {
                region_kind(kind, 0, &filenames)
                    .expect("the region kind must parse")
                    .as_raw()
            });
            let branches = [4, 6].map(|kind| {
                branch_kind(kind, 0)
                    .expect("the branch kind must parse")
                    .as_raw()
            });

            assert_eq!(regions, [0, 2, 3]);
            assert_eq!(branches, [4, 6]);
            assert!((4..=6).all(|kind| matches!(
                region_kind(kind, 0, &filenames),
                Err(Error::UnexpectedKind { record: "region", kind: observed }) if observed == kind
            )));
            assert!([0, 1, 2, 3, 5].into_iter().all(|kind| matches!(
                branch_kind(kind, 0),
                Err(Error::UnexpectedKind { record: "branch", kind: observed }) if observed == kind
            )));
            assert!(matches!(
                region_kind(7, 0, &filenames),
                Err(Error::UnsupportedKind { .. })
            ));
            assert!(matches!(
                branch_kind(7, 0),
                Err(Error::UnsupportedKind { .. })
            ));
            assert!(matches!(
                region_kind(0, 1, &filenames),
                Err(Error::IndexSentinel { .. })
            ));
            assert!(matches!(
                branch_kind(4, 1),
                Err(Error::IndexSentinel { .. })
            ));
            assert!(matches!(
                region_kind(2, 1, &filenames),
                Err(Error::IndexSentinel { .. })
            ));
            assert!(matches!(
                region_kind(3, 1, &filenames),
                Err(Error::IndexSentinel { .. })
            ));
        }

        #[test]
        fn refuses_invalid_file_level_branch_records() {
            let cases = [
                (
                    "[11,12,13,14,15,16,1,0,4]",
                    "[11,12,13,14,15,16,1,0,0]",
                    "known region kind",
                ),
                (
                    "[11,12,13,14,15,16,1,0,4]",
                    "[11,12,0,14,15,16,1,0,4]",
                    "invalid end position",
                ),
            ];

            for (accepted, refused, reason) in cases {
                let document = DISTINCT_RECORDS.replace(accepted, refused);

                let error = parse(&document).expect_err(reason);

                assert!(
                    matches!(error, Error::UnexpectedKind { .. } | Error::Location { .. }),
                    "unexpected refusal: {error:?}"
                );
            }
        }

        #[test]
        fn parses_an_invalid_expansion_index_as_a_typed_refusal() {
            let document =
                DISTINCT_RECORDS.replace("[32,33,34,35,36,1,0,0]", "[32,33,34,35,36,0,2,1]");

            assert!(matches!(
                parse(&document),
                Err(Error::FileIndex {
                    record: "region",
                    field: "expanded_file_id",
                    index: 2,
                    filenames: 2,
                })
            ));
        }

        #[test]
        fn refuses_an_unproven_schema_version() {
            let document = BRANCH_NIGHTLY.replace("\"version\":\"3.1.0\"", "\"version\":\"2.0.0\"");

            let error = parse(&document).expect_err("an unproven version must fail closed");

            assert!(
                error
                    .to_string()
                    .contains("only llvm.coverage.json.export 3.1.0 is proven"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_an_unproven_document_type() {
            let document = BRANCH_NIGHTLY.replace(
                "\"type\":\"llvm.coverage.json.export\"",
                "\"type\":\"invented.export\"",
            );

            let error = parse(&document).expect_err("an unproven type must fail closed");

            assert!(
                error.to_string().contains("invented.export"),
                "unexpected rendering: {error}"
            );
        }

        #[test]
        fn refuses_every_adjacent_record_width() {
            let cases = [
                ("[32,33,34,35,36,1,0,0]", "[32,33,34,35,36,1,0]"),
                ("[32,33,34,35,36,1,0,0]", "[32,33,34,35,36,1,0,0,9]"),
                ("[21,22,23,24,25,26,1,0,4]", "[21,22,23,24,25,26,1,0]"),
                ("[21,22,23,24,25,26,1,0,4]", "[21,22,23,24,25,26,1,0,4,9]"),
                ("[17,18,19,true,false,true]", "[17,18,19,true,false]"),
                (
                    "[17,18,19,true,false,true]",
                    "[17,18,19,true,false,true,false]",
                ),
            ];

            for (exact, inexact) in cases {
                let document = DISTINCT_RECORDS.replace(exact, inexact);

                let result = parse(&document);

                assert!(
                    matches!(result, Err(Error::Schema { .. })),
                    "the parser accepted {inexact}"
                );
            }
        }

        #[test]
        fn refuses_unknown_fields_at_every_object_boundary() {
            let cases = [
                (
                    "\"cargo_llvm_cov\":{}",
                    "\"cargo_llvm_cov\":{},\"unknown\":null",
                ),
                ("\"totals\":{}", "\"totals\":{},\"unknown\":null"),
                (
                    "\"segments\":[[17,18,19,true,false,true]],\"summary\":{}}",
                    "\"segments\":[[17,18,19,true,false,true]],\"summary\":{},\
                     \"unknown\":null}",
                ),
                (
                    "\"regions\":[[32,33,34,35,36,1,0,0]]}",
                    "\"regions\":[[32,33,34,35,36,1,0,0]],\"unknown\":null}",
                ),
            ];

            for (known, unknown) in cases {
                let document = DISTINCT_RECORDS.replace(known, unknown);

                let result = parse(&document);

                assert!(
                    matches!(result, Err(Error::Schema { .. })),
                    "the parser accepted {unknown}"
                );
            }
        }

        #[test]
        fn refuses_a_record_with_an_invalid_source_location() {
            let document =
                DISTINCT_RECORDS.replace("[32,33,34,35,36,1,0,0]", "[0,1,34,35,36,1,0,0]");

            let error = parse(&document).expect_err("an invalid location must fail closed");

            assert_eq!(
                error,
                Error::Location {
                    record: "region",
                    detail: "source position 0:1 is outside one through 4294967295".to_owned(),
                },
                "the refusal must retain the record and exact model error"
            );
        }

        #[test]
        fn refuses_every_unusable_source_path_at_its_boundary() {
            let cases = [
                (
                    "file filename",
                    "\"filename\":\"/repo/src/lib.rs\"",
                    "\"filename\":\"src/lib.rs\"",
                ),
                (
                    "function filename",
                    "\"filenames\":[\"/repo/src/a.rs\",\"/repo/src/b.rs\"]",
                    "\"filenames\":[\"../src/a.rs\",\"/repo/src/b.rs\"]",
                ),
                (
                    "function filename",
                    "\"filenames\":[\"/repo/src/a.rs\",\"/repo/src/b.rs\"]",
                    "\"filenames\":[\"/../src/a.rs\",\"/repo/src/b.rs\"]",
                ),
                (
                    "function filename",
                    "\"filenames\":[\"/repo/src/a.rs\",\"/repo/src/b.rs\"]",
                    "\"filenames\":[\"/repo/./../src/a.rs\",\"/repo/src/b.rs\"]",
                ),
            ];

            for (record, accepted, refused) in cases {
                let document = DISTINCT_RECORDS.replace(accepted, refused);

                let error = parse(&document).expect_err("an unusable path must fail closed");

                assert!(
                    matches!(error, Error::Path { record: observed, .. } if observed == record),
                    "the refusal lost its path boundary: {error:?}"
                );
            }
        }

        #[test]
        fn normalizes_lexical_parent_segments_in_every_filename_table() {
            let document = DISTINCT_RECORDS
                .replace(
                    "\"filename\":\"/repo/src/lib.rs\"",
                    "\"filename\":\"/repo/tests/../src/lib.rs\"",
                )
                .replace(
                    "\"filenames\":[\"/repo/src/a.rs\",\"/repo/src/b.rs\"]",
                    "\"filenames\":[\"/repo/tests/../src/a.rs\",\"/repo/src/b.rs\"]",
                );
            let expected_file = path("/repo/src/lib.rs");
            let expected_function = path("/repo/src/a.rs");

            let parsed = parse(&document);
            let observed = parsed.as_ref().map(|export| {
                (
                    export.files().first().map(|file| &file.filename),
                    export
                        .functions()
                        .first()
                        .and_then(|function| function.filenames.first()),
                )
            });
            let expected = Ok((Some(&expected_file), Some(&expected_function)));

            assert_eq!(observed, expected, "lexical parent segments must normalize");
        }
    }

    mod uncovered {
        use super::coverage_plan;
        use crate::coverage::{CoverageAnalysis, Error, TargetSpan, analyze, parse};
        use crate::model::function::SourceRange;
        use crate::model::repository::AbsolutePath;
        use crate::model::task::{
            BranchSide, CoverageDimension, Error as TaskError, SourceLocation, SourcePosition,
            UncoveredItem,
        };

        /// A synthetic export naming one file and one function whose
        /// second region never executed.
        const EXPORT: &str = r#"{"data":[{"files":[{
            "branches":[[6,1,6,9,0,0,0,0,4]],
            "mcdc_records":[],"expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[[3,1,2,true,true,false],[5,2,0,false,false,false],
            [6,1,0,true,true,false],[7,2,0,false,false,false]],"summary":{}}],
            "functions":[{"branches":[[4,1,4,9,0,0,0,0,4],
            [5,1,5,9,0,0,1,0,4],[20,1,20,9,0,0,0,0,4]],
            "mcdc_records":[],"count":2,"filenames":["/repo/src/lib.rs",
            "/repo/src/other.rs"],
            "name":"target","regions":[[3,1,5,2,2,0,0,0],[6,1,7,2,0,0,0,0]]}],
            "totals":{}}],"type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// Skipped and gap regions surround one covered code region.
        const NON_CODE: &str = r#"{"data":[{"files":[{"branches":[],
            "mcdc_records":[],"expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[[1,1,1,true,true,false],[2,1,0,false,true,false],
            [3,1,0,true,true,true]],"summary":{}}],"functions":[{"branches":[],
            "mcdc_records":[],"count":1,"filenames":["/repo/src/lib.rs"],
            "name":"target","regions":[[1,1,1,2,1,0,0,0],
            [2,1,2,2,0,0,0,2],[3,1,3,2,0,0,0,3]]}],"totals":{}}],
            "type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// A positive same-line function sits outside the zero target.
        const DISJOINT: &str = r#"{"data":[{"files":[{"branches":[],
            "mcdc_records":[],"expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[[1,1,0,true,true,false],[1,3,0,false,false,false],
            [1,5,9,true,true,false],[1,7,0,false,false,false]],"summary":{}}],
            "functions":[{"branches":[],"mcdc_records":[],"count":0,
            "filenames":["/repo/src/lib.rs"],"name":"target",
            "regions":[[1,1,1,3,0,0,0,0]]},{"branches":[],"mcdc_records":[],
            "count":9,"filenames":["/repo/src/lib.rs"],"name":"other",
            "regions":[[1,5,1,7,9,0,0,0]]}],"totals":{}}],
            "type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// Generated instances cover complementary branch sides.
        const BRANCH_UNION: &str = r#"{"data":[{"files":[{"branches":[],
            "mcdc_records":[],"expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[[3,1,1,true,true,false],[7,2,0,false,false,false]],
            "summary":{}}],"functions":[{"branches":[[4,1,4,9,0,1,0,0,4],
            [5,1,5,9,0,0,0,0,6]],"mcdc_records":[],"count":1,
            "filenames":["/repo/src/lib.rs"],"name":"target.i32",
            "regions":[[3,1,7,2,1,0,0,0]]},{"branches":[[4,1,4,9,1,0,0,0,4],
            [5,1,5,9,0,2,0,0,6]],"mcdc_records":[],"count":1,
            "filenames":["/repo/src/lib.rs"],"name":"target.u32",
            "regions":[[3,1,7,2,1,0,0,0]]}],"totals":{}}],
            "type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// One code window whose only line segment is a counted gap.
        const COUNTED_GAP: &str = r#"{"data":[{"files":[{"branches":[],
            "mcdc_records":[],"expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[[1,1,0,true,true,true]],"summary":{}}],"functions":[{
            "branches":[],"mcdc_records":[],"count":1,
            "filenames":["/repo/src/lib.rs"],"name":"target",
            "regions":[[1,1,1,5,1,0,0,0]]}],"totals":{}}],
            "type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// Two same-line code windows whose segments both executed.
        const SAME_LINE_WINDOWS: &str = r#"{"data":[{"files":[{"branches":[],
            "mcdc_records":[],"expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[[1,1,1,true,true,false],[1,3,2,true,true,false]],
            "summary":{}}],"functions":[{"branches":[],"mcdc_records":[],
            "count":1,"filenames":["/repo/src/lib.rs"],"name":"target",
            "regions":[[1,1,1,3,1,0,0,0],[1,3,1,5,2,0,0,0]]}],
            "totals":{}}],"type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// A source whose target span covers lines three through
        /// seven.
        const SOURCE: &str = "one
two
three
four
five
six
seven
eight
";

        /// The target span covering lines three through seven.
        fn target() -> TargetSpan {
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let span = SourceRange::new(9, 22).expect("the span must build");
            TargetSpan::of(file, SOURCE, span).expect("the span must convert")
        }

        /// Analyzes one exact source span against a synthetic export.
        fn analysis(document: &str, source: &str, span: SourceRange) -> CoverageAnalysis {
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let target = TargetSpan::of(file, source, span).expect("the target must build");
            let export = parse(document).expect("the export must parse");
            let plan = coverage_plan();
            analyze(plan.capability(), &export, &target).expect("the target must map")
        }

        /// One exact fixture location.
        fn location(start: (u64, u64), end: (u64, u64)) -> SourceLocation {
            SourceLocation::new(
                SourcePosition::new(start.0, start.1).expect("the fixture start must build"),
                SourcePosition::new(end.0, end.1).expect("the fixture end must build"),
            )
            .expect("the fixture location must build")
        }

        #[test]
        fn converts_an_owned_byte_span_into_its_exact_location() {
            let span = target();

            assert_eq!(
                (span.first_line, span.last_line, span.location),
                (3, 7, location((3, 2), (7, 4))),
                "the location must retain both exact byte-derived positions"
            );
        }

        #[test]
        fn converts_a_complete_multibyte_character_without_splitting_it() {
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let span = SourceRange::new(0, 2).expect("the UTF-8 span must build");

            let target = TargetSpan::of(file, "\u{e9}", span).expect("the span must convert");

            assert_eq!(
                (target.first_line, target.last_line, target.location),
                (1, 1, location((1, 1), (1, 3)))
            );
        }

        #[test]
        fn refuses_spans_outside_or_between_source_characters() {
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let cases = [
                SourceRange::new(1, 1).expect("the interior span must build"),
                SourceRange::new(0, 1).expect("the split span must build"),
                SourceRange::new(2, 1).expect("the outside span must build"),
                SourceRange::new(3, 1).expect("the distant span must build"),
            ];

            for span in cases {
                assert!(
                    matches!(
                        TargetSpan::of(file.clone(), "\u{e9}", span),
                        Err(Error::Span { .. })
                    ),
                    "the invalid span {span} must fail closed"
                );
            }
        }

        #[test]
        fn maps_an_invalid_derived_location_to_the_owned_span() {
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let span = SourceRange::new(0, 1).expect("the span must build");
            let refuse = |start, end| Err(TaskError::InvalidSourceLocation { start, end });

            let error = TargetSpan::of_with(file, "a", span, refuse)
                .expect_err("an invalid derived location must fail closed");

            assert_eq!(
                error,
                Error::Span {
                    file: "/repo/src/lib.rs".to_owned(),
                    start: 0,
                    end: 1,
                }
            );
        }

        #[test]
        fn renders_every_coverage_identity() {
            let dimensions = [
                CoverageDimension::Function,
                CoverageDimension::Line,
                CoverageDimension::Region,
                CoverageDimension::Branch {
                    side: BranchSide::Taken,
                },
            ];

            assert_eq!(
                dimensions.map(|dimension| dimension.to_string()),
                ["function", "line", "region", "branch taken"]
            );
            assert_eq!(
                UncoveredItem {
                    dimension: CoverageDimension::Region,
                    location: location((7, 1), (7, 2)),
                }
                .to_string(),
                "7:1-7:2 uncovered region count=0"
            );
        }

        mod covers {
            use super::target;

            #[test]
            fn includes_a_range_sharing_its_first_line() {
                let covered = target().covers(3, 3);

                assert!(covered, "the target must include its first line");
            }

            #[test]
            fn excludes_a_range_ending_before_it() {
                let covered = target().covers(1, 2);

                assert!(!covered, "the target must exclude an earlier range");
            }

            #[test]
            fn excludes_a_range_starting_after_it() {
                let covered = target().covers(8, 9);

                assert!(!covered, "the target must exclude a later range");
            }
        }

        #[test]
        fn reports_each_uncovered_segment_line_and_region() {
            let export = parse(EXPORT).expect("the export must parse");
            let plan = coverage_plan();

            let analysis =
                analyze(plan.capability(), &export, &target()).expect("the target must map");

            let observed: Vec<(CoverageDimension, SourceLocation)> = analysis
                .findings()
                .iter()
                .filter(|item| {
                    matches!(
                        item.dimension,
                        CoverageDimension::Line | CoverageDimension::Region
                    )
                })
                .map(|item| (item.dimension, item.location))
                .collect();
            assert_eq!(
                observed,
                vec![
                    (CoverageDimension::Line, location((6, 1), (7, 1))),
                    (CoverageDimension::Line, location((7, 1), (7, 2))),
                    (CoverageDimension::Region, location((6, 1), (7, 2))),
                ],
                "line findings must follow LLVM segments inside the exact code window"
            );
        }

        #[test]
        fn a_covered_segment_covers_a_line_with_a_zero_region() {
            let covered = EXPORT.replace("[6,1,0,true,true,false]", "[6,1,1,true,true,false]");
            let analysis = analysis(
                &covered,
                SOURCE,
                SourceRange::new(9, 22).expect("the span must build"),
            );

            assert!(
                analysis
                    .findings()
                    .iter()
                    .all(|item| item.dimension != CoverageDimension::Line),
                "a positive LLVM line count must win: {:?}",
                analysis.findings()
            );
        }

        #[test]
        fn excludes_skipped_and_gap_regions_from_owned_lines() {
            let analysis = analysis(
                NON_CODE,
                "a\nb\nc",
                SourceRange::new(0, 5).expect("the span must build"),
            );

            assert!(analysis.findings().is_empty(), "findings: {analysis:?}");
        }

        #[test]
        fn a_disjoint_same_line_function_cannot_mask_target_zero() {
            let analysis = analysis(
                DISJOINT,
                "ab  cd",
                SourceRange::new(0, 2).expect("the span must build"),
            );

            let lines: Vec<UncoveredItem> = analysis
                .findings()
                .iter()
                .filter(|item| item.dimension == CoverageDimension::Line)
                .copied()
                .collect();
            assert_eq!(
                lines,
                vec![UncoveredItem {
                    dimension: CoverageDimension::Line,
                    location: location((1, 1), (1, 3)),
                }]
            );
        }

        #[test]
        fn maps_a_counted_gap_without_treating_it_as_a_counted_region() {
            let export = parse(COUNTED_GAP).expect("the export must parse");
            let plan = coverage_plan();
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let span = SourceRange::new(0, 4).expect("the span must build");
            let target = TargetSpan::of(file, "abcd", span).expect("the target must build");
            let expected = [UncoveredItem {
                dimension: CoverageDimension::Line,
                location: location((1, 1), (1, 5)),
            }];

            let analysis =
                analyze(plan.capability(), &export, &target).expect("the target must map");

            assert_eq!(analysis.findings(), expected);
        }

        #[test]
        fn excludes_a_skipped_region_entry_from_the_line_map() {
            let skipped = COUNTED_GAP.replace("[1,1,0,true,true,true]", "[1,1,0,false,true,false]");

            let analysis = analysis(
                &skipped,
                "abcd",
                SourceRange::new(0, 4).expect("the span must build"),
            );

            assert!(analysis.findings().is_empty(), "findings: {analysis:?}");
        }

        #[test]
        fn stops_collecting_segments_at_the_end_of_each_line() {
            let next_line = COUNTED_GAP
                .replace(
                    "[1,1,0,true,true,true]",
                    "[1,1,0,true,true,true],[2,1,7,true,true,false]",
                )
                .replace("[1,1,1,5,1,0,0,0]", "[1,1,2,2,1,0,0,0]");

            let analysis = analysis(
                &next_line,
                "abcd\ne",
                SourceRange::new(0, 6).expect("the span must build"),
            );
            let lines: Vec<UncoveredItem> = analysis
                .findings()
                .iter()
                .filter(|item| item.dimension == CoverageDimension::Line)
                .copied()
                .collect();

            assert_eq!(
                lines,
                [UncoveredItem {
                    dimension: CoverageDimension::Line,
                    location: location((1, 1), (2, 1)),
                }]
            );
        }

        #[test]
        fn uses_the_maximum_count_across_same_line_code_windows() {
            let export = parse(SAME_LINE_WINDOWS).expect("the export must parse");
            let plan = coverage_plan();
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let span = SourceRange::new(0, 4).expect("the span must build");
            let target = TargetSpan::of(file, "abcd", span).expect("the target must build");

            let analysis =
                analyze(plan.capability(), &export, &target).expect("the target must map");

            assert_eq!(analysis.findings(), []);
        }

        #[test]
        fn refuses_an_invalid_segment_position() {
            let document = COUNTED_GAP.replace("[1,1,0,true,true,true]", "[0,1,0,true,true,true]");
            let export = parse(&document).expect("the export must parse");
            let plan = coverage_plan();
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let span = SourceRange::new(0, 4).expect("the span must build");
            let target = TargetSpan::of(file, "abcd", span).expect("the target must build");

            let error = analyze(plan.capability(), &export, &target)
                .expect_err("an invalid segment position must fail closed");
            let expected = Error::Location {
                record: "segment",
                detail: "source position 0:1 is outside one through 4294967295".to_owned(),
            };

            assert_eq!(error, expected);
        }

        #[test]
        fn reports_each_uncovered_branch_side_inside_the_span() {
            let export = parse(EXPORT).expect("the export must parse");
            let plan = coverage_plan();

            let analysis =
                analyze(plan.capability(), &export, &target()).expect("the target must map");

            let branches: Vec<(SourceLocation, BranchSide)> = analysis
                .findings()
                .iter()
                .filter_map(|item| match item.dimension {
                    CoverageDimension::Branch { side } => Some((item.location, side)),
                    CoverageDimension::Function
                    | CoverageDimension::Line
                    | CoverageDimension::Region => None,
                })
                .collect();
            assert_eq!(
                branches,
                vec![
                    (location((4, 1), (4, 9)), BranchSide::Taken),
                    (location((4, 1), (4, 9)), BranchSide::NotTaken),
                ],
                "the branch outside the span is not ours"
            );
        }

        #[test]
        fn unions_each_branch_side_across_generated_functions() {
            let analysis = analysis(
                BRANCH_UNION,
                SOURCE,
                SourceRange::new(9, 22).expect("the span must build"),
            );

            let branches: Vec<(SourceLocation, BranchSide)> = analysis
                .findings()
                .iter()
                .filter_map(|item| match item.dimension {
                    CoverageDimension::Branch { side } => Some((item.location, side)),
                    CoverageDimension::Function
                    | CoverageDimension::Line
                    | CoverageDimension::Region => None,
                })
                .collect();
            assert_eq!(
                branches,
                vec![(location((5, 1), (5, 9)), BranchSide::Taken)]
            );
        }

        #[test]
        fn refuses_branch_side_count_overflow() {
            let document = BRANCH_UNION.replace(
                "[4,1,4,9,0,1,0,0,4]",
                "[4,1,4,9,18446744073709551615,1,0,0,4]",
            );
            let export = parse(&document).expect("the export must parse");
            let plan = coverage_plan();

            assert_eq!(
                analyze(plan.capability(), &export, &target()),
                Err(Error::BranchCountOverflow {
                    location: location((4, 1), (4, 9)),
                    side: BranchSide::Taken,
                })
            );
        }

        #[test]
        fn refuses_not_taken_branch_side_count_overflow() {
            let document = BRANCH_UNION.replace(
                "[5,1,5,9,0,0,0,0,6]",
                "[5,1,5,9,0,18446744073709551615,0,0,6]",
            );
            let export = parse(&document).expect("the export must parse");
            let plan = coverage_plan();

            assert_eq!(
                analyze(plan.capability(), &export, &target()),
                Err(Error::BranchCountOverflow {
                    location: location((5, 1), (5, 9)),
                    side: BranchSide::NotTaken,
                })
            );
        }

        #[test]
        fn ignores_coverage_outside_the_targets_own_span() {
            let export = parse(EXPORT).expect("the export must parse");
            let plan = coverage_plan();
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let narrow = TargetSpan::of(
                file,
                SOURCE,
                SourceRange::new(9, 5).expect("the span must build"),
            )
            .expect("the span must convert");

            let analysis =
                analyze(plan.capability(), &export, &narrow).expect("the target must map");

            assert!(
                analysis
                    .findings()
                    .iter()
                    .all(|item| item.location.start().line().get() == 4),
                "only the target's own lines are findings: {:?}",
                analysis.findings()
            );
        }

        #[test]
        fn refuses_a_file_the_export_does_not_name() {
            let export = parse(EXPORT).expect("the export must parse");
            let plan = coverage_plan();
            let file = AbsolutePath::parse("/repo/src/other.rs").expect("the path must parse");
            let elsewhere = TargetSpan::of(
                file,
                SOURCE,
                SourceRange::new(9, 22).expect("the span must build"),
            )
            .expect("the span must convert");

            let error = analyze(plan.capability(), &export, &elsewhere)
                .expect_err("another file must not map");

            assert!(matches!(error, Error::NoGeneratedFunction { .. }));
        }

        #[test]
        fn never_aliases_the_same_suffix_under_another_root() {
            let export = parse(EXPORT).expect("the export must parse");
            let plan = coverage_plan();
            let file = AbsolutePath::parse("/other/src/lib.rs").expect("the path must parse");
            let elsewhere = TargetSpan::of(
                file,
                SOURCE,
                SourceRange::new(9, 22).expect("the span must build"),
            )
            .expect("the span must convert");

            let error = analyze(plan.capability(), &export, &elsewhere)
                .expect_err("another root must not map");

            assert!(matches!(error, Error::NoGeneratedFunction { .. }));
        }
    }

    mod judge {
        use super::coverage_plan;
        use crate::coverage::{CoverageAnalysis, TargetSpan, analyze, claim, judge, parse, report};
        use crate::model::function::SourceRange;
        use crate::model::repository::AbsolutePath;
        use crate::model::task::{Observation, TaskFailure, TerminalState, UncoveredItems};

        /// A fully covered function whose export carries no branch records.
        const BRANCH_FREE: &str = r#"{"data":[{"files":[{"branches":[],
            "mcdc_records":[],"expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[[1,1,1,true,true,false]],"summary":{}}],
            "functions":[{"branches":[],
            "mcdc_records":[],"count":1,"filenames":["/repo/src/lib.rs"],
            "name":"target","regions":[[1,1,1,2,1,0,0,0]]}],"totals":{}}],
            "type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// Analyzes one exact single-byte target under proven policy.
        fn analysis(document: &str) -> CoverageAnalysis {
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let target = TargetSpan::of(
                file,
                "x",
                SourceRange::new(0, 1).expect("the span must build"),
            )
            .expect("the target must build");
            let export = parse(document).expect("the export must parse");
            let plan = coverage_plan();
            analyze(plan.capability(), &export, &target).expect("the target must map")
        }

        #[test]
        fn passes_a_branch_free_export_after_exact_policy() {
            let plan = coverage_plan();
            let analysis = analysis(BRANCH_FREE);

            let state = judge(plan.capability(), &analysis, Observation::blank());

            assert!(
                matches!(state, TerminalState::Passed { .. }),
                "unexpected state: {state:?}"
            );
        }

        #[test]
        fn fails_with_every_attributed_item() {
            let document = BRANCH_FREE
                .replace("[1,1,1,2,1,0,0,0]", "[1,1,1,2,0,0,0,0]")
                .replace("[1,1,1,true,true,false]", "[1,1,0,true,true,false]");
            let analysis = analysis(&document);
            let plan = coverage_plan();

            let state = judge(plan.capability(), &analysis, Observation::blank());

            let TerminalState::Failed { failure, .. } = state else {
                panic!("an uncovered item must fail the task");
            };
            let (first, rest) = analysis.findings().split_first().expect("findings");
            assert_eq!(
                failure,
                TaskFailure::UncoveredItems {
                    findings: UncoveredItems::new(*first, rest.to_vec())
                }
            );
        }

        #[test]
        fn derives_the_same_truthful_claim_for_passing_and_uncovered_analyses() {
            let document = BRANCH_FREE
                .replace("[1,1,1,2,1,0,0,0]", "[1,1,1,2,0,0,0,0]")
                .replace("[1,1,1,true,true,false]", "[1,1,0,true,true,false]");
            let passing = analysis(BRANCH_FREE);
            let uncovered = analysis(&document);
            let plan = coverage_plan();

            let passing_claim = claim(plan.capability(), &passing);
            let uncovered_claim = claim(plan.capability(), &uncovered);

            assert_eq!(passing_claim, uncovered_claim);
            assert_eq!(passing_claim.kind(), "source-level-union");
            assert_eq!(passing_claim.boundary(), "task-target-owned-source-span");
            assert_eq!(passing_claim.generated_function_count().get(), 1);
        }

        #[test]
        fn reports_a_branch_free_verdict_as_a_source_level_union() {
            let analysis = analysis(BRANCH_FREE);
            let plan = coverage_plan();

            let rendered = report(plan.capability(), &analysis);

            assert_eq!(
                rendered,
                "the coverage verdict is a source-level union over 1 generated function; \
                 it does not establish an individual verdict for any generated function, \
                 monomorphization, or instance\n\
                 every enforced coverage item in the target's span executed\n"
            );
        }

        #[test]
        fn reports_every_location_without_a_percentage() {
            let document = BRANCH_FREE
                .replace("[1,1,1,2,1,0,0,0]", "[1,1,1,2,0,0,0,0]")
                .replace("[1,1,1,true,true,false]", "[1,1,0,true,true,false]");
            let analysis = analysis(&document);
            let plan = coverage_plan();

            let rendered = report(plan.capability(), &analysis);

            assert_eq!(
                rendered,
                "the coverage verdict is a source-level union over 1 generated function; \
                 it does not establish an individual verdict for any generated function, \
                 monomorphization, or instance\n\
                 /repo/src/lib.rs:1:1-1:2 uncovered line count=0\n\
                 /repo/src/lib.rs:1:1-1:2 uncovered region count=0\n",
                "the report must render every exact location"
            );
            assert!(
                !rendered.contains('%'),
                "percentages describe no verdict: {rendered}"
            );
        }
    }

    mod source_function {
        use super::coverage_plan;
        use crate::coverage::{Error, TargetSpan, analyze, intersects, parse, report};
        use crate::model::function::SourceRange;
        use crate::model::repository::AbsolutePath;
        use crate::model::task::{CoverageDimension, SourceLocation, SourcePosition};
        use core::iter::once;

        /// An export in which one generic source function compiled to
        /// two instantiations: the first left a region uncovered that
        /// the second executed.
        const GENERIC: &str = r#"{"data":[{"files":[{"branches":[],
            "mcdc_records":[],"expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[],"summary":{}}],"functions":[
            {"branches":[],"mcdc_records":[],"count":0,
             "filenames":["/repo/src/lib.rs"],"name":"target.i32",
             "regions":[[3,1,5,2,0,0,0,0],[6,1,7,2,0,0,0,0]]},
            {"branches":[],"mcdc_records":[],"count":4,
             "filenames":["/repo/src/lib.rs"],"name":"target.u32",
             "regions":[[3,1,5,2,4,0,0,0],[6,1,7,2,2,0,0,0]]}],
            "totals":{}}],"type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// An export whose only instantiation never executed.
        const NEVER_RUN: &str = r#"{"data":[{"files":[{"branches":[],
            "mcdc_records":[],"expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[],"summary":{}}],"functions":[{"branches":[],
            "mcdc_records":[],"count":0,"filenames":["/repo/src/lib.rs"],
            "name":"target","regions":[[3,1,5,2,0,0,0,0]]}],"totals":{}}],
            "type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// A function whose regions name two distinct files.
        const MULTI_FILE: &str = r#"{"data":[{"files":[],"functions":[{
            "branches":[],"mcdc_records":[],"count":3,
            "filenames":["/repo/src/other.rs","/repo/src/lib.rs"],"name":"target",
            "regions":[[3,1,5,2,9,0,0,0],[3,2,5,2,3,1,0,0]]}],
            "totals":{}}],"type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

        /// A source whose target span covers lines three through
        /// seven.
        const SOURCE: &str = "one
two
three
four
five
six
seven
eight
";

        /// The target span covering lines three through seven.
        fn target() -> TargetSpan {
            let file = AbsolutePath::parse("/repo/src/lib.rs").expect("the path must parse");
            let span = SourceRange::new(9, 22).expect("the span must build");
            TargetSpan::of(file, SOURCE, span).expect("the span must convert")
        }

        /// One exact fixture location.
        fn location(start: (u64, u64), end: (u64, u64)) -> SourceLocation {
            SourceLocation::new(
                SourcePosition::new(start.0, start.1).expect("the start must build"),
                SourcePosition::new(end.0, end.1).expect("the end must build"),
            )
            .expect("the location must build")
        }

        #[test]
        fn unions_every_instantiation_of_one_source_function() {
            let export = parse(GENERIC).expect("the export must parse");
            let plan = coverage_plan();

            let analysis =
                analyze(plan.capability(), &export, &target()).expect("the target must map");

            assert_eq!(
                (
                    analysis.generated_function_count().get(),
                    analysis.source().executions()
                ),
                (2, 4)
            );
        }

        #[test]
        fn covers_a_region_any_instantiation_executed() {
            let export = parse(GENERIC).expect("the export must parse");
            let plan = coverage_plan();

            let analysis =
                analyze(plan.capability(), &export, &target()).expect("the target must map");

            assert!(
                analysis.findings().is_empty(),
                "an instantiation that ran covers the source region: {:?}",
                analysis.findings()
            );
        }

        #[test]
        fn reports_a_source_function_no_instantiation_executed() {
            let export = parse(NEVER_RUN).expect("the export must parse");
            let plan = coverage_plan();

            let analysis =
                analyze(plan.capability(), &export, &target()).expect("the target must map");

            assert!(
                analysis
                    .findings()
                    .iter()
                    .any(|item| item.dimension == CoverageDimension::Function),
                "a function no instantiation ran is uncovered: {:?}",
                analysis.findings()
            );
        }

        #[test]
        fn states_that_a_generic_claim_is_a_source_level_union() {
            let export = parse(GENERIC).expect("the export must parse");
            let plan = coverage_plan();
            let analysis =
                analyze(plan.capability(), &export, &target()).expect("the target must map");

            let rendered = report(plan.capability(), &analysis);

            assert_eq!(
                rendered,
                "the coverage verdict is a source-level union over 2 generated functions; \
                 it does not establish an individual verdict for any generated function, \
                 monomorphization, or instance\n\
                 every enforced coverage item in the target's span executed\n"
            );
        }

        #[test]
        fn states_that_a_single_generated_function_is_a_source_level_union() {
            let export = parse(NEVER_RUN).expect("the export must parse");
            let plan = coverage_plan();
            let analysis =
                analyze(plan.capability(), &export, &target()).expect("the target must map");

            let rendered = report(plan.capability(), &analysis);

            assert_eq!(
                rendered,
                "the coverage verdict is a source-level union over 1 generated function; \
                 it does not establish an individual verdict for any generated function, \
                 monomorphization, or instance\n\
                 /repo/src/lib.rs:3:2-7:4 uncovered function count=0\n\
                 /repo/src/lib.rs:3:1-5:2 uncovered region count=0\n"
            );
        }

        #[test]
        fn ignores_file_level_coverage_for_another_exact_path() {
            let document = NEVER_RUN.replace(
                "\"filename\":\"/repo/src/lib.rs\"",
                "\"filename\":\"/repo/src/other.rs\"",
            );
            let export = parse(&document).expect("the export must parse");
            let plan = coverage_plan();

            let analysis =
                analyze(plan.capability(), &export, &target()).expect("the target must map");

            assert!(
                analysis
                    .findings()
                    .iter()
                    .all(|item| item.dimension != CoverageDimension::Line),
                "another file's line coverage must not be attributed: {:?}",
                analysis.findings()
            );
        }

        #[test]
        fn uses_exact_half_open_intersection_on_one_line() {
            let target = location((4, 3), (4, 7));

            assert!(!intersects(location((4, 1), (4, 3)), target));
            assert!(!intersects(location((4, 7), (4, 9)), target));
            assert!(intersects(location((4, 6), (4, 8)), target));
        }

        #[test]
        fn selects_only_exact_file_regions_from_a_multi_file_function() {
            let export = parse(MULTI_FILE).expect("the export must parse");
            let plan = coverage_plan();
            let target = target();

            let analysis =
                analyze(plan.capability(), &export, &target).expect("the target must map");

            assert_eq!(analysis.target_file(), &target.file);
            assert_eq!(analysis.target_location(), target.location);
            assert_eq!(analysis.generated_function_count().get(), 1);
            assert_eq!(analysis.source().executions(), 3);
            assert_eq!(
                analysis.source().regions(),
                &once((location((3, 2), (5, 2)), 3)).collect()
            );
        }

        #[test]
        fn refuses_each_source_level_count_overflow() {
            let execution = GENERIC
                .replace("\"count\":0", "\"count\":18446744073709551615")
                .replace("\"count\":4", "\"count\":1");
            let region = GENERIC
                .replace("\"count\":4", "\"count\":0")
                .replace("[3,1,5,2,0", "[3,1,5,2,18446744073709551615")
                .replace("[3,1,5,2,4", "[3,1,5,2,1");
            let plan = coverage_plan();

            for (document, expected) in [
                (execution, Error::ExecutionCountOverflow),
                (
                    region,
                    Error::RegionCountOverflow {
                        location: location((3, 1), (5, 2)),
                    },
                ),
            ] {
                let export = parse(&document).expect("the export must parse");

                assert_eq!(
                    analyze(plan.capability(), &export, &target()),
                    Err(expected)
                );
            }
        }
    }

    mod parity {
        use super::{BRANCH_NIGHTLY, NO_BRANCH_STABLE};
        use crate::coverage::parse;
        use fixture_harness::coverage::{Branch as ReferenceBranch, parse_export};

        #[test]
        fn matches_the_reference_parsers_record_counts() {
            for capture in [BRANCH_NIGHTLY, NO_BRANCH_STABLE] {
                let reference = parse_export(capture).expect("the reference must parse");

                let export = parse(capture).expect("the export must parse");

                let files: usize = reference
                    .data
                    .iter()
                    .map(|payload| payload.files.len())
                    .sum();
                let functions: usize = reference
                    .data
                    .iter()
                    .map(|payload| payload.functions.len())
                    .sum();
                assert_eq!(
                    (export.files().len(), export.functions().len()),
                    (files, functions)
                );
            }
        }

        #[test]
        fn matches_the_reference_parsers_uncovered_branch_sides() {
            let reference = parse_export(BRANCH_NIGHTLY).expect("the reference must parse");
            let expected: u64 = reference
                .data
                .iter()
                .flat_map(|payload| payload.files.iter())
                .flat_map(|file| file.branches.iter())
                .map(ReferenceBranch::uncovered_sides)
                .sum();

            let export = parse(BRANCH_NIGHTLY).expect("the export must parse");

            let counted: u64 = export
                .files()
                .iter()
                .flat_map(|file| file.branches.iter())
                .map(super::super::Branch::uncovered_sides)
                .sum();
            assert_eq!(counted, expected);
        }
    }
}

#[cfg(test)]
/// Parser properties: independently generated wire records prove
/// lossless retention and exact boundary rejection.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "property tests live inline with the code under test"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "serde_json's json macro unwraps internally; every generated value is infallible test arrangement"
)]
#[expect(
    clippy::indexing_slicing,
    reason = "the tests own the fixed JSON fixture shape and must panic if arrangement violates it"
)]
#[expect(
    clippy::single_call_fn,
    reason = "single-use fixture builders keep generated input separate from the parser act"
)]
mod proptests {
    use crate::coverage::{EXPORT_TYPE, EXPORT_VERSION, Error, parse};
    use crate::model::repository::AbsolutePath;
    use core::num::NonZeroU64;
    use proptest::prelude::*;
    use serde_json::{Value, json};

    const BRANCH_WIDTH: usize = 9;
    const REGION_WIDTH: usize = 8;
    const SEGMENT_NUMBERS: usize = 3;
    const SEGMENT_WIDTH: usize = 6;

    /// The exact-width record selected for one generated fault.
    #[derive(Debug, Clone, Copy)]
    enum RecordKind {
        Branch,
        Region,
        Segment,
    }

    /// Builds one otherwise-valid document around the given raw
    /// verdict-bearing records.
    fn document(region: &Value, branch: &Value, segment: &Value, name: &str, count: u64) -> Value {
        json!({
            "data": [{
                "files": [{
                    "branches": [branch],
                    "mcdc_records": [],
                    "expansions": [],
                    "filename": "/repo/src/lib.rs",
                    "segments": [segment],
                    "summary": {}
                }],
                "functions": [{
                    "branches": [branch],
                    "mcdc_records": [],
                    "count": count,
                    "filenames": ["/repo/src/a.rs", "/repo/src/b.rs"],
                    "name": name,
                    "regions": [region]
                }],
                "totals": {}
            }],
            "type": EXPORT_TYPE,
            "version": EXPORT_VERSION,
            "cargo_llvm_cov": {}
        })
    }

    /// The valid neutral document mutated by rejection properties.
    fn neutral_document() -> Value {
        document(
            &json!([1, 2, 3, 4, 5, 0, 0, 0]),
            &json!([1, 2, 3, 4, 5, 6, 0, 0, 4]),
            &json!([1, 2, 3, true, false, false]),
            "symbol",
            7,
        )
    }

    /// Serializes arranged JSON without routing through the parser.
    fn render(document: &Value) -> String {
        serde_json::to_string(document).expect("the arranged JSON must serialize")
    }

    /// Renders one otherwise-valid document carrying the given file path.
    fn document_with_filename(filename: String) -> String {
        let mut document = neutral_document();
        document["data"][0]["files"][0]["filename"] = Value::String(filename);
        render(&document)
    }

    /// The mutable record selected from the owned fixture.
    fn record_mut(document: &mut Value, kind: RecordKind) -> &mut Value {
        match kind {
            RecordKind::Branch => &mut document["data"][0]["functions"][0]["branches"][0],
            RecordKind::Region => &mut document["data"][0]["functions"][0]["regions"][0],
            RecordKind::Segment => &mut document["data"][0]["files"][0]["segments"][0],
        }
    }

    /// One unsigned record carrying a non-unsigned value.
    fn non_unsigned_record(width: usize, index: usize, value: Value) -> Value {
        let mut fields = vec![Value::from(u64::MIN); width];
        fields[index] = value;
        Value::Array(fields)
    }

    /// One otherwise-valid segment carrying the given field value.
    fn segment_with(index: usize, value: Value) -> Value {
        let mut fields = vec![
            Value::from(u64::MIN),
            Value::from(u64::MIN),
            Value::from(u64::MIN),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(false),
        ];
        fields[index] = value;
        Value::Array(fields)
    }

    /// One segment with the requested inexact width and otherwise
    /// correct field types.
    fn segment_width(width: usize) -> Value {
        let mut fields = vec![
            Value::from(u64::MIN),
            Value::from(u64::MIN),
            Value::from(u64::MIN),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(false),
        ];
        fields.resize(width, Value::Bool(false));
        Value::Array(fields)
    }

    /// Independently samples JSON values outside unsigned integers.
    fn non_unsigned() -> impl Strategy<Value = Value> {
        prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            ".{0,8}".prop_map(Value::String),
        ]
    }

    /// Independently samples record-width and field-type faults.
    fn record_fault() -> impl Strategy<Value = (RecordKind, Value)> {
        prop_oneof![
            prop_oneof![0..BRANCH_WIDTH, (BRANCH_WIDTH + 1)..(BRANCH_WIDTH + 4)].prop_map(
                |width| (
                    RecordKind::Branch,
                    Value::Array(vec![Value::from(u64::MIN); width]),
                )
            ),
            prop_oneof![0..REGION_WIDTH, (REGION_WIDTH + 1)..(REGION_WIDTH + 4)].prop_map(
                |width| (
                    RecordKind::Region,
                    Value::Array(vec![Value::from(u64::MIN); width]),
                )
            ),
            prop_oneof![0..SEGMENT_WIDTH, (SEGMENT_WIDTH + 1)..(SEGMENT_WIDTH + 4)]
                .prop_map(|width| (RecordKind::Segment, segment_width(width))),
            (0..BRANCH_WIDTH, non_unsigned()).prop_map(|(index, value)| (
                RecordKind::Branch,
                non_unsigned_record(BRANCH_WIDTH, index, value),
            )),
            (0..REGION_WIDTH, non_unsigned()).prop_map(|(index, value)| (
                RecordKind::Region,
                non_unsigned_record(REGION_WIDTH, index, value),
            )),
            (0..SEGMENT_NUMBERS, non_unsigned())
                .prop_map(|(index, value)| (RecordKind::Segment, segment_with(index, value),)),
            (SEGMENT_NUMBERS..SEGMENT_WIDTH, any::<u64>()).prop_map(|(index, value)| (
                RecordKind::Segment,
                segment_with(index, Value::from(value)),
            )),
        ]
    }

    /// Independently samples unsupported type/version pairs.
    fn schema_fault() -> impl Strategy<Value = (String, String)> {
        prop_oneof![
            "[a-z]{1,8}"
                .prop_map(|suffix| (format!("{EXPORT_TYPE}.{suffix}"), EXPORT_VERSION.to_owned(),)),
            (4..=u16::MAX).prop_map(|major| (EXPORT_TYPE.to_owned(), format!("{major}.1.0"),)),
        ]
    }

    /// Independently samples one valid non-empty source location.
    fn location_fields() -> impl Strategy<Value = [u64; 4]> {
        let maximum = u64::from(u32::MAX);
        (1..=maximum, 1..=maximum, 1..=maximum, 1..=maximum)
            .prop_filter("the location must be non-empty", |fields| {
                fields.0 != fields.2 || fields.1 != fields.3
            })
            .prop_map(|(line_a, column_a, line_b, column_b)| {
                if (line_a, column_a) < (line_b, column_b) {
                    [line_a, column_a, line_b, column_b]
                } else {
                    [line_b, column_b, line_a, column_a]
                }
            })
    }

    mod parse {
        use super::*;

        proptest! {
            #[test]
            fn normalizes_generated_lexical_parent_segments(segment in "[a-z][a-z0-9_-]{0,15}") {
                let filename = format!("/repo/{segment}/../src/lib.rs");
                let json = document_with_filename(filename);
                let expected = AbsolutePath::parse("/repo/src/lib.rs")
                    .expect("the expected path must parse");

                let export = parse(&json).expect("the lexical path must parse");

                prop_assert_eq!(&export.files()[0].filename, &expected);
            }

            #[test]
            fn refuses_generated_relative_source_paths(segment in "[a-z][a-z0-9_-]{0,15}") {
                let filename = format!("repo/{segment}/src/lib.rs");
                let json = document_with_filename(filename);

                let result = parse(&json);

                prop_assert!(matches!(
                    result,
                    Err(Error::Path { record: "file filename", .. })
                ), "relative source paths must be refused");
            }

            #[test]
            fn refuses_generated_above_root_source_paths(segment in "[a-z][a-z0-9_-]{0,15}") {
                let filename = format!("/../repo/{segment}/src/lib.rs");
                let json = document_with_filename(filename);

                let result = parse(&json);

                prop_assert!(matches!(
                    result,
                    Err(Error::Path { record: "file filename", .. })
                ), "above-root source paths must be refused");
            }

            #[test]
            fn refuses_generated_invalid_segments_before_parent(segment in "[a-z][a-z0-9_-]{0,15}") {
                let filename = format!("/repo/{segment}/./../src/lib.rs");
                let json = document_with_filename(filename);

                let result = parse(&json);

                prop_assert!(matches!(
                    result,
                    Err(Error::Path { record: "file filename", .. })
                ), "invalid segments must not be erased by parent traversal");
            }

            #[test]
            fn retains_generated_record_values(
                mut region in prop::collection::vec(any::<u64>(), REGION_WIDTH),
                mut branch in prop::collection::vec(any::<u64>(), BRANCH_WIDTH),
                region_location in location_fields(),
                branch_location in location_fields(),
                numbers in prop::collection::vec(any::<u64>(), SEGMENT_NUMBERS),
                flags in prop::collection::vec(any::<bool>(), SEGMENT_NUMBERS),
                name in "[a-z]{1,16}",
                count in any::<u64>(),
            ) {
                region[..4].copy_from_slice(&region_location);
                region[5] = 1;
                region[6] = 0;
                region[7] = 0;
                branch[..4].copy_from_slice(&branch_location);
                branch[6] = 1;
                branch[7] = 0;
                branch[8] = 4;
                let segment = json!([
                    numbers[0],
                    numbers[1],
                    numbers[2],
                    flags[0],
                    flags[1],
                    flags[2],
                ]);
                let document = document(
                    &json!(region),
                    &json!(branch),
                    &segment,
                    &name,
                    count,
                );
                let json = render(&document);

                let export = parse(&json).expect("the exact records must parse");

                let function = &export.functions()[0];
                let filenames = [
                    AbsolutePath::parse("/repo/src/a.rs").expect("the path must parse"),
                    AbsolutePath::parse("/repo/src/b.rs").expect("the path must parse"),
                ];
                let retained_region = &function.regions[0];
                let retained_branch = &export.files()[0].branches[0];
                let retained_function_branch = &function.branches[0];
                let retained_segment = export.files()[0].segments[0];
                let region_start = retained_region.location.start();
                let region_end = retained_region.location.end();
                prop_assert_eq!(
                    vec![
                        NonZeroU64::from(region_start.line()).get(),
                        NonZeroU64::from(region_start.column()).get(),
                        NonZeroU64::from(region_end.line()).get(),
                        NonZeroU64::from(region_end.column()).get(),
                        retained_region.count,
                        retained_region.file_id,
                        retained_region.expanded_file_id,
                        retained_region.kind.as_raw(),
                    ],
                    region,
                );
                let branch_start = retained_branch.location.start();
                let branch_end = retained_branch.location.end();
                prop_assert_eq!(
                    vec![
                        NonZeroU64::from(branch_start.line()).get(),
                        NonZeroU64::from(branch_start.column()).get(),
                        NonZeroU64::from(branch_end.line()).get(),
                        NonZeroU64::from(branch_end.column()).get(),
                        retained_branch.taken,
                        retained_branch.not_taken,
                        retained_branch.file_id,
                        retained_branch.expanded_file_id,
                        retained_branch.kind.as_raw(),
                    ],
                    branch,
                );
                prop_assert_eq!(&retained_region.file, &filenames[1]);
                prop_assert_eq!(&retained_branch.file, &AbsolutePath::parse(
                    "/repo/src/lib.rs",
                ).expect("the path must parse"));
                prop_assert_eq!(&retained_function_branch.file, &filenames[1]);
                prop_assert_eq!(
                    vec![
                        retained_segment.line,
                        retained_segment.column,
                        retained_segment.count,
                    ],
                    numbers,
                );
                prop_assert_eq!(
                    vec![
                        retained_segment.has_count,
                        retained_segment.is_region_entry,
                        retained_segment.is_gap_region,
                    ],
                    flags,
                );
                prop_assert_eq!(&function.name, &name);
                prop_assert_eq!(function.count, count);
                prop_assert_eq!(
                    &function.filenames,
                    &filenames,
                );
            }

            #[test]
            fn rejects_generated_inexact_records((kind, invalid) in record_fault()) {
                let mut document = neutral_document();
                *record_mut(&mut document, kind) = invalid;
                let json = render(&document);

                let result = parse(&json);

                prop_assert!(
                    matches!(result, Err(Error::Schema { .. })),
                    "the parser must reject an inexact record",
                );
            }

            #[test]
            fn rejects_generated_other_schema_identities((kind, version) in schema_fault()) {
                let mut document = neutral_document();
                document["type"] = Value::String(kind);
                document["version"] = Value::String(version);
                let json = render(&document);

                let result = parse(&json);

                prop_assert!(
                    matches!(result, Err(Error::UnsupportedSchema { .. })),
                    "the parser must reject another schema identity",
                );
            }
        }
    }
}

/// One target function's exact source location, in the coordinates
/// the export speaks.
///
/// The model records an owned span in bytes, because bytes are what
/// the parser and the diff agree on; LLVM records lines. The
/// conversion happens once, here, against the same current source the
/// span was taken from, so no later stage has to mix the two systems.
#[expect(
    clippy::exhaustive_structs,
    reason = "a target span is exactly its file, exact location, and derived line range: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSpan {
    /// The target's canonical absolute file path.
    pub file: AbsolutePath,
    /// The target's exact half-open line-and-column location.
    pub location: SourceLocation,
    /// The first line the owned span covers.
    pub first_line: u32,
    /// The last line the owned span covers.
    pub last_line: u32,
}

impl TargetSpan {
    /// The line range one owned byte span covers in its own source.
    ///
    /// # Errors
    ///
    /// Returns an error when the span does not address the source it
    /// was taken from.
    #[inline]
    pub fn of(file: AbsolutePath, source: &str, span: SourceRange) -> Result<Self, Error> {
        Self::of_with(file, source, span, SourceLocation::new)
    }

    /// Converts with an injectable location boundary for invariant testing.
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "tests also call the isolated location-construction boundary"
        )
    )]
    fn of_with(
        file: AbsolutePath,
        source: &str,
        span: SourceRange,
        build_location: fn(SourcePosition, SourcePosition) -> Result<SourceLocation, TaskError>,
    ) -> Result<Self, Error> {
        let outside = || Error::Span {
            file: file.to_string(),
            start: span.start(),
            end: span.end(),
        };
        let start = usize::try_from(span.start()).unwrap_or(usize::MAX);
        let end = usize::try_from(span.end()).unwrap_or(usize::MAX);
        let last = end.wrapping_sub(1);
        let last_line = line_at(source, last).ok_or_else(&outside)?;
        let start_position = position_at(source, start).ok_or_else(&outside)?;
        let end_position = position_at(source, end).ok_or_else(&outside)?;
        let location = build_location(start_position, end_position).map_err(|_error| outside())?;
        Ok(Self {
            first_line: start_position.line().get(),
            last_line,
            location,
            file,
        })
    }

    /// Whether the given line range shares a line with this span.
    #[inline]
    #[must_use]
    pub const fn covers(&self, first: u32, last: u32) -> bool {
        first <= self.last_line && self.first_line <= last
    }
}

/// The one-based line the given byte offset sits on.
#[expect(
    clippy::naive_bytecount,
    clippy::single_call_fn,
    reason = "the bounded source slice needs one local byte count at the target conversion boundary"
)]
fn line_at(source: &str, offset: usize) -> Option<u32> {
    source.as_bytes().get(..offset).map(|prefix| {
        u32::try_from(prefix.iter().filter(|byte| **byte == b'\n').count())
            .unwrap_or(u32::MAX)
            .wrapping_add(1)
    })
}

/// The exact one-based position at the given byte offset.
fn position_at(source: &str, offset: usize) -> Option<SourcePosition> {
    let prefix = source.get(..offset)?;
    let line = u64::try_from(prefix.matches('\n').count())
        .unwrap_or(u64::MAX)
        .wrapping_add(1);
    let line_start = prefix.rfind('\n').map_or(0, |index| index.wrapping_add(1));
    let column = u64::try_from(offset.wrapping_sub(line_start))
        .unwrap_or(u64::MAX)
        .wrapping_add(1);
    SourcePosition::new(line, column).ok()
}

/// One capability-gated attribution of an export to an exact target.
///
/// The fields are private and the carrier is neither cloneable nor
/// constructible outside this module, so findings and their source
/// union cannot be paired with another export or target.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CoverageAnalysis {
    /// The exact target identity used for attribution.
    target: TargetSpan,
    /// The exact source-level union attributed once.
    source: SourceFunction,
    /// The canonical findings derived from that same union.
    findings: Vec<UncoveredItem>,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "B5 and C0 will consume this opaque carrier")
)]
impl CoverageAnalysis {
    /// The exact source-level union used by this analysis.
    #[inline]
    #[must_use]
    pub(crate) const fn source(&self) -> &SourceFunction {
        &self.source
    }

    /// The non-zero number of generated functions in the union.
    #[inline]
    #[must_use]
    pub(crate) const fn generated_function_count(&self) -> NonZeroUsize {
        self.source.generated_function_count
    }

    /// Every canonical finding derived from the union.
    #[inline]
    #[must_use]
    pub(crate) fn findings(&self) -> &[UncoveredItem] {
        &self.findings
    }

    /// The exact target file used for attribution.
    #[inline]
    #[must_use]
    pub(crate) const fn target_file(&self) -> &AbsolutePath {
        &self.target.file
    }

    /// The exact target location used for attribution.
    #[inline]
    #[must_use]
    pub(crate) const fn target_location(&self) -> SourceLocation {
        self.target.location
    }
}

/// Attributes one export to one target after exact policy passed.
///
/// # Errors
///
/// Returns an error when no generated function maps exactly to the
/// target or when a source-level count cannot be represented.
#[inline]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the coverage adapter is the sole attribution boundary"
    )
)]
pub(crate) fn analyze(
    _capability: &CoverageCapability,
    export: &Export,
    target: &TargetSpan,
) -> Result<CoverageAnalysis, Error> {
    let source = source_function(export, target)?;
    let findings = uncovered(export, target, &source)?;
    Ok(CoverageAnalysis {
        target: target.clone(),
        source,
        findings,
    })
}

/// Every uncovered item inside one exact attributed target.
#[expect(
    clippy::single_call_fn,
    reason = "analyze must derive findings from its exact source union only once"
)]
fn uncovered(
    export: &Export,
    target: &TargetSpan,
    source: &SourceFunction,
) -> Result<Vec<UncoveredItem>, Error> {
    let mut findings: BTreeSet<UncoveredItem> = BTreeSet::new();
    if source.executions == 0 {
        findings.insert(UncoveredItem {
            dimension: CoverageDimension::Function,
            location: target.location,
        });
    }
    for (location, count) in &source.regions {
        if *count > 0 {
            continue;
        }
        findings.insert(UncoveredItem {
            dimension: CoverageDimension::Region,
            location: *location,
        });
    }
    for file in export.files() {
        if target.file != file.filename {
            continue;
        }
        findings.extend(uncovered_lines(&file.segments, target, source)?);
    }
    for ((location, _kind), (taken, not_taken)) in &source.branches {
        for (side, count) in [
            (BranchSide::Taken, taken),
            (BranchSide::NotTaken, not_taken),
        ] {
            if *count == 0 {
                findings.insert(UncoveredItem {
                    dimension: CoverageDimension::Branch { side },
                    location: *location,
                });
            }
        }
    }
    Ok(findings.into_iter().collect())
}

/// LLVM line counts restricted to the target's exact code windows.
#[expect(
    clippy::single_call_fn,
    reason = "uncovered derives line findings through this one LLVM oracle"
)]
fn uncovered_lines(
    segments: &[Segment],
    target: &TargetSpan,
    source: &SourceFunction,
) -> Result<Vec<UncoveredItem>, Error> {
    let mut findings = Vec::new();
    let line_start_position = |line: u32| {
        SourcePosition::line_start(NonZeroU32::MIN.saturating_add(line.wrapping_sub(1)))
    };
    for line in target.first_line..=target.last_line {
        let line_start = if line == target.first_line {
            target.location.start()
        } else {
            line_start_position(line)
        };
        let line_end = if line == target.last_line {
            target.location.end()
        } else {
            line_start_position(line.wrapping_add(1))
        };
        let mut count: Option<u64> = None;
        let mut owned: Option<SourceLocation> = None;
        for window in source.regions.keys() {
            let start = window.start().max(line_start).max(target.location.start());
            let end = window.end().min(line_end).min(target.location.end());
            let Some(location) = window.clipped(start, end) else {
                continue;
            };
            let Some(window_count) = llvm_line_count(segments, *window, start, end)? else {
                continue;
            };
            count = Some(count.map_or(window_count, |observed| observed.max(window_count)));
            owned = Some(owned.map_or(location, |observed| observed.spanning(location)));
        }
        if let (Some(0), Some(location)) = (count, owned) {
            findings.push(UncoveredItem {
                dimension: CoverageDimension::Line,
                location,
            });
        }
    }
    Ok(findings)
}

/// Applies LLVM's mapped-line and maximum-entry-count rules to one window.
#[expect(
    clippy::single_call_fn,
    reason = "target line attribution applies this pinned LLVM oracle once"
)]
fn llvm_line_count(
    segments: &[Segment],
    window: SourceLocation,
    start: SourcePosition,
    end: SourcePosition,
) -> Result<Option<u64>, Error> {
    let mut wrapped: Option<&Segment> = None;
    let mut line_segments = Vec::new();
    for segment in segments {
        let position = SourcePosition::new(segment.line, segment.column).map_err(|source| {
            Error::Location {
                record: "segment",
                detail: source.to_string(),
            }
        })?;
        if position < window.start() || position >= window.end() {
            continue;
        }
        if position < start {
            wrapped = Some(segment);
            continue;
        }
        if position < end {
            line_segments.push(segment);
        }
    }
    let region_count = line_segments
        .iter()
        .filter(|segment| starts_line_region(segment))
        .count();
    let starts_skipped = line_segments
        .first()
        .is_some_and(|segment| !segment.has_count && segment.is_region_entry);
    let mapped = (!starts_skipped
        && (wrapped.is_some_and(|segment| segment.has_count) || region_count > 0))
        || line_segments
            .iter()
            .any(|segment| segment.is_region_entry && segment.has_count);
    if !mapped {
        return Ok(None);
    }
    let mut count = wrapped.map_or(0, |segment| segment.count);
    for segment in line_segments
        .iter()
        .filter(|segment| starts_line_region(segment))
    {
        count = count.max(segment.count);
    }
    Ok(Some(count))
}

/// Whether one segment starts an ordinary counted line region.
const fn starts_line_region(segment: &Segment) -> bool {
    !segment.is_gap_region && segment.has_count && segment.is_region_entry
}

/// One source function's coverage, unioned over every generated
/// function LLVM emitted for it.
///
/// A generic function is compiled once per instantiation, and LLVM
/// reports each instantiation separately under a mangled name. The
/// honest source-level claim is the union: a region is covered when
/// *any* instantiation executed it, and the function is uncovered only
/// when every instantiation left it at zero. The tool never claims
/// that each instantiation was individually covered, because the tests
/// it ran do not prove that (ARCHITECTURE Section 10.2).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SourceFunction {
    /// The number of generated functions unioned into this claim.
    generated_function_count: NonZeroUsize,
    /// The summed execution count across every instantiation.
    executions: u64,
    /// The summed count of every region span inside the target, keyed
    /// by its exact source location.
    regions: BTreeMap<SourceLocation, u64>,
    /// Checked side counts keyed by exact branch identity.
    branches: BTreeMap<(SourceLocation, BranchKind), (u64, u64)>,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "B5 will mint its claim from this exact union")
)]
impl SourceFunction {
    /// The checked sum of generated-function execution counts.
    #[inline]
    #[must_use]
    pub(crate) const fn executions(&self) -> u64 {
        self.executions
    }

    /// Checked source-level counts keyed by exact region identity.
    #[inline]
    #[must_use]
    pub(crate) const fn regions(&self) -> &BTreeMap<SourceLocation, u64> {
        &self.regions
    }
}

/// The source-level union of every generated function that lands in
/// one target's owned span.
#[expect(
    clippy::single_call_fn,
    reason = "analyze must perform this exact source union only once"
)]
fn source_function(export: &Export, target: &TargetSpan) -> Result<SourceFunction, Error> {
    let selected: Vec<(&GeneratedFunction, Vec<&Region>)> = export
        .functions()
        .iter()
        .filter_map(|function| {
            let regions: Vec<&Region> = function
                .regions
                .iter()
                .filter(|region| {
                    region.file == target.file
                        && matches!(&region.kind, RegionKind::Code)
                        && intersects(region.location, target.location)
                })
                .collect();
            (!regions.is_empty()).then_some((function, regions))
        })
        .collect();
    let Some(generated_function_count) = NonZeroUsize::new(selected.len()) else {
        return Err(Error::NoGeneratedFunction {
            file: target.file.clone(),
            location: target.location,
        });
    };
    let mut executions: u64 = 0;
    let mut regions: BTreeMap<SourceLocation, u64> = BTreeMap::new();
    let mut branches: BTreeMap<(SourceLocation, BranchKind), (u64, u64)> = BTreeMap::new();
    for (function, owned) in selected {
        executions = executions
            .checked_add(function.count)
            .ok_or(Error::ExecutionCountOverflow)?;
        for region in owned {
            let total = regions.entry(region.location).or_insert(0);
            *total = total
                .checked_add(region.count)
                .ok_or(Error::RegionCountOverflow {
                    location: region.location,
                })?;
        }
        for branch in &function.branches {
            if branch.file != target.file || !intersects(branch.location, target.location) {
                continue;
            }
            let counts = branches.entry((branch.location, branch.kind)).or_default();
            counts.0 = counts
                .0
                .checked_add(branch.taken)
                .ok_or(Error::BranchCountOverflow {
                    location: branch.location,
                    side: BranchSide::Taken,
                })?;
            counts.1 =
                counts
                    .1
                    .checked_add(branch.not_taken)
                    .ok_or(Error::BranchCountOverflow {
                        location: branch.location,
                        side: BranchSide::NotTaken,
                    })?;
        }
    }
    Ok(SourceFunction {
        generated_function_count,
        executions,
        regions,
        branches,
    })
}

/// Whether two exact half-open source locations share a position.
fn intersects(left: SourceLocation, right: SourceLocation) -> bool {
    left.start() < right.end() && right.start() < left.end()
}

/// The verdict one coverage task's export produces (IDEA
/// Section 5.5).
///
/// The rule is absolute rather than proportional: a target passes its
/// coverage class when its owned span carries no uncovered item in any
/// enforced dimension, and fails otherwise. No percentage participates
/// in the decision or in the report, because a percentage cannot say
/// which line a developer must go and cover.
#[inline]
#[must_use]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the coverage adapter is the sole judgment boundary"
    )
)]
pub(crate) fn judge(
    _capability: &CoverageCapability,
    analysis: &CoverageAnalysis,
    observation: Observation,
) -> TerminalState {
    let Some((first, rest)) = analysis.findings.split_first() else {
        return TerminalState::Passed { observation };
    };
    TerminalState::Failed {
        observation,
        failure: TaskFailure::UncoveredItems {
            findings: UncoveredItems::new(*first, rest.to_vec()),
        },
    }
}

/// The truthful source-level claim derived from one exact analysis.
///
/// Passing and uncovered verdicts carry the same claim boundary. The
/// claim records only the generated-function union and never asserts
/// that one monomorphization or instance passed independently.
#[inline]
#[must_use]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the coverage adapter is the sole claim boundary"
    )
)]
pub(crate) const fn claim(
    _capability: &CoverageCapability,
    analysis: &CoverageAnalysis,
) -> CoverageClaim {
    CoverageClaim::source_level_union(analysis.generated_function_count())
}

/// The rendered report of one coverage class's findings.
///
/// The rendering names every uncovered dimension and location. It
/// requires the same policy capability as attribution and judgment,
/// so a clean report cannot be produced from an unproven invocation.
#[inline]
#[must_use]
#[expect(
    clippy::expect_used,
    reason = "writing through core::fmt::Write to a String cannot fail"
)]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the coverage adapter is the sole reporting boundary"
    )
)]
pub(crate) fn report(_capability: &CoverageCapability, analysis: &CoverageAnalysis) -> String {
    let mut rendered = String::new();
    let generated_function_count = analysis.generated_function_count();
    let generated_function = if generated_function_count.get() == 1 {
        "function"
    } else {
        "functions"
    };
    writeln!(
        &mut rendered,
        "the coverage verdict is a source-level union over {generated_function_count} generated \
         {generated_function}; it does not establish an individual verdict for any generated \
         function, monomorphization, or instance"
    )
    .expect("writing to a String cannot fail");
    if analysis.findings.is_empty() {
        rendered.push_str("every enforced coverage item in the target's span executed\n");
        return rendered;
    }
    for item in &analysis.findings {
        writeln!(&mut rendered, "{}:{item}", analysis.target.file)
            .expect("writing to a String cannot fail");
    }
    rendered
}
