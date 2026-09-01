//! The pinned nextest run-result stream (ARCHITECTURE Section 10.1).
//!
//! The default adapter accepts only cargo-nextest's experimental
//! `libtest-json-plus` format version `0.1`. The parser accounts for every
//! intended test and every intended suite before it permits a passing task.

#![expect(
    clippy::implicit_return,
    reason = "the parser uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the parser boundary from result to implementation"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible event accounting is intentionally expressed with `?`"
)]
#![expect(
    clippy::single_call_fn,
    reason = "named accounting steps keep the accepted result protocol reviewable"
)]
#![expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error type named Error per module"
)]
#![expect(
    clippy::missing_trait_methods,
    reason = "the provided Error defaults are correct for this leaf refusal"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring alloc for one collection adds no value"
)]
#![allow(
    clippy::missing_docs_in_private_items,
    reason = "private fields mirror the raw pinned schema or local event counters"
)]
#![expect(
    clippy::arithmetic_side_effects,
    reason = "event counts are bounded by the input slice and 16 MiB structured capture"
)]

use crate::contracts::inventory::{FilterOutcome, MismatchReason, TestInventory};
use crate::model::contract::{MAX_CONTRACT_TESTS, TestBinaryId, TestId};
use core::error;
use core::fmt;
use core::num::NonZeroU32;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// The only structured run-result format accepted from the pinned runner.
pub const SUPPORTED_FORMAT: &str = "0.1";

/// The greatest exact union a default task can contain: one bounded unit set
/// and one bounded property set.
pub const MAX_RUN_TESTS: usize = MAX_CONTRACT_TESTS * 2;

/// One fully accounted runner result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunResult {
    passed: u32,
    failed: u32,
    skipped: u32,
}

impl RunResult {
    /// The number of intended tests that passed.
    #[inline]
    #[must_use]
    pub const fn passed(self) -> u32 {
        self.passed
    }

    /// The number of intended tests that failed.
    #[inline]
    #[must_use]
    pub const fn failed(self) -> u32 {
        self.failed
    }

    /// The number of intended tests that the runner skipped.
    #[inline]
    #[must_use]
    pub const fn skipped(self) -> u32 {
        self.skipped
    }

    /// The constructively non-zero skipped count, when any required test was
    /// skipped.
    #[inline]
    #[must_use]
    pub const fn skipped_nonzero(self) -> Option<NonZeroU32> {
        NonZeroU32::new(self.skipped)
    }
}

/// One refusal while reading the runner's result stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    detail: String,
}

impl Error {
    /// The stable refusal detail.
    #[inline]
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the nextest result stream is unproven: {}", self.detail)
    }
}

impl error::Error for Error {}

/// Parses and accounts for one pinned nextest result stream.
///
/// # Errors
///
/// Returns an error unless every intended test and suite has exactly one
/// complete, internally consistent result. Test events outside the intended
/// set are accepted only when the exact relisted inventory proves that the
/// named test is an ignored mismatch and the event cannot represent execution.
#[inline]
pub fn parse(
    jsonl: &str,
    intended: &[&TestId],
    inventory: &TestInventory,
) -> Result<RunResult, Error> {
    let expected = Expected::new(intended, inventory)?;
    let mut accounting = Accounting::new(expected);
    if jsonl.is_empty() {
        return Err(refusal("the stream is empty"));
    }
    for (offset, line) in jsonl.lines().enumerate() {
        let number = offset + 1;
        if line.is_empty() {
            return Err(refusal(format!("line {number} is empty")));
        }
        let event: RawLine = serde_json::from_str(line).map_err(|source| {
            refusal(format!("line {number} does not match format 0.1: {source}"))
        })?;
        accounting.record(event)?;
    }
    accounting.finish()
}

/// Builds one stable refusal.
fn refusal(detail: impl Into<String>) -> Error {
    Error {
        detail: detail.into(),
    }
}

/// The expected event identities derived from the already-verified selection.
struct Expected {
    tests: BTreeMap<String, ExpectedTest>,
    filtered_ignored: BTreeMap<String, ExpectedIgnored>,
    suites: BTreeMap<SuiteKey, ExpectedSuite>,
}

impl Expected {
    /// Builds the two expected multisets from the selected and relisted facts.
    fn new(intended: &[&TestId], inventory: &TestInventory) -> Result<Self, Error> {
        if intended.is_empty() {
            return Err(refusal("the intended test set is empty"));
        }
        if intended.len() > MAX_RUN_TESTS {
            return Err(refusal(format!(
                "the intended test set contains {} tests, above the default-task bound of {MAX_RUN_TESTS}",
                intended.len()
            )));
        }
        let mut tests: BTreeMap<String, ExpectedTest> = BTreeMap::new();
        let mut suites: BTreeMap<SuiteKey, ExpectedSuite> = BTreeMap::new();
        for test in intended {
            let suite = SuiteKey::from_test(test);
            suites.entry(suite.clone()).or_default().selected += 1;
            let name = emitted_name(test);
            match tests.get_mut(&name) {
                Some(expected) => {
                    if expected.binary != test.binary {
                        return Err(refusal(format!(
                            "selected tests map the result name {name:?} to more than one binary"
                        )));
                    }
                    expected.count += 1;
                }
                None => {
                    tests.insert(
                        name,
                        ExpectedTest {
                            binary: test.binary.clone(),
                            suite,
                            count: 1,
                        },
                    );
                }
            }
        }
        let mut ignored = BTreeMap::new();
        for entry in inventory.entries().iter().filter(|entry| {
            entry.ignored
                && matches!(
                    entry.filter,
                    FilterOutcome::Mismatch {
                        reason: MismatchReason::Ignored
                    }
                )
        }) {
            let name = emitted_name(&entry.id);
            if tests
                .get(&name)
                .is_some_and(|selected| selected.binary != entry.id.binary)
            {
                return Err(refusal(format!(
                    "selected and filtered ignored binaries share ambiguous result name {name:?}"
                )));
            }
            if !intended
                .iter()
                .any(|selected| selected.binary == entry.id.binary)
            {
                continue;
            }
            let suite = SuiteKey::from_test(&entry.id);
            if tests.contains_key(&name) {
                return Err(refusal(format!(
                    "test {name:?} is both intended and filtered as ignored"
                )));
            }
            ignored.insert(
                name,
                ExpectedIgnored {
                    suite: suite.clone(),
                },
            );
            suites.entry(suite).or_default().filtered_ignored += 1;
        }
        Ok(Self {
            tests,
            filtered_ignored: ignored,
            suites,
        })
    }
}

/// One selected test's expected suite and multiplicity.
#[derive(Debug)]
struct ExpectedTest {
    binary: TestBinaryId,
    suite: SuiteKey,
    count: u32,
}

/// One filtered ignored test's inventory-proven suite.
#[derive(Debug)]
struct ExpectedIgnored {
    suite: SuiteKey,
}

/// One suite's intended and inventory-proven filtered-ignored population.
#[derive(Debug, Default, Clone, Copy)]
struct ExpectedSuite {
    selected: u32,
    filtered_ignored: u32,
}

/// The name cargo-nextest 0.9.122 emits for one test event.
fn emitted_name(test: &TestId) -> String {
    format!(
        "{}::{}${}",
        test.binary.package.text(),
        test.binary.target.text(),
        test.name
    )
}

/// The suite identity carried by `libtest-json-plus` events.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SuiteKey {
    package: String,
    binary: String,
    kind: String,
}

impl SuiteKey {
    /// Projects one intended test to the runner's suite metadata.
    fn from_test(test: &TestId) -> Self {
        Self {
            package: test.binary.package.text().to_owned(),
            binary: test.binary.target.text().to_owned(),
            kind: test.binary.kind.name().to_owned(),
        }
    }

    /// Projects one raw suite event to its identity.
    fn from_raw(raw: RawNextest) -> Self {
        Self {
            package: raw.crate_name,
            binary: raw.test_binary,
            kind: raw.kind,
        }
    }
}

impl fmt::Display for SuiteKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}::{} ({})", self.package, self.binary, self.kind)
    }
}

/// One test name's multiset accounting.
#[derive(Debug, Clone)]
struct TestEvents {
    suite: SuiteKey,
    expected: u32,
    started: u32,
    passed: u32,
    failed: u32,
    skipped: u32,
}

impl TestEvents {
    /// Starts one expected name's accounting.
    const fn new(suite: SuiteKey, expected: u32) -> Self {
        Self {
            suite,
            expected,
            started: 0,
            passed: 0,
            failed: 0,
            skipped: 0,
        }
    }

    /// The number of terminal events already observed.
    const fn terminal(&self) -> u32 {
        self.passed + self.failed + self.skipped
    }
}

/// Global lifecycle events for one inventory-proven filtered ignored test.
#[derive(Debug)]
struct IgnoredEvents {
    suite: SuiteKey,
    skipped: bool,
}

impl IgnoredEvents {
    /// Starts one filtered ignored lifecycle counter.
    const fn new(suite: SuiteKey) -> Self {
        Self {
            suite,
            skipped: false,
        }
    }
}

/// One suite's paired start and aggregate summaries.
#[derive(Debug)]
struct SuiteEvents {
    selected: u64,
    filtered_ignored: u64,
    active: Option<SuiteSession>,
}

/// One suite start/summary pair's exact observed lifecycle.
#[derive(Debug, Default)]
struct SuiteSession {
    started: u64,
    selected_passed: u64,
    selected_failed: u64,
    selected_skipped: u64,
    filtered_started: BTreeSet<String>,
}

impl SuiteSession {
    /// Starts one suite session with the inventory-proven population.
    const fn new(started: u64) -> Self {
        Self {
            started,
            selected_passed: 0,
            selected_failed: 0,
            selected_skipped: 0,
            filtered_started: BTreeSet::new(),
        }
    }

    /// Records one selected test event in this suite session.
    const fn record_selected(&mut self, outcome: TestOutcome) {
        match outcome {
            TestOutcome::Started => {}
            TestOutcome::Passed => self.selected_passed += 1,
            TestOutcome::Failed => self.selected_failed += 1,
            TestOutcome::Skipped => self.selected_skipped += 1,
        }
    }

    /// Records one filtered ignored start in this suite interval.
    fn record_filtered_start(&mut self, name: &str) -> Result<(), Error> {
        if !self.filtered_started.insert(name.to_owned()) {
            return Err(refusal(format!(
                "filtered ignored test {name:?} produced more than one start in one suite interval"
            )));
        }
        Ok(())
    }

    /// Consumes one filtered ignored start from this suite interval.
    fn record_filtered_terminal(&mut self, name: &str) -> Result<(), Error> {
        if !self.filtered_started.remove(name) {
            return Err(refusal(format!(
                "filtered ignored test {name:?} reached an ignored event before an unmatched start in this suite interval"
            )));
        }
        Ok(())
    }
}

impl SuiteEvents {
    /// Starts accounting for one expected suite identity.
    fn new(expected: ExpectedSuite) -> Self {
        Self {
            selected: u64::from(expected.selected),
            filtered_ignored: u64::from(expected.filtered_ignored),
            active: None,
        }
    }
}

/// Mutable accounting for one complete stream.
struct Accounting {
    tests: BTreeMap<String, TestEvents>,
    filtered_ignored: BTreeMap<String, IgnoredEvents>,
    suites: BTreeMap<SuiteKey, SuiteEvents>,
}

impl Accounting {
    /// Seeds every counter from the intended identities.
    fn new(expected: Expected) -> Self {
        let tests = expected
            .tests
            .into_iter()
            .map(|(name, expected_test)| {
                (
                    name,
                    TestEvents::new(expected_test.suite, expected_test.count),
                )
            })
            .collect();
        let suites = expected
            .suites
            .into_iter()
            .map(|(suite, counts)| (suite, SuiteEvents::new(counts)))
            .collect();
        Self {
            tests,
            filtered_ignored: expected
                .filtered_ignored
                .into_iter()
                .map(|(name, ignored)| (name, IgnoredEvents::new(ignored.suite)))
                .collect(),
            suites,
        }
    }

    /// Records one parsed event.
    fn record(&mut self, line: RawLine) -> Result<(), Error> {
        match line {
            RawLine::Test(test) => self.record_test(test),
            RawLine::Suite(suite) => self.record_suite(suite),
        }
    }

    /// Records one exact test lifecycle event.
    fn record_test(&mut self, event: RawTestEvent) -> Result<(), Error> {
        let (name, outcome) = match event {
            RawTestEvent::Started { name } => (name, TestOutcome::Started),
            RawTestEvent::Ok { name, exec_time } => {
                duration(exec_time, "test")?;
                (name, TestOutcome::Passed)
            }
            RawTestEvent::Failed {
                name,
                exec_time,
                stdout,
                reason,
            } => {
                duration(exec_time, "test")?;
                if stdout.is_some() && reason.is_some() {
                    return Err(refusal(format!(
                        "failed test {name:?} reports both captured output and a timeout reason"
                    )));
                }
                (name, TestOutcome::Failed)
            }
            RawTestEvent::Ignored { name } => (name, TestOutcome::Skipped),
        };
        if let Some(events) = self.tests.get_mut(&name) {
            let suite = events.suite.clone();
            match outcome {
                TestOutcome::Started => {
                    events.started = next_start(events.started, events.expected, &name)?;
                }
                TestOutcome::Passed => {
                    require_started(events, &name)?;
                    events.passed += 1;
                }
                TestOutcome::Failed => {
                    require_started(events, &name)?;
                    events.failed += 1;
                }
                TestOutcome::Skipped => {
                    require_started(events, &name)?;
                    events.skipped += 1;
                }
            }
            self.active_session_mut(&suite)?.record_selected(outcome);
            return Ok(());
        }
        let ignored = self
            .filtered_ignored
            .get_mut(&name)
            .ok_or_else(|| refusal(format!("test event names unexpected test {name:?}")))?;
        let suite = ignored.suite.clone();
        match outcome {
            TestOutcome::Started => self
                .active_session_mut(&suite)?
                .record_filtered_start(&name),
            TestOutcome::Skipped => {
                if ignored.skipped {
                    return Err(refusal(format!(
                        "filtered ignored test {name:?} reported more than one ignored terminal"
                    )));
                }
                ignored.skipped = true;
                self.active_session_mut(&suite)?
                    .record_filtered_terminal(&name)?;
                Ok(())
            }
            TestOutcome::Passed | TestOutcome::Failed => Err(refusal(format!(
                "filtered ignored test {name:?} reports execution"
            ))),
        }
    }

    /// Records one exact suite lifecycle event.
    fn record_suite(&mut self, event: RawSuiteEvent) -> Result<(), Error> {
        match event {
            RawSuiteEvent::Started {
                test_count,
                nextest,
            } => {
                let key = SuiteKey::from_raw(nextest);
                let events = self.suite_mut(&key)?;
                let expected = events.selected + events.filtered_ignored;
                if test_count != expected {
                    return Err(refusal(format!(
                        "suite {key} started {test_count} tests but the relisted inventory proves {expected}"
                    )));
                }
                if events
                    .active
                    .replace(SuiteSession::new(test_count))
                    .is_some()
                {
                    return Err(refusal(format!(
                        "suite {key} started before its preceding session finished"
                    )));
                }
            }
            RawSuiteEvent::Ok { summary } => self.finish_suite(summary, false)?,
            RawSuiteEvent::Failed { summary } => self.finish_suite(summary, true)?,
        }
        Ok(())
    }

    /// Resolves one raw suite identity only within the expected set.
    fn suite_mut(&mut self, key: &SuiteKey) -> Result<&mut SuiteEvents, Error> {
        self.suites
            .get_mut(key)
            .ok_or_else(|| refusal(format!("the stream names unexpected suite {key}")))
    }

    /// Resolves the active session for one expected suite.
    fn active_session_mut(&mut self, key: &SuiteKey) -> Result<&mut SuiteSession, Error> {
        self.suites
            .get_mut(key)
            .and_then(|events| events.active.as_mut())
            .ok_or_else(|| {
                refusal(format!(
                    "test event for suite {key} arrived outside a session"
                ))
            })
    }

    /// Validates and records one suite summary.
    fn finish_suite(&mut self, raw: RawSuiteSummary, failed_event: bool) -> Result<(), Error> {
        duration(raw.exec_time, "suite")?;
        if raw.measured != 0 {
            return Err(refusal(format!(
                "suite {} reports {} measured benchmarks",
                SuiteKey::from_raw(raw.nextest.clone()),
                raw.measured
            )));
        }
        if failed_event != (raw.failed > 0) {
            return Err(refusal(format!(
                "suite {} event disagrees with its failed count {}",
                SuiteKey::from_raw(raw.nextest.clone()),
                raw.failed
            )));
        }
        let key = SuiteKey::from_raw(raw.nextest);
        let events = self.suite_mut(&key)?;
        let session = events
            .active
            .take()
            .ok_or_else(|| refusal(format!("suite {key} finished before it started")))?;
        let total = raw
            .passed
            .checked_add(raw.failed)
            .and_then(|count| count.checked_add(raw.ignored))
            .ok_or_else(|| refusal(format!("suite {key} result count exceeded u64")))?;
        if total > session.started {
            return Err(refusal(format!(
                "suite {key} started {} tests but summarized {total} results",
                session.started
            )));
        }
        if raw.ignored < events.filtered_ignored {
            return Err(refusal(format!(
                "suite {key} reports {} ignored tests below the {} inventory-proven filtered ignored tests",
                raw.ignored, events.filtered_ignored
            )));
        }
        if raw.passed != session.selected_passed
            || raw.failed != session.selected_failed
            || raw.ignored != events.filtered_ignored + session.selected_skipped
        {
            return Err(refusal(format!(
                "suite {key} summary reports {} passed, {} failed, and {} ignored, but this session observed {} passed, {} failed, and {} selected ignored with {} inventory-proven filtered ignored",
                raw.passed,
                raw.failed,
                raw.ignored,
                session.selected_passed,
                session.selected_failed,
                session.selected_skipped,
                events.filtered_ignored
            )));
        }
        Ok(())
    }

    /// Closes all test and suite accounting into one verdict input.
    fn finish(self) -> Result<RunResult, Error> {
        let mut result = RunResult {
            passed: 0,
            failed: 0,
            skipped: 0,
        };
        for (name, events) in self.tests {
            let terminal = events.terminal();
            if events.started != events.expected || terminal != events.expected {
                return Err(refusal(format!(
                    "test {name:?} expected {} events but observed {} starts and {terminal} terminals",
                    events.expected, events.started
                )));
            }
            result.passed += events.passed;
            result.failed += events.failed;
            result.skipped += events.skipped;
        }
        for (key, events) in self.suites {
            if events.active.is_some() {
                return Err(refusal(format!("suite {key} never finished")));
            }
        }
        Ok(result)
    }
}

/// Requires a terminal event to have one unmatched start.
fn require_started(events: &TestEvents, name: &str) -> Result<(), Error> {
    if events.terminal() < events.started {
        return Ok(());
    }
    Err(refusal(format!(
        "test {name:?} reached a terminal event before an unmatched start"
    )))
}

/// Adds one start event while enforcing its expected multiplicity.
fn next_start(current: u32, expected: u32, name: &str) -> Result<u32, Error> {
    let next = current + 1;
    if next > expected {
        return Err(refusal(format!(
            "test {name:?} produced {next} started events; expected {expected}"
        )));
    }
    Ok(next)
}

/// Requires a non-negative structured duration.
fn duration(seconds: f64, domain: &str) -> Result<(), Error> {
    if seconds.is_sign_negative() {
        return Err(refusal(format!(
            "the {domain} event reports negative execution time {seconds}"
        )));
    }
    Ok(())
}

/// One raw JSONL event.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum RawLine {
    /// One suite lifecycle event.
    Suite(RawSuiteEvent),
    /// One test lifecycle event.
    Test(RawTestEvent),
}

/// One raw test event in format 0.1.
#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase", deny_unknown_fields)]
enum RawTestEvent {
    /// A test started.
    Started { name: String },
    /// A test passed.
    Ok { name: String, exec_time: f64 },
    /// A test failed. Pinned nextest emits either captured output, a timeout
    /// reason, or neither for the remaining supported failure forms.
    Failed {
        name: String,
        exec_time: f64,
        #[serde(default)]
        stdout: Option<String>,
        #[serde(default)]
        reason: Option<String>,
    },
    /// A selected required test was skipped because it carries `#[ignore]`.
    Ignored { name: String },
}

/// One raw suite event in format 0.1.
#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase", deny_unknown_fields)]
enum RawSuiteEvent {
    /// A suite started.
    Started {
        test_count: u64,
        nextest: RawNextest,
    },
    /// A suite finished without a failed test.
    Ok {
        #[serde(flatten)]
        summary: RawSuiteSummary,
    },
    /// A suite finished with at least one failed test.
    Failed {
        #[serde(flatten)]
        summary: RawSuiteSummary,
    },
}

/// The common fields of a suite summary.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSuiteSummary {
    passed: u64,
    failed: u64,
    ignored: u64,
    measured: u64,
    #[serde(rename = "filtered_out")]
    _filtered_out: u64,
    exec_time: f64,
    nextest: RawNextest,
}

/// The exact nextest extension that distinguishes suites.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNextest {
    #[serde(rename = "crate")]
    crate_name: String,
    test_binary: String,
    kind: String,
}

/// One test-event transition.
#[derive(Debug, Clone, Copy)]
enum TestOutcome {
    Started,
    Passed,
    Failed,
    Skipped,
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the fixture refusal"
)]
mod tests {
    use super::{Error, MAX_RUN_TESTS, RunResult, parse as parse_result};
    use crate::contracts::inventory::{self, SUPPORTED_RUNNER, TestInventory};
    use crate::model::contract::{BinaryKind, RunnerBinaryId, TestBinaryId, TestId, TestName};
    use crate::model::function::{PackageName, TargetName};
    use crate::model::repository::Version;
    use core::num::NonZeroU32;

    fn test(name: &str) -> TestId {
        test_in("alpha", name)
    }

    fn test_in(binary: &str, name: &str) -> TestId {
        test_in_kind(binary, name, BinaryKind::Library)
    }

    fn test_in_kind(binary: &str, name: &str, kind: BinaryKind) -> TestId {
        let runner_id = if kind == BinaryKind::Library {
            binary.to_owned()
        } else {
            format!("{binary}::bin/{binary}")
        };
        TestId {
            binary: TestBinaryId {
                package: PackageName::parse(binary).expect("the package must parse"),
                target: TargetName::parse(binary).expect("the target must parse"),
                kind,
                runner_id: RunnerBinaryId::parse(&runner_id).expect("the binary ID must parse"),
            },
            name: TestName::parse(name).expect("the test name must parse"),
        }
    }

    pub(super) fn intended() -> Vec<TestId> {
        vec![test("tests::double::one"), test("tests::double::two")]
    }

    fn inventory(document: &str) -> TestInventory {
        let runner = Version::parse(SUPPORTED_RUNNER).expect("the pinned runner must parse");
        inventory::parse(document, &runner).expect("the inventory fixture must parse")
    }

    fn selected_inventory() -> TestInventory {
        inventory(
            r#"{"test-count":2,"rust-suites":{"alpha":{"package-name":"alpha",
            "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed",
            "testcases":{"tests::double::one":{"ignored":false,"filter-match":{"status":"matches"}},
            "tests::double::two":{"ignored":false,"filter-match":{"status":"matches"}}}}}}"#,
        )
    }

    pub(super) fn filtered_inventory() -> TestInventory {
        inventory(
            r#"{"test-count":3,"rust-suites":{"alpha":{"package-name":"alpha",
            "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed",
            "testcases":{"tests::double::one":{"ignored":false,"filter-match":{"status":"matches"}},
            "tests::double::two":{"ignored":false,"filter-match":{"status":"matches"}},
            "tests::isolated::child":{"ignored":true,
            "filter-match":{"status":"mismatch","reason":"ignored"}}}}}}"#,
        )
    }

    fn selected_identity_filtered_inventory() -> TestInventory {
        inventory(
            r#"{"test-count":2,"rust-suites":{"alpha":{"package-name":"alpha",
            "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed",
            "testcases":{"tests::double::one":{"ignored":true,
            "filter-match":{"status":"mismatch","reason":"ignored"}},
            "tests::double::two":{"ignored":false,"filter-match":{"status":"matches"}}}}}}"#,
        )
    }

    pub(super) fn foreign_filtered_inventory() -> TestInventory {
        inventory(
            r#"{"test-count":3,"rust-suites":{"alpha":{"package-name":"alpha",
            "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed",
            "testcases":{"tests::double::one":{"ignored":false,"filter-match":{"status":"matches"}},
            "tests::double::two":{"ignored":false,"filter-match":{"status":"matches"}}}},
            "beta":{"package-name":"beta","binary-id":"beta","binary-name":"beta",
            "kind":"lib","status":"listed","testcases":{"tests::isolated::child":{
            "ignored":true,"filter-match":{"status":"mismatch","reason":"ignored"}}}}}}"#,
        )
    }

    pub(super) fn ambiguous_filtered_inventory() -> TestInventory {
        inventory(
            r#"{"test-count":3,"rust-suites":{"alpha":{"package-name":"alpha",
            "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed",
            "testcases":{"tests::double::one":{"ignored":false,"filter-match":{"status":"matches"}},
            "tests::double::two":{"ignored":false,"filter-match":{"status":"matches"}}}},
            "alpha::bin/alpha":{"package-name":"alpha","binary-id":"alpha::bin/alpha",
            "binary-name":"alpha","kind":"bin","status":"listed","testcases":{
            "tests::double::one":{"ignored":true,
            "filter-match":{"status":"mismatch","reason":"ignored"}}}}}}"#,
        )
    }

    pub(super) fn unproven_filtered_inventory(ignored: bool, reason: &str) -> TestInventory {
        inventory(&format!(
            r#"{{"test-count":3,"rust-suites":{{"alpha":{{"package-name":"alpha",
            "binary-id":"alpha","binary-name":"alpha","kind":"lib","status":"listed",
            "testcases":{{"tests::double::one":{{"ignored":false,
            "filter-match":{{"status":"matches"}}}},"tests::double::two":{{"ignored":false,
            "filter-match":{{"status":"matches"}}}},"tests::isolated::child":{{
            "ignored":{ignored},"filter-match":{{"status":"mismatch",
            "reason":"{reason}"}}}}}}}}}}}}"#,
        ))
    }

    pub(super) fn parse(jsonl: &str, intended: &[&TestId]) -> Result<RunResult, Error> {
        parse_result(jsonl, intended, &selected_inventory())
    }

    pub(super) fn parse_filtered(jsonl: &str, intended: &[&TestId]) -> Result<RunResult, Error> {
        parse_result(jsonl, intended, &filtered_inventory())
    }

    pub(super) fn passing_stream() -> String {
        [
            r#"{"type":"suite","event":"started","test_count":2,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::one"}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::two"}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::one","exec_time":0.01}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::two","exec_time":0.02}"#,
            r#"{"type":"suite","event":"ok","passed":2,"failed":0,"ignored":0,"measured":0,"filtered_out":7,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
        ]
        .join("\n")
    }

    fn failing_stream() -> String {
        passing_stream()
            .replace(
                r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::one","exec_time":0.01}"#,
                r#"{"type":"test","event":"failed","name":"alpha::alpha$tests::double::one","exec_time":0.01,"stdout":"assertion failed"}"#,
            )
            .replace(
                r#"{"type":"suite","event":"ok","passed":2,"failed":0,"ignored":0,"measured":0,"filtered_out":7,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                r#"{"type":"suite","event":"failed","passed":1,"failed":1,"ignored":0,"measured":0,"filtered_out":7,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            )
    }

    fn skipped_stream() -> String {
        passing_stream()
            .replace(
                r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::one","exec_time":0.01}"#,
                r#"{"type":"test","event":"ignored","name":"alpha::alpha$tests::double::one"}"#,
            )
            .replace(
                r#"{"type":"suite","event":"ok","passed":2,"failed":0,"ignored":0,"measured":0,"filtered_out":7,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":1,"measured":0,"filtered_out":7,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            )
    }

    pub(super) fn filtered_ignored_stream(filtered_only_sessions: usize) -> String {
        let filtered_only = [
            r#"{"type":"suite","event":"started","test_count":3,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::isolated::child"}"#,
            r#"{"type":"suite","event":"ok","passed":0,"failed":0,"ignored":1,"measured":0,"filtered_out":2,"exec_time":0.0,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
        ];
        let selected = [
            r#"{"type":"suite","event":"started","test_count":3,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::isolated::child"}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::one"}"#,
            r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::two"}"#,
            r#"{"type":"test","event":"ignored","name":"alpha::alpha$tests::isolated::child"}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::one","exec_time":0.01}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::two","exec_time":0.02}"#,
            r#"{"type":"suite","event":"ok","passed":2,"failed":0,"ignored":1,"measured":0,"filtered_out":0,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
        ];
        filtered_only
            .into_iter()
            .cycle()
            .take(filtered_only.len() * filtered_only_sessions)
            .chain(selected)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn without(document: &str, line: &str) -> String {
        document
            .lines()
            .filter(|candidate| *candidate != line)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn duplicate(document: &str, line: &str) -> String {
        document.replacen(line, &format!("{line}\n{line}"), 1)
    }

    pub(in crate::contracts::nextest_result) mod parse {
        use super::*;

        /// Exercises every exact parser scenario in either stable order.
        pub(in crate::contracts::nextest_result) fn scenario_matrix(reverse: bool) -> usize {
            let mut scenarios: [fn(); 54] = [
                accepts_one_complete_passing_stream,
                accepts_one_complete_failing_stream,
                accepts_one_complete_skipped_stream,
                accepts_inventory_proven_filtered_ignored_events_across_suite_sessions,
                accepts_repeated_selected_identities_as_an_exact_multiset,
                refuses_one_identity_as_both_selected_and_filtered,
                ignores_filtered_ignored_inventory_from_an_unselected_binary,
                refuses_an_ambiguous_ignored_name_from_another_binary_kind,
                refuses_an_ambiguous_selected_name_from_another_binary_kind,
                refuses_execution_of_an_inventory_proven_filtered_ignored_test,
                refuses_failure_of_an_inventory_proven_filtered_ignored_test,
                refuses_a_filtered_ignored_terminal_before_its_session_start,
                refuses_more_than_one_filtered_ignored_terminal,
                refuses_filtered_ignored_starts_above_one_inventory_slot,
                refuses_a_filtered_ignored_start_outside_a_suite_interval,
                refuses_a_filtered_ignored_terminal_outside_a_suite_interval,
                refuses_selected_results_accounted_by_a_different_suite_session,
                accepts_selected_terminals_after_a_later_suite_marker,
                refuses_a_stream_missing_one_terminal_test_event,
                refuses_an_unexpected_test_event,
                refuses_an_empty_stream,
                refuses_an_empty_intended_set,
                refuses_an_oversized_intended_set,
                refuses_an_empty_jsonl_line,
                refuses_a_malformed_jsonl_line,
                ignores_entries_without_proven_ignored_mismatch_provenance,
                refuses_a_negative_passing_test_duration,
                refuses_a_negative_failing_test_duration,
                refuses_two_failure_payload_forms,
                accepts_a_timeout_failure_payload,
                refuses_a_duplicate_test_start,
                refuses_a_pass_before_its_test_starts,
                refuses_a_failure_before_its_test_starts,
                refuses_a_skip_before_its_test_starts,
                refuses_an_unexpected_suite_start,
                refuses_a_duplicate_suite_start,
                refuses_a_negative_suite_duration,
                refuses_measured_benchmarks,
                refuses_an_ok_suite_with_a_failed_count,
                refuses_a_failed_suite_without_a_failed_count,
                refuses_an_unexpected_suite_summary,
                refuses_a_suite_summary_before_its_start,
                refuses_overflowing_suite_result_counts,
                refuses_a_suite_start_count_that_disagrees_with_its_summary,
                refuses_a_suite_summary_above_its_started_population,
                refuses_a_suite_summary_below_its_filtered_ignored_population,
                refuses_a_failed_count_that_disagrees_after_passes_match,
                refuses_a_duplicate_suite_summary,
                refuses_a_suite_that_never_starts,
                refuses_a_suite_that_never_finishes,
                refuses_a_globally_missing_selected_lifecycle,
                refuses_a_missing_terminal_after_every_start,
                refuses_suite_pass_fail_totals_that_disagree_with_test_events,
                refuses_suite_ignored_totals_below_skipped_test_events,
            ];
            if reverse {
                scenarios.reverse();
            }
            let count = scenarios.len();
            for scenario in scenarios {
                scenario();
            }
            count
        }

        #[test]
        fn accepts_one_complete_passing_stream() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();

            let result = parse(&passing_stream(), &references)
                .expect("the exact complete stream must be accepted");

            assert_eq!(result.passed(), 2);
            assert_eq!(result.failed(), 0);
            assert_eq!(result.skipped(), 0);
            assert_eq!(result.skipped_nonzero(), None);
        }

        #[test]
        fn accepts_one_complete_failing_stream() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();

            let result = parse(&failing_stream(), &references)
                .expect("a fully accounted test failure is a parseable result");

            assert_eq!(result.failed(), 1);
        }

        #[test]
        fn accepts_one_complete_skipped_stream() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();

            let result = parse(&skipped_stream(), &references)
                .expect("a fully accounted skipped test is a parseable result");

            assert_eq!(result.skipped_nonzero().map(NonZeroU32::get), Some(1));
        }

        #[test]
        fn accepts_inventory_proven_filtered_ignored_events_across_suite_sessions() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();

            let result = parse_filtered(&filtered_ignored_stream(1), &references)
                .expect("inventory-proven filtered ignored events must not mask selected results");

            assert_eq!(result.passed(), 2);
            assert_eq!(result.failed(), 0);
            assert_eq!(result.skipped(), 0);
        }

        #[test]
        fn accepts_repeated_selected_identities_as_an_exact_multiset() {
            let repeated = test("tests::double::one");
            let references = [&repeated, &repeated];
            let document = passing_stream().replace("tests::double::two", "tests::double::one");

            let result = parse(&document, &references)
                .expect("a repeated intended identity must retain exact multiplicity");

            assert_eq!(result.passed(), 2);
        }

        #[test]
        fn refuses_one_identity_as_both_selected_and_filtered() {
            let selected = test("tests::double::one");

            let error = parse_result(
                &passing_stream(),
                &[&selected],
                &selected_identity_filtered_inventory(),
            )
            .expect_err("one identity cannot be selected and filtered ignored");

            assert!(error.detail().contains("both intended and filtered"));
        }

        #[test]
        fn ignores_filtered_ignored_inventory_from_an_unselected_binary() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();

            let result = parse_result(
                &passing_stream(),
                &references,
                &foreign_filtered_inventory(),
            )
            .expect("foreign ignored inventory cannot alter selected accounting");

            assert_eq!(result.passed(), 2);
        }

        #[test]
        fn refuses_an_ambiguous_ignored_name_from_another_binary_kind() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();

            let error = parse_result(
                &passing_stream(),
                &references,
                &ambiguous_filtered_inventory(),
            )
            .expect_err("one result name cannot identify two binary kinds");

            assert!(error.detail().contains("ambiguous result name"));
        }

        #[test]
        fn refuses_an_ambiguous_selected_name_from_another_binary_kind() {
            let library = test_in_kind("alpha", "tests::double::one", BinaryKind::Library);
            let binary = test_in_kind("alpha", "tests::double::one", BinaryKind::Binary);

            let error = parse_result(
                &passing_stream(),
                &[&library, &binary],
                &selected_inventory(),
            )
            .expect_err("one result name cannot identify two selected binary kinds");

            assert!(error.detail().contains("more than one binary"));
        }

        #[test]
        fn refuses_execution_of_an_inventory_proven_filtered_ignored_test() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = filtered_ignored_stream(1).replace(
            r#"{"type":"test","event":"ignored","name":"alpha::alpha$tests::isolated::child"}"#,
            r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::isolated::child","exec_time":0.0}"#,
        );

            let error = parse_filtered(&document, &references)
                .expect_err("a filtered ignored test cannot execute");

            assert!(error.detail().contains("reports execution"));
        }

        #[test]
        fn refuses_failure_of_an_inventory_proven_filtered_ignored_test() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = filtered_ignored_stream(1).replace(
                r#"{"type":"test","event":"ignored","name":"alpha::alpha$tests::isolated::child"}"#,
                r#"{"type":"test","event":"failed","name":"alpha::alpha$tests::isolated::child","exec_time":0.0,"stdout":"failure"}"#,
            );

            let error = parse_filtered(&document, &references)
                .expect_err("a filtered ignored test cannot fail after execution");

            assert!(error.detail().contains("reports execution"));
        }

        #[test]
        fn refuses_a_filtered_ignored_terminal_before_its_session_start() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let start =
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::isolated::child"}"#;
            let mut document = filtered_ignored_stream(1);
            let offset = document
                .rfind(start)
                .expect("the selected suite session must contain the later start");
            document.replace_range(offset..=(offset + start.len()), "");

            let error = parse_filtered(&document, &references)
                .expect_err("a filtered ignored terminal needs a session-local start");

            assert!(error.detail().contains("in this suite interval"));
        }

        #[test]
        fn refuses_more_than_one_filtered_ignored_terminal() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let terminal =
                r#"{"type":"test","event":"ignored","name":"alpha::alpha$tests::isolated::child"}"#;
            let document = duplicate(&filtered_ignored_stream(0), terminal);

            let error = parse_filtered(&document, &references)
                .expect_err("one filtered ignored inventory slot has one terminal");

            assert!(error.detail().contains("more than one ignored terminal"));
        }

        #[test]
        fn refuses_filtered_ignored_starts_above_one_inventory_slot() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let start =
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::isolated::child"}"#;
            let document = duplicate(&filtered_ignored_stream(0), start);

            let error = parse_filtered(&document, &references)
                .expect_err("one filtered ignored inventory slot cannot start twice");

            assert!(error.detail().contains("more than one start"));
        }

        #[test]
        fn refuses_a_filtered_ignored_start_outside_a_suite_interval() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document =
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::isolated::child"}"#;

            let error = parse_filtered(document, &references)
                .expect_err("a filtered ignored start needs an active suite interval");

            assert!(error.detail().contains("outside a session"));
        }

        #[test]
        fn refuses_a_filtered_ignored_terminal_outside_a_suite_interval() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document =
                r#"{"type":"test","event":"ignored","name":"alpha::alpha$tests::isolated::child"}"#;

            let error = parse_filtered(document, &references)
                .expect_err("a filtered ignored terminal needs an active suite interval");

            assert!(error.detail().contains("outside a session"));
        }

        #[test]
        fn refuses_selected_results_accounted_by_a_different_suite_session() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = [
                r#"{"type":"suite","event":"started","test_count":3,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::one"}"#,
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::two"}"#,
                r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::one","exec_time":0.01}"#,
                r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::two","exec_time":0.02}"#,
                r#"{"type":"suite","event":"ok","passed":0,"failed":0,"ignored":1,"measured":0,"filtered_out":2,"exec_time":0.0,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                r#"{"type":"suite","event":"started","test_count":3,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                r#"{"type":"suite","event":"ok","passed":2,"failed":0,"ignored":1,"measured":0,"filtered_out":0,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            ]
            .join("\n");

            let error = parse_filtered(&document, &references)
                .expect_err("one suite session cannot borrow another session's results");

            assert!(error.detail().contains("this session observed"));
        }

        #[test]
        fn accepts_selected_terminals_after_a_later_suite_marker() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = [
                r#"{"type":"suite","event":"started","test_count":3,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::isolated::child"}"#,
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::one"}"#,
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::two"}"#,
                r#"{"type":"suite","event":"ok","passed":0,"failed":0,"ignored":1,"measured":0,"filtered_out":2,"exec_time":0.0,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                r#"{"type":"suite","event":"started","test_count":3,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
                r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::one","exec_time":0.01}"#,
                r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::two","exec_time":0.02}"#,
                r#"{"type":"suite","event":"ok","passed":2,"failed":0,"ignored":1,"measured":0,"filtered_out":0,"exec_time":0.03,"nextest":{"crate":"alpha","test_binary":"alpha","kind":"lib"}}"#,
            ]
            .join("\n");

            let result = parse_filtered(&document, &references)
                .expect("selected terminals may cross suite marker intervals");

            assert_eq!(result.passed(), 2);
        }

        #[test]
        fn refuses_a_stream_missing_one_terminal_test_event() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = passing_stream().replace(
            &format!(
                "{}\n",
                r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::two","exec_time":0.02}"#
            ),
            "",
        );

            let error = parse(&document, &references)
                .expect_err("a missing terminal event must fail closed");

            assert!(error.detail().contains("this session observed"));
        }

        #[test]
        fn refuses_an_unexpected_test_event() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document =
                passing_stream().replace("tests::double::one", "tests::double::unexpected");

            let error = parse(&document, &references)
                .expect_err("an event outside the intended set must fail closed");

            assert!(error.detail().contains("unexpected"));
        }

        #[test]
        fn refuses_an_empty_stream() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();

            let error = parse("", &references).expect_err("an empty stream must fail closed");

            assert!(error.detail().contains("empty"));
        }

        #[test]
        fn refuses_an_empty_intended_set() {
            let references = Vec::new();

            let error = parse(&passing_stream(), &references)
                .expect_err("an empty intended set must fail closed");

            assert!(error.detail().contains("intended test set is empty"));
        }

        #[test]
        fn refuses_an_oversized_intended_set() {
            let repeated = test("tests::double::one");
            let tests = vec![repeated; MAX_RUN_TESTS + 1];
            let references: Vec<&TestId> = tests.iter().collect();

            let error = parse(&passing_stream(), &references)
                .expect_err("a default task above both contract-set bounds must fail closed");

            assert!(error.detail().contains("above the default-task bound"));
        }

        #[test]
        fn refuses_an_empty_jsonl_line() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = passing_stream().replacen('\n', "\n\n", 1);

            let error = parse(&document, &references).expect_err("a blank line must fail closed");

            assert!(error.detail().contains("line 2 is empty"));
        }

        #[test]
        fn refuses_a_malformed_jsonl_line() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = format!("{}\nnot-json", passing_stream());

            let error =
                parse(&document, &references).expect_err("a malformed event line must be refused");

            assert!(error.detail().contains("does not match format 0.1"));
        }

        #[test]
        fn ignores_entries_without_proven_ignored_mismatch_provenance() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();

            for inventory in [
                unproven_filtered_inventory(false, "ignored"),
                unproven_filtered_inventory(true, "expression"),
            ] {
                let result = parse_result(&passing_stream(), &references, &inventory)
                    .expect("unproven ignored candidates must remain outside accounting");

                assert_eq!(result.passed(), 2);
            }
        }

        #[test]
        fn refuses_a_negative_passing_test_duration() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document =
                passing_stream().replacen("\"exec_time\":0.01", "\"exec_time\":-0.01", 1);

            let error = parse(&document, &references)
                .expect_err("a negative passing-test duration must fail closed");

            assert!(error.detail().contains("negative execution time"));
        }

        #[test]
        fn refuses_a_negative_failing_test_duration() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document =
                failing_stream().replacen("\"exec_time\":0.01", "\"exec_time\":-0.01", 1);

            let error = parse(&document, &references)
                .expect_err("a negative failing-test duration must fail closed");

            assert!(error.detail().contains("negative execution time"));
        }

        #[test]
        fn refuses_two_failure_payload_forms() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = failing_stream().replace(
                "\"stdout\":\"assertion failed\"",
                "\"stdout\":\"assertion failed\",\"reason\":\"time limit exceeded\"",
            );

            let error = parse(&document, &references)
                .expect_err("one failure cannot report two incompatible payload forms");

            assert!(error.detail().contains("both captured output"));
        }

        #[test]
        fn accepts_a_timeout_failure_payload() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = failing_stream().replace(
                "\"stdout\":\"assertion failed\"",
                "\"reason\":\"time limit exceeded\"",
            );

            let result = parse(&document, &references)
                .expect("one timeout reason must be a valid failure payload");

            assert_eq!(result.failed(), 1);
        }

        #[test]
        fn refuses_a_duplicate_test_start() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let line =
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::one"}"#;
            let document = duplicate(&passing_stream(), line);

            let error =
                parse(&document, &references).expect_err("one selected test cannot start twice");

            assert!(error.detail().contains("produced 2 started events"));
        }

        #[test]
        fn refuses_a_pass_before_its_test_starts() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let start =
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::one"}"#;
            let document = without(&passing_stream(), start);

            let error = parse(&document, &references)
                .expect_err("a passing terminal event needs an unmatched start");

            assert!(error.detail().contains("before an unmatched start"));
        }

        #[test]
        fn refuses_a_failure_before_its_test_starts() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let start =
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::one"}"#;
            let document = without(&failing_stream(), start);

            let error = parse(&document, &references)
                .expect_err("a failing terminal event needs an unmatched start");

            assert!(error.detail().contains("before an unmatched start"));
        }

        #[test]
        fn refuses_a_skip_before_its_test_starts() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let start =
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::one"}"#;
            let document = without(&skipped_stream(), start);

            let error = parse(&document, &references)
                .expect_err("a skipped terminal event needs an unmatched start");

            assert!(error.detail().contains("before an unmatched start"));
        }

        #[test]
        fn refuses_an_unexpected_suite_start() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document =
                passing_stream().replacen("\"crate\":\"alpha\"", "\"crate\":\"unexpected\"", 1);

            let error = parse(&document, &references)
                .expect_err("a suite outside the intended selection must fail closed");

            assert!(error.detail().contains("unexpected suite"));
        }

        #[test]
        fn refuses_a_duplicate_suite_start() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let line = passing_stream()
                .lines()
                .next()
                .expect("the suite start must exist")
                .to_owned();
            let document = duplicate(&passing_stream(), &line);

            let error =
                parse(&document, &references).expect_err("one selected suite cannot start twice");

            assert!(error.detail().contains("preceding session finished"));
        }

        #[test]
        fn refuses_a_negative_suite_duration() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = passing_stream().replace("\"exec_time\":0.03", "\"exec_time\":-0.03");

            let error = parse(&document, &references)
                .expect_err("a negative suite duration must fail closed");

            assert!(error.detail().contains("negative execution time"));
        }

        #[test]
        fn refuses_measured_benchmarks() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = passing_stream().replace("\"measured\":0", "\"measured\":1");

            let error = parse(&document, &references)
                .expect_err("the default test protocol cannot contain benchmarks");

            assert!(error.detail().contains("measured benchmarks"));
        }

        #[test]
        fn refuses_an_ok_suite_with_a_failed_count() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document =
                passing_stream().replace("\"passed\":2,\"failed\":0", "\"passed\":1,\"failed\":1");

            let error = parse(&document, &references)
                .expect_err("an ok suite event cannot report failures");

            assert!(error.detail().contains("event disagrees"));
        }

        #[test]
        fn refuses_a_failed_suite_without_a_failed_count() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = passing_stream().replace(
                "\"type\":\"suite\",\"event\":\"ok\",\"passed\":2",
                "\"type\":\"suite\",\"event\":\"failed\",\"passed\":2",
            );

            let error = parse(&document, &references)
                .expect_err("a failed suite event must report a failure");

            assert!(error.detail().contains("event disagrees"));
        }

        #[test]
        fn refuses_an_unexpected_suite_summary() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let summary = passing_stream()
                .lines()
                .next_back()
                .expect("the suite summary must exist")
                .to_owned();
            let unexpected = summary.replace("\"crate\":\"alpha\"", "\"crate\":\"unexpected\"");
            let document = passing_stream().replace(&summary, &unexpected);

            let error = parse(&document, &references)
                .expect_err("a summary outside the intended suites must fail closed");

            assert!(error.detail().contains("unexpected suite"));
        }

        #[test]
        fn refuses_a_suite_summary_before_its_start() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let start = passing_stream()
                .lines()
                .next()
                .expect("the suite start must exist")
                .to_owned();
            let without_start = without(&passing_stream(), &start);
            let document = without_start
                .lines()
                .filter(|line| !line.contains("\"type\":\"test\""))
                .collect::<Vec<_>>()
                .join("\n");

            let error = parse(&document, &references)
                .expect_err("a suite summary needs one preceding start");

            assert!(error.detail().contains("finished before it started"));
        }

        #[test]
        fn refuses_overflowing_suite_result_counts() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = passing_stream().replace(
                "\"event\":\"ok\",\"passed\":2,\"failed\":0",
                "\"event\":\"failed\",\"passed\":18446744073709551615,\"failed\":1",
            );

            let error = parse(&document, &references)
                .expect_err("suite result counts cannot overflow their carrier");

            assert!(error.detail().contains("result count exceeded"));
        }

        #[test]
        fn refuses_a_suite_start_count_that_disagrees_with_its_summary() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = passing_stream().replacen("\"test_count\":2", "\"test_count\":3", 1);

            let error = parse(&document, &references)
                .expect_err("suite start and summary counts must agree");

            assert!(error.detail().contains("relisted inventory proves 2"));
        }

        #[test]
        fn refuses_a_suite_summary_above_its_started_population() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = passing_stream().replace(
                "\"passed\":2,\"failed\":0,\"ignored\":0",
                "\"passed\":3,\"failed\":0,\"ignored\":0",
            );

            let error = parse(&document, &references)
                .expect_err("a summary cannot exceed the suite start population");

            assert!(error.detail().contains("summarized 3 results"));
        }

        #[test]
        fn refuses_a_suite_summary_below_its_filtered_ignored_population() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = filtered_ignored_stream(0).replace("\"ignored\":1", "\"ignored\":0");

            let error = parse_filtered(&document, &references)
                .expect_err("a summary must retain every filtered ignored slot");

            assert!(error.detail().contains("inventory-proven filtered ignored"));
        }

        #[test]
        fn refuses_a_failed_count_that_disagrees_after_passes_match() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = failing_stream().replace(
                "\"type\":\"suite\",\"event\":\"failed\",\"passed\":1,\"failed\":1",
                "\"type\":\"suite\",\"event\":\"ok\",\"passed\":1,\"failed\":0",
            );

            let error = parse(&document, &references)
                .expect_err("a matching pass count cannot hide a failed-count mismatch");

            assert!(error.detail().contains("this session observed"));
        }

        #[test]
        fn refuses_a_duplicate_suite_summary() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let summary = passing_stream()
                .lines()
                .next_back()
                .expect("the suite summary must exist")
                .to_owned();
            let document = duplicate(&passing_stream(), &summary);

            let error =
                parse(&document, &references).expect_err("one selected suite cannot finish twice");

            assert!(error.detail().contains("finished before it started"));
        }

        #[test]
        fn refuses_a_suite_that_never_starts() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let stream = passing_stream();
            let start = stream.lines().next().expect("the suite start must exist");
            let summary = stream
                .lines()
                .next_back()
                .expect("the suite summary must exist");
            let document = without(&without(&stream, start), summary);

            let error = parse(&document, &references).expect_err("every intended suite must start");

            assert!(error.detail().contains("outside a session"));
        }

        #[test]
        fn refuses_a_suite_that_never_finishes() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let stream = passing_stream();
            let summary = stream
                .lines()
                .next_back()
                .expect("the suite summary must exist");
            let document = without(&stream, summary);

            let error =
                parse(&document, &references).expect_err("every intended suite must finish");

            assert!(error.detail().contains("never finished"));
        }

        #[test]
        fn refuses_a_globally_missing_selected_lifecycle() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let start =
                r#"{"type":"test","event":"started","name":"alpha::alpha$tests::double::two"}"#;
            let terminal = r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::two","exec_time":0.02}"#;
            let document = without(&without(&passing_stream(), start), terminal)
                .replace("\"passed\":2,\"failed\":0", "\"passed\":1,\"failed\":0");

            let error = parse(&document, &references)
                .expect_err("every intended lifecycle must appear globally");

            assert!(error.detail().contains("tests::double::two"));
        }

        #[test]
        fn refuses_a_missing_terminal_after_every_start() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let terminal = r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::double::two","exec_time":0.02}"#;
            let document = without(&passing_stream(), terminal)
                .replace("\"passed\":2,\"failed\":0", "\"passed\":1,\"failed\":0");

            let error = parse(&document, &references)
                .expect_err("every start still requires one terminal event");

            assert!(error.detail().contains("1 starts and 0 terminals"));
        }

        #[test]
        fn refuses_suite_pass_fail_totals_that_disagree_with_test_events() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = passing_stream().replace(
                "\"passed\":2,\"failed\":0,\"ignored\":0",
                "\"passed\":1,\"failed\":0,\"ignored\":1",
            );

            let error = parse(&document, &references)
                .expect_err("suite pass totals must account for test events");

            assert!(error.detail().contains("this session observed"));
        }

        #[test]
        fn refuses_suite_ignored_totals_below_skipped_test_events() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = skipped_stream().replace("\"ignored\":1", "\"ignored\":0");

            let error = parse(&document, &references)
                .expect_err("suite ignored totals must cover skipped test events");

            assert!(error.detail().contains("this session observed"));
        }
    }
}

#[cfg(test)]
mod proptests {
    use super::parse as parse_result;
    use super::tests::{
        ambiguous_filtered_inventory, filtered_ignored_stream, filtered_inventory,
        foreign_filtered_inventory, intended, parse as parse_fixture,
        parse::scenario_matrix as unit_scenario_matrix, parse_filtered, passing_stream,
        unproven_filtered_inventory,
    };
    use crate::model::contract::TestId;
    use proptest::prelude::*;

    mod parse {
        use super::*;
        use core::ops::Range;

        const FILTERED_SESSION_COUNTS: Range<usize> = usize::MIN..8;
        const PROVENANCE_CASES: Range<u8> = u8::MIN..5;

        proptest! {
            #[test]
            fn preserves_every_exact_scenario_in_generated_order(reverse in any::<bool>()) {
                prop_assert_eq!(unit_scenario_matrix(reverse), 54);
            }

            #[test]
            fn accepts_every_generated_filtered_only_session_count(
                filtered_only_sessions in FILTERED_SESSION_COUNTS,
            ) {
                let tests = intended();
                let references: Vec<&TestId> = tests.iter().collect();
                let document = filtered_ignored_stream(filtered_only_sessions);

                let result = parse_filtered(&document, &references);

                prop_assert_eq!(result.map(super::super::RunResult::passed), Ok(2));
            }

            #[test]
            fn refuses_every_filtered_ignored_execution_outcome(failed in any::<bool>()) {
                let tests = intended();
                let references: Vec<&TestId> = tests.iter().collect();
                let replacement = if failed {
                    r#"{"type":"test","event":"failed","name":"alpha::alpha$tests::isolated::child","exec_time":0.0,"stdout":"failure"}"#
                } else {
                    r#"{"type":"test","event":"ok","name":"alpha::alpha$tests::isolated::child","exec_time":0.0}"#
                };
                let document = filtered_ignored_stream(0).replace(
                    r#"{"type":"test","event":"ignored","name":"alpha::alpha$tests::isolated::child"}"#,
                    replacement,
                );

                let result = parse_filtered(&document, &references);

                prop_assert!(result.is_err());
            }

            #[test]
            fn admits_only_inventory_proven_filtered_ignored_noise(
                provenance in PROVENANCE_CASES,
            ) {
                let tests = intended();
                let references: Vec<&TestId> = tests.iter().collect();
                let mut document = filtered_ignored_stream(0);
                let inventory = match provenance {
                    0 => filtered_inventory(),
                    1 => {
                        document = passing_stream();
                        foreign_filtered_inventory()
                    }
                    2 => unproven_filtered_inventory(false, "ignored"),
                    3 => unproven_filtered_inventory(true, "expression"),
                    _ => ambiguous_filtered_inventory(),
                };

                let result = parse_result(&document, &references, &inventory);

                if provenance <= 1 {
                    prop_assert_eq!(result.map(super::super::RunResult::passed), Ok(2));
                } else {
                    prop_assert!(result.is_err());
                }
            }

            #[test]
            fn refuses_an_appended_non_object_line(suffix in "[a-z]{1,32}") {
                let tests = intended();
                let references: Vec<&TestId> = tests.iter().collect();
                let document = format!("{}\n{suffix}", passing_stream());

                let result = parse_fixture(&document, &references);

                prop_assert!(result.is_err());
            }
        }
    }
}
