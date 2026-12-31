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

use crate::Journal;
use crate::checkout::GitTreeId;
use crate::mutation::MutantId;
use alloc::string::String;
use core::fmt::{self, Debug, Formatter};
use serde::Serialize;
use serde_json::Value;
use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Run header, always the first entry.
const START: &str = "run_started";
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

/// On-disk representation of one completed activity.
#[derive(Debug, serde::Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    /// Contiguous ordinal assigned under the journal lock.
    sequence: u64,
    /// Wall clock time in milliseconds since the Unix epoch.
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

    /// Record a first receipt and retain that original witness on every duplicate.
    #[expect(
        clippy::single_call_fn,
        reason = "Verus-verified single-assignment transition for run-scoped receipts"
    )]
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

    /// Lifecycle state of one mutant receipt in a run journal.
    ///
    /// A mutant enters the receipt map only when restored, and transitions at most once
    /// from [`Self::Restored`] to [`Self::Observed`].
    enum MutantReceipt<T> {
        /// Working source was restored for this mutant; awaiting its oracle verdict.
        Restored,
        /// Oracle verdict payload was recorded after restoration.
        Observed(T),
    }

    impl<T> MutantReceipt<T> {
        /// Record the first oracle verdict for a restored mutant; reject duplicate verdicts.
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

        /// Whether this mutant receipt already holds an oracle verdict.
        #[expect(
            clippy::single_call_fn,
            reason = "Verus-verified predicate over the mutant receipt lifecycle"
        )]
        const fn is_observed(&self) -> (observed: bool)
            ensures
                observed == (*self is Observed),
        {
            matches!(self, Self::Observed(_))
        }

        /// Consume this mutant receipt and extract its observed verdict payload, if recorded.
        #[expect(
            clippy::single_call_fn,
            reason = "Verus-verified extractor for observed mutant verdict payloads"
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

/// A mutation verdict recorded by the runtime.
#[derive(serde::Deserialize)]
struct Observation {
    /// Runner-assigned identity in this working tree.
    id: MutantId,
    /// Proof, test or lint evidence supporting this conclusion.
    evidence: crate::CheckEvidence,
    /// Public result cross-checked against the verified decision rule.
    closed: bool,
}

/// Decode exactly one complete JSON Lines record while preserving underlying read errors.
fn decode_entry(line: &str) -> io::Result<Entry> {
    if !line.ends_with('\n') {
        return Err(invalid("truncated journal entry"));
    }
    let object: serde_json::Value = serde_json::from_str(line)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if object.get("mutant").is_none() {
        return Err(invalid("missing field `mutant`"));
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
    fn observe(&mut self, entry: Entry) -> io::Result<()> {
        if entry.kind != START {
            check_activity(&entry.kind, entry.mutant.as_ref(), &entry.details)?;
        }
        match entry.kind.as_str() {
            "restored" => {
                let id = entry
                    .mutant
                    .ok_or_else(|| invalid("restoration missing mutant ID"))?;
                if self.mutants.insert(id, MutantReceipt::Restored).is_some() {
                    return Err(invalid("duplicate restoration"));
                }
            }
            "mutant_verdict" => {
                let id = entry
                    .mutant
                    .ok_or_else(|| invalid("verdict missing mutant ID"))?;
                let state = self
                    .mutants
                    .get_mut(&id)
                    .ok_or_else(|| invalid("verdict missing prior restoration"))?;
                if !state.record_verdict(entry.details) {
                    return Err(invalid("duplicate oracle verdict"));
                }
            }
            "foundation_passed" | "source_superseded" | "tests_executed" => {
                let receipt = match entry.kind.as_str() {
                    "source_superseded" => &mut self.source_change,
                    "tests_executed" => &mut self.tests,
                    _ => &mut self.foundation,
                };
                if !record_once(receipt, entry.details) {
                    return Err(invalid("duplicate run receipt"));
                }
            }
            _ => {}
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
            return Err(invalid("foundation receipt disagrees with report"));
        }
        let active_tests = if withdrawn { None } else { self.tests };
        if report.tests != active_tests.as_ref() {
            return Err(invalid("tests receipt disagrees with report"));
        }
        match (superseded, self.source_change) {
            (true, Some(diagnostic)) if report.fields.get("error") == Some(&diagnostic) => {}
            (false, None) => {}
            _ => return Err(invalid("report disagrees with source supersession receipt")),
        }
        for entry in &report.mutants {
            let id = &entry.0;
            let row = entry.1;
            let observed = self
                .mutants
                .remove(id)
                .and_then(MutantReceipt::into_observed)
                .ok_or_else(|| invalid("missing oracle verdict"))?;
            let fields = observed
                .as_object()
                .ok_or_else(|| invalid("malformed oracle verdict"))?;
            if fields
                .iter()
                .any(|(key, value)| row.get(key) != Some(value))
            {
                return Err(invalid("oracle and final mutation evidence disagree"));
            }
        }
        if matches!(
            report.status,
            Status::Passed | Status::Survived | Status::Failed
        ) && !self.mutants.is_empty()
        {
            return Err(invalid("completed report omitted a restoration or verdict"));
        }
        if !diagnosed && self.mutants.values().any(MutantReceipt::is_observed) {
            return Err(invalid("report omitted a verdict without a diagnostic"));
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
        return Err(invalid("outcome label disagrees with oracle evidence"));
    }
    if row
        .get("unit")
        .map(crate::UnitOutcome::deserialize)
        .transpose()?
        .is_some_and(|unit| Some(unit) != suites.map(|(expected, _)| expected))
    {
        return Err(invalid("unit label disagrees with oracle evidence"));
    }
    if row
        .get("property")
        .map(crate::PropertyOutcome::deserialize)
        .transpose()?
        .is_some_and(|property| Some(property) != suites.map(|(_, expected)| expected))
    {
        return Err(invalid("property label disagrees with oracle evidence"));
    }
    Ok(())
}

/// Validate each recognized receipt before publishing it or admitting it during replay.
/// Other nonblank activity names carry telemetry and confer no evidence.
fn check_activity(kind: &str, mutant: Option<&MutantId>, details: &Value) -> io::Result<()> {
    use serde::Deserialize as _;

    if kind.trim().is_empty() || matches!(kind, START | "mutant_result" | "run_finished") {
        return Err(invalid("invalid activity name"));
    }
    match kind {
        "restored" | "mutant_verdict" if mutant.is_none() => Err(invalid("missing mutant ID")),
        "mutant_verdict" => {
            if details.get("id").and_then(Value::as_str) != mutant.map(|id| id.as_inner().as_str())
            {
                return Err(invalid("mismatched oracle verdict"));
            }
            let supplied = details
                .get("evidence")
                .ok_or_else(|| invalid("missing oracle evidence"))?;
            let evidence = crate::CheckEvidence::deserialize(supplied)?;
            check_labels(details, evidence)?;
            if details
                .get("closed")
                .is_some_and(|claim| claim.as_bool() != Some(evidence.closed()))
            {
                return Err(invalid("oracle closure disagrees with its evidence"));
            }
            match details.get("detail") {
                Some(witness) if witness.as_str().is_some_and(|text| !text.trim().is_empty()) => {
                    Ok(())
                }
                Some(witness) if witness.as_object().is_some_and(|fields| !fields.is_empty()) => {
                    Ok(())
                }
                Some(witness)
                    if matches!(evidence, crate::CheckEvidence::Structure)
                        && witness.as_array().is_some_and(|diagnostics| {
                            !diagnostics.is_empty()
                                && diagnostics.iter().all(|entry| {
                                    entry.as_object().is_some_and(|record| !record.is_empty())
                                })
                        }) =>
                {
                    Ok(())
                }
                _ => Err(invalid("missing oracle witness")),
            }
        }
        "source_superseded" | "foundation_passed" | "tests_executed" if mutant.is_some() => {
            Err(invalid("mutant-scoped run receipt"))
        }
        "source_superseded" if details.as_str().is_none_or(|text| text.trim().is_empty()) => {
            Err(invalid("missing supersession diagnostic"))
        }
        "foundation_passed" if foundation_checks(details)?.is_empty() => {
            Err(invalid("empty foundation receipt"))
        }
        "tests_executed" => validate_tests_report(details).map(|_| ()),
        _ => Ok(()),
    }
}

/// Validate the aggregate `tests` report object and return whether it passed.
fn validate_tests_report(value: &Value) -> io::Result<bool> {
    let passed = value
        .get("passed")
        .and_then(Value::as_bool)
        .ok_or_else(|| invalid("tests summary requires boolean passed field"))?;
    let unit = value
        .get("unit_tests")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("tests summary requires integer unit_tests field"))?;
    let prop = value
        .get("property_tests")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("tests summary requires integer property_tests field"))?;
    let missing = value
        .get("missing")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("tests summary requires missing array"))?;
    if missing
        .iter()
        .any(|entry| entry.as_str().is_none_or(|text| text.trim().is_empty()))
    {
        return Err(invalid("tests missing entries must be nonblank strings"));
    }
    let failures = value
        .get("failures")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("tests summary requires failures array"))?;
    if failures
        .iter()
        .any(|entry| entry.as_object().is_none_or(serde_json::Map::is_empty))
    {
        return Err(invalid("tests failure entries must be nonempty objects"));
    }
    if passed != (missing.is_empty() && failures.is_empty()) {
        return Err(invalid(
            "tests passed flag disagrees with missing/failures entries",
        ));
    }
    if passed && (unit == 0 || prop == 0) {
        return Err(invalid(
            "passing tests summary requires positive unit and property counts",
        ));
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
    let items = entry
        .as_array()
        .ok_or_else(|| invalid("skipped must be an array"))?;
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
            return Err(invalid("skipped entry requires nonblank path and reason"));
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
    let items = entry
        .as_array()
        .ok_or_else(|| invalid("zero_mutant_functions must be an array"))?;
    let mut mutant_keys = Vec::new();
    if !items.is_empty() {
        for row in mutants {
            let Some(raw_file) = row.get("file") else {
                continue;
            };
            let file = raw_file
                .as_str()
                .filter(|path| !path.trim().is_empty())
                .ok_or_else(|| invalid("mutant row file must be a canonical relative source path"))
                .and_then(|path| {
                    SourcePath::try_new(path.to_owned()).map_err(|_err| {
                        invalid("mutant row file must be a canonical relative source path")
                    })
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
            return Err(invalid(
                "zero_mutant_functions entry requires nonblank function, file, and reason",
            ));
        };
        let Some(file) = item
            .get("file")
            .and_then(Value::as_str)
            .filter(|path| !path.trim().is_empty())
            .and_then(|path| SourcePath::try_new(path.to_owned()).ok())
        else {
            return Err(invalid(
                "zero_mutant_functions entry requires nonblank function, file, and reason",
            ));
        };
        if item
            .get("reason")
            .and_then(Value::as_str)
            .is_none_or(|reason| reason.trim().is_empty())
        {
            return Err(invalid(
                "zero_mutant_functions entry requires nonblank function, file, and reason",
            ));
        }
        if mutant_keys
            .iter()
            .any(|key| key.0 == file && key.1 == function)
        {
            return Err(invalid(
                "function cannot appear in both mutants and zero_mutant_functions",
            ));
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
                return Err(invalid("report diagnostic must be a nonblank string"));
            }
            true
        }
    };
    if !status.permits_diagnostic(diagnosed) {
        return Err(invalid(
            "reported status disagrees with the presence of a diagnostic",
        ));
    }
    Ok(())
}

/// Validate the source-independent check names shared by receipts and terminal reports.
fn foundation_checks(value: &Value) -> io::Result<&[Value]> {
    let checks = value
        .as_array()
        .ok_or_else(|| invalid("invalid foundation check list"))?;
    if checks
        .iter()
        .any(|check| check.as_str().is_none_or(|name| name.trim().is_empty()))
    {
        return Err(invalid("invalid foundation check name"));
    }
    Ok(checks)
}

/// Marks an inconsistent event stream or a malformed report.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Uses the directory name as the shared parent/child run identity.
fn run_name(directory: &Path) -> io::Result<&str> {
    directory
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| invalid("run directory needs a nonempty UTF-8 name"))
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
        journal.append(header.as_file_mut(), 0, START, None, &Value::Null)?;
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
            return Err(invalid("journal source differs from the expected tree"));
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
        let entry = decode_entry(&header)?;
        if entry.kind != START
            || entry.sequence != 0
            || entry.run != run
            || entry.mutant.is_some()
            || !entry.details.is_null()
        {
            return Err(invalid("invalid run header"));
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

    /// Appends a timestamped activity and any evidence collected.
    ///
    /// Checks the supplied receipt and the end of the journal. The producer records one
    /// restoration before each mutant verdict and emits each run-wide receipt once.
    ///
    /// # Errors
    /// Returns an error for reserved event names, completed runs or persistence failures.
    pub fn record(&self, kind: &str, mutant: Option<&MutantId>, details: &Value) -> io::Result<()> {
        check_activity(kind, mutant, details)?;
        let (mut file, sequence) = self.writer()?;
        self.append(&mut file, sequence, kind, mutant, details)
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
                "mutant_result",
                Some(&entry.0),
                entry.1,
            )?;
            sequence = next(sequence)?;
        }
        let mut summary = checked.fields.clone();
        summary.remove("mutants");
        self.append(
            &mut projection,
            sequence,
            "run_finished",
            None,
            &Value::Object(summary),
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

    /// Binds an entry to this run, source and physical header position.
    fn check_entry(&self, entry: &Entry, first: bool) -> io::Result<()> {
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
            Err(invalid("inconsistent journal sequence or identity"))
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
            let entry = decode_entry(&line)?;
            if entry.sequence != expected {
                return Err(invalid("noncontiguous journal sequence"));
            }
            self.check_entry(&entry, expected == 0)?;
            if terminal.is_some() {
                return Err(invalid("activity followed a terminal event"));
            }
            match entry.kind.as_str() {
                "mutant_result" => {
                    let id = entry
                        .mutant
                        .as_ref()
                        .ok_or_else(|| invalid("result missing mutant ID"))?;
                    if proposed.is_some()
                        || entry.details.get("id").and_then(Value::as_str)
                            != Some(id.as_inner().as_str())
                    {
                        return Err(invalid("unexpected or mismatched projected mutant"));
                    }
                    mutants.push(entry.details);
                }
                "run_finished" => {
                    let mut summary = entry.details;
                    if proposed.is_some() || entry.mutant.is_some() {
                        return Err(invalid("unexpected terminal event"));
                    }
                    let existing = summary
                        .as_object_mut()
                        .ok_or_else(|| invalid("malformed run summary"))?
                        .insert("mutants".to_owned(), Value::Array(mem::take(&mut mutants)));
                    if existing.is_some() {
                        return Err(invalid("terminal summary cannot replace projected mutants"));
                    }
                    terminal = Some(summary);
                }
                _ => {
                    if !mutants.is_empty() {
                        return Err(invalid("activity followed projected results"));
                    }
                    receipts.observe(entry)?;
                }
            }
            expected = next(expected)?;
            line.clear();
        }
        if expected == 0 {
            return Err(invalid("missing journal header"));
        }
        if !mutants.is_empty() {
            return Err(invalid("interrupted terminal projection"));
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
            let mutant = Observation::deserialize(row)?;
            if !seen.insert(mutant.id.clone()) {
                return Err(invalid("missing or duplicated mutation identity"));
            }
            if mutant.closed != mutant.evidence.closed() {
                return Err(invalid("mutation closure disagrees with its evidence"));
            }
            check_labels(row, mutant.evidence)?;
            if !mutant.closed {
                has_open = true;
            }
            mutants.push((mutant.id, row));
        }
        Ok((mutants, has_open))
    }

    /// Checks the reported verdict against the independently recorded mutant evidence.
    fn check_report<'run>(&self, value: &'run Value) -> io::Result<Report<'run>> {
        use serde::Deserialize as _;

        let fields = value
            .as_object()
            .ok_or_else(|| invalid("report must be an object"))?;
        if fields.get("working_tree").and_then(Value::as_str)
            != Some(self.identity.working_tree.as_inner())
        {
            return Err(invalid("report source differs from the journal"));
        }
        let selection = fields
            .get("selection")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("missing report selection"))?;
        let status = Status::deserialize(
            fields
                .get("status")
                .ok_or_else(|| invalid("missing report status"))?,
        )?;
        check_diagnostic(status, fields)?;
        // Git accepts refs composed of non-ASCII whitespace. A rejected ref must still be journaled.
        if matches!(status, Status::Passed | Status::Survived | Status::Failed)
            && selection.trim_ascii().is_empty()
        {
            return Err(invalid("completed report has an empty selection"));
        }
        let rows = fields
            .get("mutants")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("report requires a mutants array"))?;
        let checks = foundation_checks(
            fields
                .get("foundation_checks")
                .ok_or_else(|| invalid("missing foundation checks"))?,
        )?;
        let coverage_rows = match fields.get("coverage") {
            Some(entry) => Some(
                entry
                    .as_array()
                    .ok_or_else(|| invalid("coverage must be an array"))?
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
            return Err(invalid(
                "aggregate tests report cannot be combined with coverage or mutation evidence",
            ));
        }
        let mut has_open = false;
        if let Some(items) = coverage_rows {
            for item in items {
                let passed = item
                    .get("passed")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| invalid("coverage row missing boolean passed field"))?;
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
            return Err(invalid(
                "reported status disagrees with the recorded evidence",
            ));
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
        self.check_entry(&tail, offset == 0)?;
        if matches!(tail.kind.as_str(), "run_finished" | "mutant_result") {
            return Err(invalid("run already finishing or finished"));
        }
        if offset != 0 {
            let (previous_offset, previous) = last_entry(&mut file, offset)?;
            self.check_entry(&previous, previous_offset == 0)?;
            if matches!(previous.kind.as_str(), "run_finished" | "mutant_result")
                || tail.sequence != next(previous.sequence)?
            {
                return Err(invalid(
                    "journal tail follows a terminal or discontinuous record",
                ));
            }
            if previous_offset != 0 {
                file.rewind()?;
                let mut header = String::new();
                BufReader::new(&file).read_line(&mut header)?;
                self.check_entry(&decode_entry(&header)?, true)?;
            }
        }
        Ok((file, next(tail.sequence)?))
    }

    /// Writes a single newline-terminated JSON record before releasing the caller’s lock.
    fn append(
        &self,
        file: &mut impl io::Write,
        sequence: u64,
        kind: &str,
        mutant: Option<&MutantId>,
        details: &Value,
    ) -> io::Result<()> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let entry = Entry {
            sequence,
            unix_millis: u64::try_from(elapsed.as_millis()).map_err(io::Error::other)?,
            run: self.identity.run.clone(),
            working_tree: self.identity.working_tree.clone(),
            kind: kind.to_owned(),
            mutant: mutant.cloned(),
            details: details.clone(),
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
        .ok_or_else(|| invalid("journal sequence exhausted"))
}

/// Return the last complete entry and its byte offset in the specified file prefix.
fn last_entry(file: &mut File, len: u64) -> io::Result<(u64, Entry)> {
    use core::num::NonZeroU64;
    use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};

    let mut end = len.checked_sub(1).ok_or_else(|| invalid("empty journal"))?;
    file.seek(SeekFrom::Start(end))?;
    let mut delimiter = [0];
    file.read_exact(&mut delimiter)?;
    if delimiter != *b"\n" {
        return Err(invalid("truncated journal entry"));
    }
    let mut buf = [0; 512];
    while let Some(remaining) = NonZeroU64::new(end) {
        let width = remaining.get().min(512);
        let start = end.abs_diff(width);
        file.seek(SeekFrom::Start(start))?;
        let block_len = usize::try_from(width).map_err(io::Error::other)?;
        let block = buf
            .get_mut(..block_len)
            .ok_or_else(|| invalid("invalid block length"))?;
        file.read_exact(block)?;
        if let Some(pos) = block.iter().rposition(|byte| *byte == b'\n') {
            let found = u64::try_from(pos).map_err(io::Error::other)?;
            end = start
                .checked_add(found)
                .and_then(|offset| offset.checked_add(1))
                .ok_or_else(|| invalid("offset overflow"))?;
            break;
        }
        end = start;
    }
    file.seek(SeekFrom::Start(end))?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line)?;
    Ok((end, decode_entry(&line)?))
}

#[cfg(test)]
mod proptests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
