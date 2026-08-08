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
//! what the document says and leaves trusting it to the caller that
//! knows which toolchain ran.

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

use crate::failure::FailureClass;
use core::error;
use core::fmt;
use serde::Deserialize;
use serde::de::IgnoredAny;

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
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// One source region and the number of times it executed.
#[expect(
    clippy::exhaustive_structs,
    reason = "a region is exactly its coordinates, count, indexes, and kind: a new component must break every constructor"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Region {
    /// The region's first line.
    pub line_start: u64,
    /// The region's first column.
    pub column_start: u64,
    /// The region's last line.
    pub line_end: u64,
    /// The region's last column.
    pub column_end: u64,
    /// The number of times the region executed.
    pub count: u64,
    /// The index of the region's source file in the generated
    /// function's file-name table.
    pub file_id: u64,
    /// The index of the region's expanded source file.
    pub expanded_file_id: u64,
    /// The LLVM region kind.
    pub kind: u64,
}

impl Region {
    /// Whether the region never executed.
    #[inline]
    #[must_use]
    pub const fn is_uncovered(self) -> bool {
        self.count == 0
    }
}

/// One branch condition and both of its side counts.
#[expect(
    clippy::exhaustive_structs,
    reason = "a branch is exactly its coordinates, side counts, indexes, and kind: a new component must break every constructor"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Branch {
    /// The condition's first line.
    pub line_start: u64,
    /// The condition's first column.
    pub column_start: u64,
    /// The condition's last line.
    pub line_end: u64,
    /// The condition's last column.
    pub column_end: u64,
    /// The taken side's execution count.
    pub taken: u64,
    /// The not-taken side's execution count.
    pub not_taken: u64,
    /// The index of the branch's source file in the generated
    /// function's file-name table.
    pub file_id: u64,
    /// The index of the branch's expanded source file.
    pub expanded_file_id: u64,
    /// The LLVM region kind.
    pub kind: u64,
}

impl Branch {
    /// The number of this condition's two sides that never executed;
    /// each uncovered side is one enforceable finding.
    #[inline]
    #[must_use]
    pub const fn uncovered_sides(self) -> u64 {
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
    pub filenames: Vec<String>,
}

/// One instrumented source file's coverage.
#[expect(
    clippy::exhaustive_structs,
    reason = "the record is exactly what later verdict stages inspect: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCoverage {
    /// The absolute source path the tool recorded.
    pub filename: String,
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

impl From<RawRegion> for Region {
    #[inline]
    fn from(raw: RawRegion) -> Self {
        let RawRegion(
            line_start,
            column_start,
            line_end,
            column_end,
            count,
            file_id,
            expanded_file_id,
            kind,
        ) = raw;
        Self {
            line_start,
            column_start,
            line_end,
            column_end,
            count,
            file_id,
            expanded_file_id,
            kind,
        }
    }
}

/// One exact-width branch record.
#[derive(Deserialize)]
struct RawBranch(u64, u64, u64, u64, u64, u64, u64, u64, u64);

impl From<RawBranch> for Branch {
    #[inline]
    fn from(raw: RawBranch) -> Self {
        let RawBranch(
            line_start,
            column_start,
            line_end,
            column_end,
            taken,
            not_taken,
            file_id,
            expanded_file_id,
            kind,
        ) = raw;
        Self {
            line_start,
            column_start,
            line_end,
            column_end,
            taken,
            not_taken,
            file_id,
            expanded_file_id,
            kind,
        }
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
            files.push(FileCoverage {
                filename: file.filename,
                branches: file.branches.into_iter().map(Branch::from).collect(),
                segments: file.segments.into_iter().map(Segment::from).collect(),
            });
        }
        for function in payload.functions {
            functions.push(GeneratedFunction {
                name: function.name,
                count: function.count,
                regions: function.regions.into_iter().map(Region::from).collect(),
                branches: function.branches.into_iter().map(Branch::from).collect(),
                filenames: function.filenames,
            });
        }
    }
    Ok(Export { files, functions })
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
mod tests {
    /// The checked-in export captured on the pinned nightly with
    /// branch instrumentation.
    const BRANCH_NIGHTLY: &str =
        include_str!("../fixture-harness/fixtures/coverage/branch-nightly.json");

    /// The checked-in export captured on pinned stable without branch
    /// instrumentation.
    const NO_BRANCH_STABLE: &str =
        include_str!("../fixture-harness/fixtures/coverage/no-branch-stable.json");

    mod boundary_contract {
        use crate::coverage::{Branch, Error, Region};
        use crate::failure::FailureClass;

        #[test]
        fn errors_retain_their_class_and_rendering() {
            let errors = [
                Error::Schema {
                    detail: "missing data".to_owned(),
                },
                Error::UnsupportedSchema {
                    kind: "invented.export".to_owned(),
                    version: "2.0.0".to_owned(),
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
                line_start: 1,
                column_start: 1,
                line_end: 1,
                column_end: 2,
                count,
                file_id: 0,
                expanded_file_id: 0,
                kind: 0,
            };
            assert!(region(0).is_uncovered());
            assert!(!region(1).is_uncovered());

            let branch = |taken, not_taken| Branch {
                line_start: 1,
                column_start: 1,
                line_end: 1,
                column_end: 2,
                taken,
                not_taken,
                file_id: 0,
                expanded_file_id: 0,
                kind: 4,
            };
            assert_eq!(branch(0, 0).uncovered_sides(), 2);
            assert_eq!(branch(0, 1).uncovered_sides(), 1);
            assert_eq!(branch(1, 0).uncovered_sides(), 1);
            assert_eq!(branch(1, 1).uncovered_sides(), 0);
        }
    }

    mod parse {
        use super::{BRANCH_NIGHTLY, NO_BRANCH_STABLE};
        use crate::coverage::{Error, parse};

        /// One exact synthetic 3.1.0 document whose records carry
        /// distinct values in every wire position.
        const DISTINCT_RECORDS: &str = r#"{"data":[{"files":[{
            "branches":[[11,12,13,14,15,16,1,2,4]],"mcdc_records":[],
            "expansions":[],"filename":"/repo/src/lib.rs",
            "segments":[[17,18,19,true,false,true]],"summary":{}}],
            "functions":[{"branches":[[21,22,23,24,25,26,1,2,4]],
            "mcdc_records":[],"count":31,
            "filenames":["/repo/src/a.rs","/repo/src/b.rs"],"name":"symbol",
            "regions":[[32,33,34,35,36,1,2,0]]}],"totals":{}}],
            "type":"llvm.coverage.json.export","version":"3.1.0",
            "cargo_llvm_cov":{}}"#;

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
                ("[32,33,34,35,36,1,2,0]", "[32,33,34,35,36,1,2]"),
                ("[32,33,34,35,36,1,2,0]", "[32,33,34,35,36,1,2,0,9]"),
                ("[21,22,23,24,25,26,1,2,4]", "[21,22,23,24,25,26,1,2]"),
                ("[21,22,23,24,25,26,1,2,4]", "[21,22,23,24,25,26,1,2,4,9]"),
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
                    "\"regions\":[[32,33,34,35,36,1,2,0]]}",
                    "\"regions\":[[32,33,34,35,36,1,2,0]],\"unknown\":null}",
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
                .map(|branch| branch.uncovered_sides())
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
                branch[..4].copy_from_slice(&branch_location);
                branch[6] = 1;
                branch[7] = 0;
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
                let retained_region = function.regions[0];
                let retained_branch = export.files()[0].branches[0];
                let retained_segment = export.files()[0].segments[0];
                prop_assert_eq!(
                    vec![
                        retained_region.line_start,
                        retained_region.column_start,
                        retained_region.line_end,
                        retained_region.column_end,
                        retained_region.count,
                        retained_region.file_id,
                        retained_region.expanded_file_id,
                        retained_region.kind,
                    ],
                    region,
                );
                prop_assert_eq!(
                    vec![
                        retained_branch.line_start,
                        retained_branch.column_start,
                        retained_branch.line_end,
                        retained_branch.column_end,
                        retained_branch.taken,
                        retained_branch.not_taken,
                        retained_branch.file_id,
                        retained_branch.expanded_file_id,
                        retained_branch.kind,
                    ],
                    branch,
                );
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
                    &["/repo/src/a.rs".to_owned(), "/repo/src/b.rs".to_owned()],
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
