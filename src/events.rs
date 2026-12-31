//! Append-only event receipts from the supervisor and mutation workers.

#![cfg_attr(
    test,
    expect(
        clippy::self_named_module_files,
        reason = "the event implementation and its test directory share a module name"
    )
)]
#![expect(
    clippy::question_mark_used,
    reason = "journal errors propagate to the run without losing their I/O kind"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "journal operations follow the run lifecycle"
)]

extern crate alloc;

use crate::checkout::GitTreeId;
use crate::mutation::MutantId;
use crate::{Journal, NonBlankText};
use alloc::string::String;
use core::fmt::{self, Debug, Formatter};
use serde::Serialize;
use serde_json::Value;
use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use verin::Predicate;

/// Run header, always the first entry.
const START: &str = "run_started";

/// Rejection returned when a telemetry activity kind is blank or collides with a reserved or typed event.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, thiserror::Error)]
pub enum BadActivityKind {
    /// Activity name was empty or contained only Unicode whitespace.
    #[error("activity kind must be nonblank")]
    Blank,
    /// Activity name matched a reserved lifecycle or typed receipt kind.
    #[error("activity kind collides with a reserved or typed journal event")]
    ReservedOrTyped,
}

/// Pure runtime predicate enforcing nonblank telemetry names disjoint from reserved and receipt kinds.
#[derive(Clone, Copy, Debug)]
pub struct ValidActivityKind;

#[expect(
    clippy::missing_trait_methods,
    reason = "verin::Predicate supplies default internal helper methods"
)]
impl Predicate<str> for ValidActivityKind {
    type Error = BadActivityKind;

    #[inline]
    fn check(value: &str) -> Result<(), Self::Error> {
        if value.trim().is_empty() {
            Err(BadActivityKind::Blank)
        } else if matches!(
            value,
            START
                | "restored"
                | "mutant_verdict"
                | "foundation_passed"
                | "source_superseded"
                | "tests_executed"
                | "mutant_result"
                | "run_finished"
        ) {
            Err(BadActivityKind::ReservedOrTyped)
        } else {
            Ok(())
        }
    }
}

/// Nonblank telemetry activity name disjoint from reserved lifecycle and typed receipt event kinds.
#[verin::domain(predicate(ValidActivityKind), error_copy)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ActivityKind(String);

/// Typed activity or receipt appended to a run journal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JournalEvent {
    /// Non-receipt telemetry activity.
    Activity {
        /// Telemetry payload.
        details: Value,
        /// Nonblank telemetry name disjoint from reserved and receipt kinds.
        kind: ActivityKind,
        /// Optional mutant scope.
        mutant: Option<MutantId>,
    },
    /// Source-independent foundation checks attested for declaration changes.
    FoundationPassed {
        /// First attested foundation check name (guarantees a non-empty receipt).
        first: NonBlankText,
        /// Remaining attested foundation check names in order.
        rest: Vec<NonBlankText>,
    },
    /// Oracle verdict recorded for one mutant.
    MutantVerdict {
        /// Validated oracle verdict observation payload.
        details: Value,
        /// Observed mutant identifier (corroborated against `details["id"]`).
        mutant: MutantId,
    },
    /// Working tree restored after testing one mutant.
    Restored {
        /// Optional restoration metadata (`null` or structured path/worker record).
        details: Value,
        /// Restored mutant identifier.
        mutant: MutantId,
    },
    /// Working-tree edit superseded the active run.
    SourceSuperseded {
        /// Nonblank supersession diagnostic.
        diagnostic: NonBlankText,
    },
    /// Aggregate test-only verification summary.
    TestsExecuted {
        /// Aggregate tests summary payload.
        details: Value,
    },
}

impl JournalEvent {
    /// Build a validated telemetry [`JournalEvent::Activity`].
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::InvalidData`] if `kind` is blank or collides with a reserved or typed event name.
    #[inline]
    pub fn activity(kind: &str, mutant: Option<&MutantId>, details: Value) -> io::Result<Self> {
        let validated = ActivityKind::try_new(kind.to_owned())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(Self::Activity {
            details,
            kind: validated,
            mutant: mutant.cloned(),
        })
    }
}

/// Internal lifecycle, recorded, or projected event carried by an on-disk journal entry.
#[derive(Debug)]
enum StoredEvent {
    /// Initial run header (sequence 0, no mutant, null details).
    RunStarted,
    /// Validated activity or receipt appended during the run.
    Recorded(JournalEvent),
    /// Projected public mutant row written during `Journal::finish`.
    MutantResult {
        /// Projected mutant identifier (matches `details["id"]`).
        mutant: MutantId,
        /// Projected public mutant row payload.
        details: Value,
    },
    /// Terminal run summary written at the end of `Journal::finish`.
    RunFinished {
        /// Summary object without a `mutants` field.
        summary: serde_json::Map<String, Value>,
    },
}

/// Raw JSONL wire envelope decoded before full semantic receipt validation.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireEntry {
    /// Contiguous ordinal assigned under the journal lock.
    sequence: u64,
    /// Wall clock time in milliseconds since the Unix epoch.
    #[expect(
        dead_code,
        reason = "deserialized to enforce u64 wire typing and deny_unknown_fields on journal entries"
    )]
    unix_millis: u64,
    /// Identity of the run directory.
    run: String,
    /// Content identity captured at the beginning of the run.
    working_tree: GitTreeId,
    /// Activity reported by the caller or a built-in lifecycle event.
    kind: String,
    /// Mutation ID for an activity scoped to a single mutation.
    mutant: Option<MutantId>,
    /// Recorded inputs, observations or terminal results.
    details: Value,
}

/// Wire serializer preserving the exact canonical JSONL schema across RTI versions.
#[derive(Serialize)]
struct WireEntryRef<'entry> {
    /// Contiguous ordinal assigned under the journal lock.
    sequence: u64,
    /// Wall clock time in milliseconds since the Unix epoch.
    unix_millis: u64,
    /// Identity of the run directory.
    run: &'entry str,
    /// Content identity captured at the beginning of the run.
    working_tree: &'entry GitTreeId,
    /// Activity reported by the caller or a built-in lifecycle event.
    kind: &'entry str,
    /// Mutation ID for an activity scoped to a single mutation.
    mutant: Option<&'entry MutantId>,
    /// Recorded inputs, observations or terminal results.
    details: &'entry Value,
}
/// File path and source identity validated by this module.
#[derive(Clone, Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "only the public handle may name this private record"
)]
pub(super) struct Identity {
    /// File shared by this run and its subprocesses.
    path: PathBuf,
    /// Identity of the run directory.
    run: String,
    /// Content identity captured at the beginning of the run.
    working_tree: GitTreeId,
}

impl Debug for Journal {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Journal")
            .field("path", &self.identity.path)
            .field("run", &self.identity.run)
            .field("working_tree", &self.identity.working_tree)
            .finish()
    }
}

/// Public run status accepted at the journal boundary.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Status {
    /// Every obligation closed.
    #[verin(wire = "passed")]
    Passed,
    /// At least one mutant or coverage obligation remains open.
    #[verin(wire = "survived")]
    Survived,
    /// Aggregate test-only verification failed or lacked required suites.
    #[verin(wire = "failed")]
    Failed,
    /// Execution stopped without complete evidence.
    #[verin(wire = "incomplete")]
    Incomplete,
    /// The watched source changed during execution.
    #[verin(wire = "superseded")]
    Superseded,
}

::vstd::prelude::verus! {
    /// The four realizable conclusions across checked obligations.
    #[derive(Clone, Copy)]
    enum EvidenceSummary {
        /// No mutant, coverage, test, or foundation check contributed evidence.
        Empty,
        /// At least one obligation was checked and every obligation closed.
        Closed,
        /// At least one mutant or coverage obligation remains open.
        Open,
        /// Aggregate test-only verification failed or lacked required suites.
        FailedTests,
    }

    /// Lifecycle state of one mutant receipt in the journal stream.
    enum MutantReceipt<T> {
        /// The mutant was restored and is awaiting its oracle verdict.
        Restored,
        /// The mutant was restored and its oracle verdict was recorded.
        Observed(T),
    }

    impl<T> MutantReceipt<T> {
        /// Transition from restored to observed once, retaining the original verdict on duplicates.
        fn record_verdict(&mut self, verdict: T) -> (stored: bool)
            ensures
                stored == (*vstd::prelude::old(self) is Restored),
                *final(self) == if stored {
                    Self::Observed(verdict)
                } else {
                    *vstd::prelude::old(self)
                },
        {
            if matches!(self, Self::Observed(_)) {
                false
            } else {
                *self = Self::Observed(verdict);
                true
            }
        }

        /// Whether an oracle verdict has been recorded for this restored mutant.
        #[expect(
            clippy::single_call_fn,
            reason = "Verus-proved receipt predicate isolated from Receipts::confirm"
        )]
        const fn is_observed(&self) -> (observed: bool)
            ensures
                observed == (*self is Observed),
        {
            matches!(self, Self::Observed(_))
        }

        /// Consume this receipt and return its recorded verdict if observed.
        #[expect(
            clippy::single_call_fn,
            reason = "Verus-proved receipt projection isolated from Receipts::confirm"
        )]
        fn into_observed(self) -> (verdict: Option<T>)
            ensures
                match self {
                    Self::Restored => verdict is None,
                    Self::Observed(v) => verdict == Some(v),
                },
        {
            match self {
                Self::Restored => None,
                Self::Observed(verdict) => Some(verdict),
            }
        }
    }

    /// Record a first receipt and retain that original witness on every duplicate.
    fn record_once<T>(slot: &mut Option<T>, receipt: T) -> (stored: bool)
        ensures
            stored == ((*vstd::prelude::old(slot)) is None),
            *final(slot) == if stored { Some(receipt) } else { *vstd::prelude::old(slot) },
    {
        if slot.is_some() {
            false
        } else {
            *slot = Some(receipt);
            true
        }
    }

    impl Status {
        /// A pass has positive evidence and no failures; survivor reports have open coverage/mutation evidence; failed reports have failed aggregate tests.
        const fn permits(self, summary: EvidenceSummary) -> (permitted: bool)
            ensures
                permitted == match self {
                    Self::Passed => summary is Closed,
                    Self::Survived => summary is Open,
                    Self::Failed => summary is FailedTests,
                    Self::Incomplete => true,
                    Self::Superseded => summary is Empty,
                },
        {
            match self {
                Self::Passed => matches!(summary, EvidenceSummary::Closed),
                Self::Survived => matches!(summary, EvidenceSummary::Open),
                Self::Failed => matches!(summary, EvidenceSummary::FailedTests),
                Self::Incomplete => true,
                Self::Superseded => matches!(summary, EvidenceSummary::Empty),
            }
        }

        /// A diagnosed unsuccessful run may withdraw the complete set of active claims.
        const fn withdraws(self, empty: bool, diagnosed: bool) -> (withdrawn: bool)
            ensures
                withdrawn == (empty && diagnosed && (self is Incomplete || self is Superseded)),
        {
            empty && diagnosed && matches!(self, Self::Incomplete | Self::Superseded)
        }

        /// Only incomplete and superseded runs may carry a terminal diagnostic; superseded runs require one.
        const fn permits_diagnostic(self, diagnosed: bool) -> (permitted: bool)
            ensures
                permitted == match self {
                    Self::Passed | Self::Survived | Self::Failed => !diagnosed,
                    Self::Incomplete => true,
                    Self::Superseded => diagnosed,
                },
        {
            match self {
                Self::Passed | Self::Survived | Self::Failed => !diagnosed,
                Self::Incomplete => true,
                Self::Superseded => diagnosed,
            }
        }
    }
}

/// A checked terminal report, retaining the original wire values for exact projection.
struct Report<'run> {
    /// Declared conclusion checked against the evidence.
    status: Status,
    /// Public fields to preserve, including optional diagnostics and tool metadata.
    fields: &'run serde_json::Map<String, Value>,
    /// Unique mutant IDs paired with their complete public rows in execution order.
    mutants: Vec<(MutantId, &'run Value)>,
    /// Checks that must match the earlier foundation receipt.
    foundation_checks: &'run [Value],
    /// Aggregate test-only summary that must match the earlier `tests_executed` receipt.
    tests: Option<&'run Value>,
}

/// Typed journal framing, receipt, and terminal report validation errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
enum EventsError {
    /// Activity appeared after projected mutant results began.
    #[error("activity followed projected results")]
    ActivityFollowedProjectedResults,
    /// Activity appeared after the terminal `run_finished` event.
    #[error("activity followed a terminal event")]
    ActivityFollowedTerminal,
    /// Terminal report combined aggregate `tests` with coverage or mutation evidence.
    #[error("aggregate tests report cannot be combined with coverage or mutation evidence")]
    CombinedTestsAndVerificationEvidence,
    /// Completed report lacked a non-ASCII-whitespace selection string.
    #[error("completed report has an empty selection")]
    CompletedReportEmptySelection,
    /// Completed report omitted a restored or observed mutant receipt.
    #[error("completed report omitted a restoration or verdict")]
    CompletedReportOmittedReceipt,
    /// `coverage` field was not a JSON array.
    #[error("coverage must be an array")]
    CoverageNotArray,
    /// Coverage row lacked its boolean `passed` field.
    #[error("coverage row missing boolean passed field")]
    CoverageRowMissingPassed,
    /// Duplicate oracle verdict receipt for the same mutant.
    #[error("duplicate oracle verdict")]
    DuplicateOracleVerdict,
    /// Duplicate restoration receipt for the same mutant.
    #[error("duplicate restoration")]
    DuplicateRestoration,
    /// Duplicate run-wide receipt (`foundation_passed`, `source_superseded`, or `tests_executed`).
    #[error("duplicate run receipt")]
    DuplicateRunReceipt,
    /// Foundation receipt array was empty.
    #[error("empty foundation receipt")]
    EmptyFoundationReceipt,
    /// Journal file was empty.
    #[error("empty journal")]
    EmptyJournal,
    /// Terminal report's `foundation_checks` disagreed with the recorded receipt.
    #[error("foundation receipt disagrees with report")]
    FoundationReceiptDisagrees,
    /// Journal entry sequence, run identity, working tree, or header framing was inconsistent.
    #[error("inconsistent journal sequence or identity")]
    InconsistentSequenceOrIdentity,
    /// Terminal projection wrote `mutant_result` entries without a closing `run_finished`.
    #[error("interrupted terminal projection")]
    InterruptedTerminalProjection,
    /// Activity name was blank or reserved.
    #[error("invalid activity name")]
    InvalidActivityName,
    /// Backwards-scan block length conversion failed.
    #[error("invalid block length")]
    InvalidBlockLength,
    /// `foundation_checks` value was not a JSON array.
    #[error("invalid foundation check list")]
    InvalidFoundationCheckList,
    /// Entry in `foundation_checks` was not a nonblank string.
    #[error("invalid foundation check name")]
    InvalidFoundationCheckName,
    /// Header entry at sequence 0 was malformed.
    #[error("invalid run header")]
    InvalidRunHeader,
    /// Sequence counter reached `u64::MAX`.
    #[error("journal sequence exhausted")]
    JournalSequenceExhausted,
    /// Journal header recorded a different working tree than expected.
    #[error("journal source differs from the expected tree")]
    JournalSourceDiffers,
    /// Tail entry followed a terminal record or had a discontinuous sequence.
    #[error("journal tail follows a terminal or discontinuous record")]
    JournalTailCorrupt,
    /// Recorded oracle verdict payload was not a JSON object.
    #[error("malformed oracle verdict")]
    MalformedOracleVerdict,
    /// Terminal `run_finished` details was not a JSON object.
    #[error("malformed run summary")]
    MalformedRunSummary,
    /// Verdict `details["id"]` disagreed with the envelope `mutant`.
    #[error("mismatched oracle verdict")]
    MismatchedOracleVerdict,
    /// Wire JSON line lacked the required `mutant` key.
    #[error("missing field `mutant`")]
    MissingFieldMutant,
    /// Terminal report lacked `foundation_checks`.
    #[error("missing foundation checks")]
    MissingFoundationChecks,
    /// Journal file had zero entries.
    #[error("missing journal header")]
    MissingJournalHeader,
    /// Mutant-scoped receipt lacked a `mutant` ID.
    #[error("missing mutant ID")]
    MissingMutantId,
    /// Reported mutant row had a missing or duplicated identity.
    #[error("missing or duplicated mutation identity")]
    MissingOrDuplicateMutationId,
    /// Verdict receipt lacked `evidence`.
    #[error("missing oracle evidence")]
    MissingOracleEvidence,
    /// Reported mutant lacked a prior `mutant_verdict` receipt.
    #[error("missing oracle verdict")]
    MissingOracleVerdict,
    /// Verdict receipt lacked a valid non-empty `detail` witness.
    #[error("missing oracle witness")]
    MissingOracleWitness,
    /// Terminal report lacked `selection`.
    #[error("missing report selection")]
    MissingReportSelection,
    /// Terminal report lacked `status`.
    #[error("missing report status")]
    MissingReportStatus,
    /// `source_superseded` receipt lacked a nonblank diagnostic string.
    #[error("missing supersession diagnostic")]
    MissingSupersessionDiagnostic,
    /// Run-wide receipt carried a mutant ID.
    #[error("mutant-scoped run receipt")]
    MutantScopedRunReceipt,
    /// Reported mutant's `closed` flag disagreed with `evidence.closed()`.
    #[error("mutation closure disagrees with its evidence")]
    MutationClosureDisagrees,
    /// Journal entry sequence number skipped or repeated an ordinal.
    #[error("noncontiguous journal sequence")]
    NoncontiguousSequence,
    /// Backwards-scan offset arithmetic overflowed.
    #[error("offset overflow")]
    OffsetOverflow,
    /// Function appeared in both `mutants` and `zero_mutant_functions`.
    #[error("function cannot appear in both mutants and zero_mutant_functions")]
    OverlappingMutantAndZeroMutant,
    /// Published mutant row disagreed with the earlier oracle verdict receipt.
    #[error("oracle and final mutation evidence disagree")]
    OracleFinalDisagree,
    /// Oracle verdict's optional `closed` flag disagreed with `evidence.closed()`.
    #[error("oracle closure disagrees with its evidence")]
    OracleClosureDisagrees,
    /// Published `outcome` label disagreed with `evidence`.
    #[error("outcome label disagrees with oracle evidence")]
    OutcomeLabelDisagrees,
    /// Passing `tests` report had zero unit or property test counts.
    #[error("passing tests summary requires positive unit and property counts")]
    PassingTestsMissingCounts,
    /// Published `property` label disagreed with `evidence`.
    #[error("property label disagrees with oracle evidence")]
    PropertyLabelDisagrees,
    /// Terminal report `error` field was absent/nonblank mismatch with `source_superseded`.
    #[error("report disagrees with source supersession receipt")]
    ReportDisagreesWithSupersession,
    /// Terminal report `error` field was not a nonblank string.
    #[error("report diagnostic must be a nonblank string")]
    ReportDiagnosticInvalid,
    /// Terminal report was not a JSON object.
    #[error("report must be an object")]
    ReportNotObject,
    /// Incomplete report omitted an observed verdict without a diagnostic.
    #[error("report omitted a verdict without a diagnostic")]
    ReportOmittedVerdictWithoutDiagnostic,
    /// Terminal report lacked a `mutants` array.
    #[error("report requires a mutants array")]
    ReportRequiresMutantsArray,
    /// Terminal report `working_tree` differed from the journal header.
    #[error("report source differs from the journal")]
    ReportSourceDiffers,
    /// Reported `status` disagreed with the evidence summary.
    #[error("reported status disagrees with the recorded evidence")]
    StatusDisagreesWithEvidence,
    /// Reported `status` disagreed with the presence or absence of an `error` diagnostic.
    #[error("reported status disagrees with the presence of a diagnostic")]
    StatusDisagreesWithDiagnostic,
    /// Projected `mutant_result` lacked a mutant ID.
    #[error("result missing mutant ID")]
    ResultMissingMutantId,
    /// Journal already had a terminal `mutant_result` or `run_finished` record.
    #[error("run already finishing or finished")]
    RunAlreadyFinished,
    /// Run directory path lacked a nonblank UTF-8 filename.
    #[error("run directory needs a nonempty UTF-8 name")]
    RunDirectoryNameInvalid,
    /// `skipped` entry lacked nonblank `path` and `reason` strings.
    #[error("skipped entry requires nonblank path and reason")]
    SkippedEntryInvalid,
    /// `skipped` field was not a JSON array.
    #[error("skipped must be an array")]
    SkippedNotArray,
    /// Terminal `run_finished` summary already contained a `mutants` field.
    #[error("terminal summary cannot replace projected mutants")]
    TerminalSummaryHasMutants,
    /// `tests.failures` entry was not a non-empty JSON object.
    #[error("tests failure entries must be nonempty objects")]
    TestsFailureEntryInvalid,
    /// `tests.missing` entry was not a nonblank string.
    #[error("tests missing entries must be nonblank strings")]
    TestsMissingEntryInvalid,
    /// `tests.passed` disagreed with `missing` and `failures`.
    #[error("tests passed flag disagrees with missing/failures entries")]
    TestsPassedDisagrees,
    /// Terminal report's `tests` disagreed with the recorded `tests_executed` receipt.
    #[error("tests receipt disagrees with report")]
    TestsReceiptDisagrees,
    /// `tests` summary lacked its boolean `passed` field.
    #[error("tests summary requires boolean passed field")]
    TestsRequiresPassed,
    /// `tests` summary lacked its `failures` array.
    #[error("tests summary requires failures array")]
    TestsRequiresFailures,
    /// `tests` summary lacked its integer `property_tests` field.
    #[error("tests summary requires integer property_tests field")]
    TestsRequiresPropertyCount,
    /// `tests` summary lacked its integer `unit_tests` field.
    #[error("tests summary requires integer unit_tests field")]
    TestsRequiresUnitCount,
    /// `tests` summary lacked its `missing` array.
    #[error("tests summary requires missing array")]
    TestsRequiresMissing,
    /// Journal line lacked a terminating newline.
    #[error("truncated journal entry")]
    TruncatedEntry,
    /// Unexpected `mutant_result` appeared during finish or mismatched its payload ID.
    #[error("unexpected or mismatched projected mutant")]
    UnexpectedProjectedMutant,
    /// Unexpected `run_finished` appeared during finish or carried a mutant ID.
    #[error("unexpected terminal event")]
    UnexpectedTerminalEvent,
    /// Published `unit` label disagreed with `evidence`.
    #[error("unit label disagrees with oracle evidence")]
    UnitLabelDisagrees,
    /// Verdict entry had no prior restoration for the same mutant.
    #[error("verdict missing prior restoration")]
    VerdictMissingRestoration,
    /// Mutant row `file` field was not a canonical relative source path.
    #[error("mutant row file must be a canonical relative source path")]
    MutantRowFileInvalid,
    /// `zero_mutant_functions` entry lacked nonblank `function`, `file`, and `reason`.
    #[error("zero_mutant_functions entry requires nonblank function, file, and reason")]
    ZeroMutantsEntryInvalid,
    /// `zero_mutant_functions` field was not a JSON array.
    #[error("zero_mutant_functions must be an array")]
    ZeroMutantsNotArray,
}

impl From<EventsError> for io::Error {
    #[inline]
    fn from(error: EventsError) -> Self {
        Self::new(io::ErrorKind::InvalidData, error)
    }
}

/// Wire shape of a reported mutant row validated into [`Observation`].
#[derive(serde::Deserialize)]
struct RawObservation {
    /// Runner-assigned identity in this working tree.
    id: MutantId,
    /// Proof, test or lint evidence supporting this conclusion.
    evidence: crate::CheckEvidence,
    /// Public closure flag verified against `evidence.closed()` at decode time.
    closed: bool,
}

/// A mutation verdict recorded by the runtime; closure derives strictly from `evidence`.
struct Observation {
    /// Runner-assigned identity in this working tree.
    id: MutantId,
    /// Proof, test or lint evidence supporting this conclusion.
    evidence: crate::CheckEvidence,
}

impl Observation {
    /// Derive closure directly from the verified evidence rule.
    const fn closed(&self) -> bool {
        self.evidence.closed()
    }
}

impl TryFrom<RawObservation> for Observation {
    type Error = EventsError;

    fn try_from(raw: RawObservation) -> Result<Self, Self::Error> {
        if raw.closed != raw.evidence.closed() {
            return Err(EventsError::MutationClosureDisagrees);
        }
        Ok(Self {
            id: raw.id,
            evidence: raw.evidence,
        })
    }
}

/// Serialize a non-empty foundation check list into its canonical JSON array wire payload.
fn foundation_value(first: &NonBlankText, rest: &[NonBlankText]) -> Value {
    let mut items = Vec::with_capacity(rest.len().wrapping_add(1));
    items.push(Value::String(first.as_inner().clone()));
    for check in rest {
        items.push(Value::String(check.as_inner().clone()));
    }
    Value::Array(items)
}

/// Whether `detail` carries a non-empty witness accepted for `evidence`.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with sibling driver::report validation"
)]
#[must_use]
pub(crate) fn is_valid_mutant_witness(evidence: crate::CheckEvidence, detail: &Value) -> bool {
    if detail.as_str().is_some_and(|text| !text.trim().is_empty()) {
        return true;
    }
    if detail.as_object().is_some_and(|fields| !fields.is_empty()) {
        return true;
    }
    matches!(evidence, crate::CheckEvidence::Structure)
        && detail.as_array().is_some_and(|diagnostics| {
            !diagnostics.is_empty()
                && diagnostics
                    .iter()
                    .all(|entry| entry.as_object().is_some_and(|record| !record.is_empty()))
        })
}

/// Validate a `mutant_verdict` observation payload against its mutant ID and typed evidence.
fn validate_mutant_verdict(mutant: &MutantId, details: &Value) -> io::Result<()> {
    use serde::Deserialize as _;

    if details.get("id").and_then(Value::as_str) != Some(mutant.as_inner().as_str()) {
        return Err(EventsError::MismatchedOracleVerdict.into());
    }
    let supplied = details
        .get("evidence")
        .ok_or(EventsError::MissingOracleEvidence)?;
    let evidence = crate::CheckEvidence::deserialize(supplied)?;
    check_labels(details, evidence)?;
    if details
        .get("closed")
        .is_some_and(|claim| claim.as_bool() != Some(evidence.closed()))
    {
        return Err(EventsError::OracleClosureDisagrees.into());
    }
    if details
        .get("detail")
        .is_some_and(|witness| is_valid_mutant_witness(evidence, witness))
    {
        Ok(())
    } else {
        Err(EventsError::MissingOracleWitness.into())
    }
}

/// Validate payload invariants on a caller-supplied [`JournalEvent`] before writing to disk.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "match borrowed JournalEvent fields cleanly without ref patterns"
)]
#[expect(
    clippy::single_call_fn,
    reason = "isolate producer-side receipt validation from journal locking and I/O"
)]
fn validate_recorded_event(event: &JournalEvent) -> io::Result<()> {
    match event {
        JournalEvent::MutantVerdict { details, mutant } => validate_mutant_verdict(mutant, details),
        JournalEvent::TestsExecuted { details } => validate_tests_report(details).map(|_| ()),
        JournalEvent::Activity {
            details: _details,
            kind: _kind,
            mutant: _mutant,
        } => Ok(()),
        JournalEvent::FoundationPassed {
            first: _first,
            rest: _rest,
        } => Ok(()),
        JournalEvent::Restored {
            details: _details,
            mutant: _mutant,
        } => Ok(()),
        JournalEvent::SourceSuperseded {
            diagnostic: _diagnostic,
        } => Ok(()),
    }
}

impl StoredEvent {
    /// Decode one wire `(kind, mutant, details)` triple into a strongly typed [`StoredEvent`].
    #[expect(
        clippy::single_call_fn,
        reason = "boundary parser mapping legacy and current JSONL rows into StoredEvent"
    )]
    fn from_wire(
        kind: String,
        mutant: Option<MutantId>,
        details: Value,
        proposed: bool,
    ) -> io::Result<Self> {
        match kind.as_str() {
            START => Ok(Self::RunStarted),
            "mutant_result" => {
                let id = mutant.ok_or(EventsError::ResultMissingMutantId)?;
                if proposed
                    || details.get("id").and_then(Value::as_str) != Some(id.as_inner().as_str())
                {
                    return Err(EventsError::UnexpectedProjectedMutant.into());
                }
                Ok(Self::MutantResult {
                    mutant: id,
                    details,
                })
            }
            "run_finished" => {
                if proposed || mutant.is_some() {
                    return Err(EventsError::UnexpectedTerminalEvent.into());
                }
                let Value::Object(summary) = details else {
                    return Err(EventsError::MalformedRunSummary.into());
                };
                if summary.contains_key("mutants") {
                    return Err(EventsError::TerminalSummaryHasMutants.into());
                }
                Ok(Self::RunFinished { summary })
            }
            "restored" => {
                let id = mutant.ok_or(EventsError::MissingMutantId)?;
                Ok(Self::Recorded(JournalEvent::Restored {
                    details,
                    mutant: id,
                }))
            }
            "mutant_verdict" => {
                let id = mutant.ok_or(EventsError::MissingMutantId)?;
                validate_mutant_verdict(&id, &details)?;
                Ok(Self::Recorded(JournalEvent::MutantVerdict {
                    details,
                    mutant: id,
                }))
            }
            "foundation_passed" => {
                if mutant.is_some() {
                    return Err(EventsError::MutantScopedRunReceipt.into());
                }
                let raw_checks = foundation_checks(&details)?;
                let mut parsed = Vec::with_capacity(raw_checks.len());
                for item in raw_checks {
                    let name = item
                        .as_str()
                        .ok_or(EventsError::InvalidFoundationCheckName)?;
                    let check = NonBlankText::try_new(name.to_owned())
                        .map_err(|_blank| EventsError::InvalidFoundationCheckName)?;
                    parsed.push(check);
                }
                let mut iter = parsed.into_iter();
                let first = iter.next().ok_or(EventsError::EmptyFoundationReceipt)?;
                let rest = iter.collect();
                Ok(Self::Recorded(JournalEvent::FoundationPassed {
                    first,
                    rest,
                }))
            }
            "source_superseded" => {
                if mutant.is_some() {
                    return Err(EventsError::MutantScopedRunReceipt.into());
                }
                let raw = details
                    .as_str()
                    .ok_or(EventsError::MissingSupersessionDiagnostic)?;
                let diagnostic = NonBlankText::try_new(raw.to_owned())
                    .map_err(|_blank| EventsError::MissingSupersessionDiagnostic)?;
                Ok(Self::Recorded(JournalEvent::SourceSuperseded {
                    diagnostic,
                }))
            }
            "tests_executed" => {
                if mutant.is_some() {
                    return Err(EventsError::MutantScopedRunReceipt.into());
                }
                let _passed = validate_tests_report(&details)?;
                Ok(Self::Recorded(JournalEvent::TestsExecuted { details }))
            }
            _ => {
                let validated = ActivityKind::try_new(kind)
                    .map_err(|_invalid| EventsError::InvalidActivityName)?;
                Ok(Self::Recorded(JournalEvent::Activity {
                    details,
                    kind: validated,
                    mutant,
                }))
            }
        }
    }
}

/// Decode exactly one complete JSON Lines record while preserving underlying read errors.
fn decode_wire_entry(line: &str) -> io::Result<WireEntry> {
    if !line.ends_with('\n') {
        return Err(EventsError::TruncatedEntry.into());
    }
    let object: serde_json::Value = serde_json::from_str(line)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if object.get("mutant").is_none() {
        return Err(EventsError::MissingFieldMutant.into());
    }
    serde_json::from_str(line).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Evidence accumulated before RTI projects the public report.
#[derive(Default)]
struct Receipts {
    /// Per-mutant lifecycle state from restoration to observed oracle verdict.
    #[expect(
        clippy::absolute_paths,
        reason = "the map is private to the receipt fold"
    )]
    mutants: alloc::collections::BTreeMap<MutantId, MutantReceipt<Value>>,
    /// Independent checks on declaration-only changes.
    foundation: Option<Value>,
    /// Diagnostic from an observed source change that superseded this run.
    source_change: Option<Value>,
    /// Aggregate test-only execution summary recorded by `tests_executed`.
    tests: Option<Value>,
}

impl Receipts {
    /// Advance a mutation from restored to observed, preserving unique identities.
    fn observe(&mut self, event: JournalEvent) -> io::Result<()> {
        match event {
            JournalEvent::Restored {
                details: _details,
                mutant,
            } => {
                if self
                    .mutants
                    .insert(mutant, MutantReceipt::Restored)
                    .is_some()
                {
                    return Err(EventsError::DuplicateRestoration.into());
                }
            }
            JournalEvent::MutantVerdict { details, mutant } => {
                let state = self
                    .mutants
                    .get_mut(&mutant)
                    .ok_or(EventsError::VerdictMissingRestoration)?;
                if !state.record_verdict(details) {
                    return Err(EventsError::DuplicateOracleVerdict.into());
                }
            }
            JournalEvent::FoundationPassed { first, rest } => {
                if !record_once(&mut self.foundation, foundation_value(&first, &rest)) {
                    return Err(EventsError::DuplicateRunReceipt.into());
                }
            }
            JournalEvent::SourceSuperseded { diagnostic } => {
                if !record_once(
                    &mut self.source_change,
                    Value::String(diagnostic.into_inner()),
                ) {
                    return Err(EventsError::DuplicateRunReceipt.into());
                }
            }
            JournalEvent::TestsExecuted { details } => {
                if !record_once(&mut self.tests, details) {
                    return Err(EventsError::DuplicateRunReceipt.into());
                }
            }
            JournalEvent::Activity {
                details: _details,
                kind: _kind,
                mutant: _mutant,
            } => {}
        }
        Ok(())
    }

    /// Corroborate every published raw observation; RTI may add production metadata.
    fn confirm(mut self, report: &Report<'_>) -> io::Result<()> {
        let superseded = matches!(report.status, Status::Superseded);
        let empty = report.mutants.is_empty()
            && report.foundation_checks.is_empty()
            && report.tests.is_none();
        let diagnosed = report
            .fields
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|reason| !reason.trim().is_empty());
        let withdrawn = report.status.withdraws(empty, diagnosed);
        let active_checks = if withdrawn { None } else { self.foundation };
        if report.foundation_checks
            != active_checks
                .as_ref()
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice)
        {
            return Err(EventsError::FoundationReceiptDisagrees.into());
        }
        let active_tests = if withdrawn { None } else { self.tests };
        if report.tests != active_tests.as_ref() {
            return Err(EventsError::TestsReceiptDisagrees.into());
        }
        match (superseded, self.source_change) {
            (true, Some(diagnostic)) if report.fields.get("error") == Some(&diagnostic) => {}
            (false, None) => {}
            _ => return Err(EventsError::ReportDisagreesWithSupersession.into()),
        }
        for entry in &report.mutants {
            let id = &entry.0;
            let row = entry.1;
            let observed = self
                .mutants
                .remove(id)
                .and_then(MutantReceipt::into_observed)
                .ok_or(EventsError::MissingOracleVerdict)?;
            let fields = observed
                .as_object()
                .ok_or(EventsError::MalformedOracleVerdict)?;
            if fields
                .iter()
                .any(|(key, value)| row.get(key) != Some(value))
            {
                return Err(EventsError::OracleFinalDisagree.into());
            }
        }
        if matches!(
            report.status,
            Status::Passed | Status::Survived | Status::Failed
        ) && !self.mutants.is_empty()
        {
            return Err(EventsError::CompletedReportOmittedReceipt.into());
        }
        if !diagnosed && self.mutants.values().any(MutantReceipt::is_observed) {
            return Err(EventsError::ReportOmittedVerdictWithoutDiagnostic.into());
        }
        Ok(())
    }
}

/// Check any published outcome or suite labels against the original typed evidence.
fn check_labels(row: &Value, evidence: crate::CheckEvidence) -> io::Result<()> {
    use serde::Deserialize as _;

    let (outcome, suites) = evidence.report_labels();
    if row
        .get("outcome")
        .is_some_and(|tag| tag.as_str() != Some(outcome))
    {
        return Err(EventsError::OutcomeLabelDisagrees.into());
    }
    if row
        .get("unit")
        .map(crate::UnitOutcome::deserialize)
        .transpose()?
        .is_some_and(|unit| Some(unit) != suites.map(|(expected, _)| expected))
    {
        return Err(EventsError::UnitLabelDisagrees.into());
    }
    if row
        .get("property")
        .map(crate::PropertyOutcome::deserialize)
        .transpose()?
        .is_some_and(|property| Some(property) != suites.map(|(_, expected)| expected))
    {
        return Err(EventsError::PropertyLabelDisagrees.into());
    }
    Ok(())
}

/// Validate the aggregate `tests` report object and return whether it passed.
fn validate_tests_report(value: &Value) -> io::Result<bool> {
    let passed = value
        .get("passed")
        .and_then(Value::as_bool)
        .ok_or(EventsError::TestsRequiresPassed)?;
    let unit = value
        .get("unit_tests")
        .and_then(Value::as_u64)
        .ok_or(EventsError::TestsRequiresUnitCount)?;
    let prop = value
        .get("property_tests")
        .and_then(Value::as_u64)
        .ok_or(EventsError::TestsRequiresPropertyCount)?;
    let missing = value
        .get("missing")
        .and_then(Value::as_array)
        .ok_or(EventsError::TestsRequiresMissing)?;
    if missing
        .iter()
        .any(|entry| entry.as_str().is_none_or(|text| text.trim().is_empty()))
    {
        return Err(EventsError::TestsMissingEntryInvalid.into());
    }
    let failures = value
        .get("failures")
        .and_then(Value::as_array)
        .ok_or(EventsError::TestsRequiresFailures)?;
    if failures
        .iter()
        .any(|entry| entry.as_object().is_none_or(serde_json::Map::is_empty))
    {
        return Err(EventsError::TestsFailureEntryInvalid.into());
    }
    if passed != (missing.is_empty() && failures.is_empty()) {
        return Err(EventsError::TestsPassedDisagrees.into());
    }
    if passed && (unit == 0 || prop == 0) {
        return Err(EventsError::PassingTestsMissingCounts.into());
    }
    Ok(passed)
}

/// Validate optional `skipped` diff-filtering entries and report whether any are present.
#[expect(
    clippy::single_call_fn,
    reason = "isolate optional skipped-entry validation from report checking"
)]
fn has_valid_skipped(fields: &serde_json::Map<String, Value>) -> io::Result<bool> {
    let Some(entry) = fields.get("skipped") else {
        return Ok(false);
    };
    let items = entry.as_array().ok_or(EventsError::SkippedNotArray)?;
    for item in items {
        if item
            .get("path")
            .and_then(Value::as_str)
            .is_none_or(|path| path.trim().is_empty())
            || item
                .get("reason")
                .and_then(Value::as_str)
                .is_none_or(|reason| reason.trim().is_empty())
        {
            return Err(EventsError::SkippedEntryInvalid.into());
        }
    }
    Ok(!items.is_empty())
}

/// Validate optional `zero_mutant_functions` entries and report whether any are present.
#[expect(
    clippy::single_call_fn,
    reason = "isolate optional zero-mutant validation from report checking"
)]
fn has_valid_zero_mutants(
    fields: &serde_json::Map<String, Value>,
    mutants: &[Value],
) -> io::Result<bool> {
    use crate::workspace::SourcePath;

    let Some(entry) = fields.get("zero_mutant_functions") else {
        return Ok(false);
    };
    let items = entry.as_array().ok_or(EventsError::ZeroMutantsNotArray)?;
    let mut mutant_keys = Vec::new();
    if !items.is_empty() {
        for row in mutants {
            let Some(raw_file) = row.get("file") else {
                continue;
            };
            let file = raw_file
                .as_str()
                .filter(|path| !path.trim().is_empty())
                .ok_or(EventsError::MutantRowFileInvalid)
                .and_then(|path| {
                    SourcePath::try_new(path.to_owned())
                        .map_err(|_err| EventsError::MutantRowFileInvalid)
                })?;
            if let Some(function) = row.get("function").and_then(Value::as_str) {
                mutant_keys.push((file, function));
            }
        }
    }
    for item in items {
        let Some(function) = item
            .get("function")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
        else {
            return Err(EventsError::ZeroMutantsEntryInvalid.into());
        };
        let Some(file) = item
            .get("file")
            .and_then(Value::as_str)
            .filter(|path| !path.trim().is_empty())
            .and_then(|path| SourcePath::try_new(path.to_owned()).ok())
        else {
            return Err(EventsError::ZeroMutantsEntryInvalid.into());
        };
        if item
            .get("reason")
            .and_then(Value::as_str)
            .is_none_or(|reason| reason.trim().is_empty())
        {
            return Err(EventsError::ZeroMutantsEntryInvalid.into());
        }
        if mutant_keys
            .iter()
            .any(|key| key.0 == file && key.1 == function)
        {
            return Err(EventsError::OverlappingMutantAndZeroMutant.into());
        }
    }
    Ok(!items.is_empty())
}

/// Validate the optional terminal `error` diagnostic against the reported `status`.
#[expect(
    clippy::single_call_fn,
    reason = "isolate diagnostic validation from terminal report checking"
)]
fn check_diagnostic(status: Status, fields: &serde_json::Map<String, Value>) -> io::Result<()> {
    let diagnosed = match fields.get("error") {
        None => false,
        Some(error) => {
            if error
                .as_str()
                .is_none_or(|message| message.trim().is_empty())
            {
                return Err(EventsError::ReportDiagnosticInvalid.into());
            }
            true
        }
    };
    if !status.permits_diagnostic(diagnosed) {
        return Err(EventsError::StatusDisagreesWithDiagnostic.into());
    }
    Ok(())
}

/// Validate the source-independent check names shared by receipts and terminal reports.
fn foundation_checks(value: &Value) -> io::Result<&[Value]> {
    let checks = value
        .as_array()
        .ok_or(EventsError::InvalidFoundationCheckList)?;
    if checks
        .iter()
        .any(|check| check.as_str().is_none_or(|name| name.trim().is_empty()))
    {
        return Err(EventsError::InvalidFoundationCheckName.into());
    }
    Ok(checks)
}

/// Uses the directory name as the shared parent/child run identity.
fn run_name(directory: &Path) -> io::Result<&str> {
    directory
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| EventsError::RunDirectoryNameInvalid.into())
}

#[expect(
    clippy::missing_inline_in_public_items,
    reason = "file I/O dominates these public operations"
)]
impl Journal {
    /// Creates the journal in an existing run directory and records its source tree.
    ///
    /// # Errors
    /// Returns an error for an existing journal, an invalid identity or an I/O failure.
    pub fn create(run_dir: &Path, working_tree: &GitTreeId) -> io::Result<Self> {
        let journal = Self {
            identity: Identity {
                path: run_dir.join("events.jsonl"),
                run: run_name(run_dir)?.to_owned(),
                working_tree: working_tree.clone(),
            },
        };
        if journal.identity.path.symlink_metadata().is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let mut header =
            tempfile::Builder::new().make_in(run_dir, |path| File::create_new(path))?;
        journal.append(header.as_file_mut(), 0, &StoredEvent::RunStarted)?;
        header.as_file().sync_data()?;
        header.persist_noclobber(&journal.identity.path)?;
        Ok(journal)
    }

    /// Joins an existing run, e.g. from a worker subprocess.
    ///
    /// # Errors
    /// Returns an error if the run header is missing, inconsistent, unreadable, or belongs to another tree.
    pub fn open(run_dir: &Path, expected_tree: &GitTreeId) -> io::Result<Self> {
        let (journal, _file) = Self::open_locked(run_dir)?;
        if &journal.identity.working_tree != expected_tree {
            return Err(EventsError::JournalSourceDiffers.into());
        }
        Ok(journal)
    }

    /// Keep the header and any subsequent receipt reads on the same locked inode.
    fn open_locked(run_dir: &Path) -> io::Result<(Self, File)> {
        use std::io::{BufRead as _, BufReader};

        let run = run_name(run_dir)?;
        let path = run_dir.join("events.jsonl");
        let file = File::open(&path)?;
        file.lock_shared()?;
        let mut header = String::new();
        BufReader::new(&file).read_line(&mut header)?;
        let entry = decode_wire_entry(&header)?;
        if entry.kind != START
            || entry.sequence != 0
            || entry.run != run
            || entry.mutant.is_some()
            || !entry.details.is_null()
        {
            return Err(EventsError::InvalidRunHeader.into());
        }
        Ok((
            Self {
                identity: Identity {
                    path,
                    run: entry.run,
                    working_tree: entry.working_tree,
                },
            },
            file,
        ))
    }

    /// Appends a timestamped typed [`JournalEvent`] and any evidence collected.
    ///
    /// Checks the supplied receipt and the end of the journal. The producer records one
    /// restoration before each mutant verdict and emits each run-wide receipt once.
    ///
    /// # Errors
    /// Returns an error for invalid receipt payloads, completed runs, or persistence failures.
    pub fn record(&self, event: &JournalEvent) -> io::Result<()> {
        validate_recorded_event(event)?;
        let (mut file, sequence) = self.writer()?;
        self.append(&mut file, sequence, &StoredEvent::Recorded(event.clone()))
    }

    /// Commits the final report. Each mutant gets an individual evidence record.
    /// Completion checks the order and uniqueness of every receipt, including for an
    /// incomplete report. A contradictory history cannot attest a result.
    ///
    /// # Errors
    /// Returns an error for an invalid report, a finished run or an I/O failure.
    pub fn finish(&self, report: &Value) -> io::Result<()> {
        let checked = self.check_report(report)?;
        let (mut file, mut sequence) = self.writer()?;
        self.check_receipts(&mut file, Some(&checked))?;
        let mut projection = Vec::new();
        for entry in &checked.mutants {
            self.append(
                &mut projection,
                sequence,
                &StoredEvent::MutantResult {
                    mutant: entry.0.clone(),
                    details: entry.1.clone(),
                },
            )?;
            sequence = next(sequence)?;
        }
        let mut summary = checked.fields.clone();
        summary.remove("mutants");
        self.append(
            &mut projection,
            sequence,
            &StoredEvent::RunFinished { summary },
        )?;
        file.write_all(&projection)?;
        file.sync_data()
    }

    /// Reconstructs the terminal report or returns `None` for an unfinished run.
    ///
    /// # Errors
    /// Returns an error if entries are malformed, out of sequence or from another run.
    pub fn replay(run_dir: &Path) -> io::Result<Option<Value>> {
        let (journal, mut file) = Self::open_locked(run_dir)?;
        journal.check_receipts(&mut file, None)
    }

    /// Binds a wire entry to this run, source and physical header position.
    fn check_wire_entry(&self, entry: &WireEntry, first: bool) -> io::Result<()> {
        let valid_activity = match (first, entry.kind.as_str()) {
            (true, START) => entry.mutant.is_none() && entry.details.is_null(),
            (true, _) | (_, START | "") => false,
            (_, _) => !entry.kind.trim().is_empty(),
        };
        if first == (entry.sequence == 0)
            && entry.run == self.identity.run
            && entry.working_tree == self.identity.working_tree
            && valid_activity
        {
            Ok(())
        } else {
            Err(EventsError::InconsistentSequenceOrIdentity.into())
        }
    }

    /// Read one locked JSONL stream for either proposed completion or replay.
    fn check_receipts(
        &self,
        file: &mut File,
        proposed: Option<&Report<'_>>,
    ) -> io::Result<Option<Value>> {
        use core::mem;
        use std::io::{BufRead as _, BufReader, Seek as _};

        file.rewind()?;
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let mut expected = 0;
        let mut receipts = Receipts::default();
        let mut mutants = Vec::new();
        let mut terminal = None;
        while reader.read_line(&mut line)? != 0 {
            let wire = decode_wire_entry(&line)?;
            if wire.sequence != expected {
                return Err(EventsError::NoncontiguousSequence.into());
            }
            self.check_wire_entry(&wire, expected == 0)?;
            if terminal.is_some() {
                return Err(EventsError::ActivityFollowedTerminal.into());
            }
            let event =
                StoredEvent::from_wire(wire.kind, wire.mutant, wire.details, proposed.is_some())?;
            match event {
                StoredEvent::RunStarted => {}
                StoredEvent::MutantResult {
                    mutant: _mutant,
                    details,
                } => mutants.push(details),
                StoredEvent::RunFinished { mut summary } => {
                    let _inserted =
                        summary.insert("mutants".to_owned(), Value::Array(mem::take(&mut mutants)));
                    terminal = Some(Value::Object(summary));
                }
                StoredEvent::Recorded(recorded) => {
                    if !mutants.is_empty() {
                        return Err(EventsError::ActivityFollowedProjectedResults.into());
                    }
                    receipts.observe(recorded)?;
                }
            }
            expected = next(expected)?;
            line.clear();
        }
        if expected == 0 {
            return Err(EventsError::MissingJournalHeader.into());
        }
        if !mutants.is_empty() {
            return Err(EventsError::InterruptedTerminalProjection.into());
        }
        match (proposed, terminal.as_ref()) {
            (Some(report), _) => receipts.confirm(report)?,
            (None, Some(value)) => receipts.confirm(&self.check_report(value)?)?,
            (None, None) => {}
        }
        Ok(terminal)
    }

    /// Validates report mutant rows and reports whether any mutant remains open.
    #[expect(
        clippy::single_call_fn,
        reason = "keeps report mutant row validation distinct from summary checks"
    )]
    fn check_mutant_rows(rows: &[Value]) -> io::Result<(Vec<(MutantId, &Value)>, bool)> {
        use alloc::collections::BTreeSet;
        use serde::Deserialize as _;

        let mut seen = BTreeSet::new();
        let mut mutants = Vec::with_capacity(rows.len());
        let mut has_open = false;
        for row in rows {
            let raw = RawObservation::deserialize(row)?;
            if !seen.insert(raw.id.clone()) {
                return Err(EventsError::MissingOrDuplicateMutationId.into());
            }
            let mutant = Observation::try_from(raw)?;
            check_labels(row, mutant.evidence)?;
            if !mutant.closed() {
                has_open = true;
            }
            mutants.push((mutant.id, row));
        }
        Ok((mutants, has_open))
    }

    /// Checks the reported verdict against the independently recorded mutant evidence.
    fn check_report<'run>(&self, value: &'run Value) -> io::Result<Report<'run>> {
        use serde::Deserialize as _;

        let fields = value.as_object().ok_or(EventsError::ReportNotObject)?;
        if fields.get("working_tree").and_then(Value::as_str)
            != Some(self.identity.working_tree.as_inner())
        {
            return Err(EventsError::ReportSourceDiffers.into());
        }
        let selection = fields
            .get("selection")
            .and_then(Value::as_str)
            .ok_or(EventsError::MissingReportSelection)?;
        let status = Status::deserialize(
            fields
                .get("status")
                .ok_or(EventsError::MissingReportStatus)?,
        )?;
        check_diagnostic(status, fields)?;
        // Git accepts refs composed of non-ASCII whitespace. A rejected ref must still be journaled.
        if matches!(status, Status::Passed | Status::Survived | Status::Failed)
            && selection.trim_ascii().is_empty()
        {
            return Err(EventsError::CompletedReportEmptySelection.into());
        }
        let rows = fields
            .get("mutants")
            .and_then(Value::as_array)
            .ok_or(EventsError::ReportRequiresMutantsArray)?;
        let checks = foundation_checks(
            fields
                .get("foundation_checks")
                .ok_or(EventsError::MissingFoundationChecks)?,
        )?;
        let coverage_rows = match fields.get("coverage") {
            Some(entry) => Some(
                entry
                    .as_array()
                    .ok_or(EventsError::CoverageNotArray)?
                    .as_slice(),
            ),
            None => None,
        };
        let tests_report = fields.get("tests");
        let tests_passed = tests_report.map(validate_tests_report).transpose()?;
        let has_coverage = coverage_rows.is_some_and(|items| !items.is_empty());
        let has_skipped = has_valid_skipped(fields)?;
        let has_zero_mutants = has_valid_zero_mutants(fields, rows)?;
        if tests_report.is_some() && (!rows.is_empty() || has_coverage || has_zero_mutants) {
            return Err(EventsError::CombinedTestsAndVerificationEvidence.into());
        }
        let mut has_open = false;
        if let Some(items) = coverage_rows {
            for item in items {
                let passed = item
                    .get("passed")
                    .and_then(Value::as_bool)
                    .ok_or(EventsError::CoverageRowMissingPassed)?;
                if !passed {
                    has_open = true;
                }
            }
        }
        let (mutants, open_mutants) = Self::check_mutant_rows(rows)?;
        let summary = if has_open || open_mutants {
            EvidenceSummary::Open
        } else if tests_passed == Some(false) {
            EvidenceSummary::FailedTests
        } else if rows.is_empty()
            && checks.is_empty()
            && !has_coverage
            && !has_skipped
            && !has_zero_mutants
            && tests_report.is_none()
        {
            EvidenceSummary::Empty
        } else {
            EvidenceSummary::Closed
        };
        if !status.permits(summary) {
            return Err(EventsError::StatusDisagreesWithEvidence.into());
        }
        Ok(Report {
            status,
            fields,
            mutants,
            foundation_checks: checks,
            tests: tests_report,
        })
    }

    /// Acquires the exclusive lock and reads the previous event under that lock.
    fn writer(&self) -> io::Result<(File, u64)> {
        use std::fs::OpenOptions;
        use std::io::{BufRead as _, BufReader, Seek as _};

        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&self.identity.path)?;
        file.lock()?;
        let length = file.metadata()?.len();
        let (offset, tail) = last_entry(&mut file, length)?;
        self.check_wire_entry(&tail, offset == 0)?;
        if matches!(tail.kind.as_str(), "run_finished" | "mutant_result") {
            return Err(EventsError::RunAlreadyFinished.into());
        }
        if offset != 0 {
            let (previous_offset, previous) = last_entry(&mut file, offset)?;
            self.check_wire_entry(&previous, previous_offset == 0)?;
            if matches!(previous.kind.as_str(), "run_finished" | "mutant_result")
                || tail.sequence != next(previous.sequence)?
            {
                return Err(EventsError::JournalTailCorrupt.into());
            }
            if previous_offset != 0 {
                file.rewind()?;
                let mut header = String::new();
                BufReader::new(&file).read_line(&mut header)?;
                self.check_wire_entry(&decode_wire_entry(&header)?, true)?;
            }
        }
        Ok((file, next(tail.sequence)?))
    }

    /// Writes a single newline-terminated JSON record before releasing the caller’s lock.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow StoredEvent payloads cleanly without ref patterns"
    )]
    fn append(
        &self,
        file: &mut impl io::Write,
        sequence: u64,
        event: &StoredEvent,
    ) -> io::Result<()> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let owned_details;
        let (kind, mutant, details): (&str, Option<&MutantId>, &Value) = match event {
            StoredEvent::RunStarted => (START, None, &Value::Null),
            StoredEvent::MutantResult { mutant, details } => {
                ("mutant_result", Some(mutant), details)
            }
            StoredEvent::RunFinished { summary } => {
                owned_details = Value::Object(summary.clone());
                ("run_finished", None, &owned_details)
            }
            StoredEvent::Recorded(recorded) => match recorded {
                JournalEvent::Activity {
                    details,
                    kind,
                    mutant,
                } => (kind.as_inner().as_str(), mutant.as_ref(), details),
                JournalEvent::FoundationPassed { first, rest } => {
                    owned_details = foundation_value(first, rest);
                    ("foundation_passed", None, &owned_details)
                }
                JournalEvent::MutantVerdict { details, mutant } => {
                    ("mutant_verdict", Some(mutant), details)
                }
                JournalEvent::Restored { details, mutant } => ("restored", Some(mutant), details),
                JournalEvent::SourceSuperseded { diagnostic } => {
                    owned_details = Value::String(diagnostic.as_inner().clone());
                    ("source_superseded", None, &owned_details)
                }
                JournalEvent::TestsExecuted { details } => ("tests_executed", None, details),
            },
        };
        let entry = WireEntryRef {
            sequence,
            unix_millis: u64::try_from(elapsed.as_millis()).map_err(io::Error::other)?,
            run: &self.identity.run,
            working_tree: &self.identity.working_tree,
            kind,
            mutant,
            details,
        };
        let mut bytes = serde_json::to_vec(&entry)?;
        bytes.push(b'\n');
        file.write_all(&bytes)
    }
}

/// Advances the event sequence without wraparound.
fn next(sequence: u64) -> io::Result<u64> {
    sequence
        .checked_add(1)
        .ok_or_else(|| EventsError::JournalSequenceExhausted.into())
}

/// Return the last complete entry and its byte offset in the specified file prefix.
fn last_entry(file: &mut File, len: u64) -> io::Result<(u64, WireEntry)> {
    use core::num::NonZeroU64;
    use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};

    let mut end = len.checked_sub(1).ok_or(EventsError::EmptyJournal)?;
    file.seek(SeekFrom::Start(end))?;
    let mut delimiter = [0];
    file.read_exact(&mut delimiter)?;
    if delimiter != *b"\n" {
        return Err(EventsError::TruncatedEntry.into());
    }
    let mut buf = [0; 512];
    while let Some(remaining) = NonZeroU64::new(end) {
        let width = remaining.get().min(512);
        let start = end.abs_diff(width);
        file.seek(SeekFrom::Start(start))?;
        let block_len = usize::try_from(width).map_err(io::Error::other)?;
        let block = buf
            .get_mut(..block_len)
            .ok_or(EventsError::InvalidBlockLength)?;
        file.read_exact(block)?;
        if let Some(pos) = block.iter().rposition(|byte| *byte == b'\n') {
            let found = u64::try_from(pos).map_err(io::Error::other)?;
            end = start
                .checked_add(found)
                .and_then(|offset| offset.checked_add(1))
                .ok_or(EventsError::OffsetOverflow)?;
            break;
        }
        end = start;
    }
    file.seek(SeekFrom::Start(end))?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line)?;
    Ok((end, decode_wire_entry(&line)?))
}

#[cfg(test)]
mod proptests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
