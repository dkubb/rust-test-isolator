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

use crate::model::contract::{MAX_CONTRACT_TESTS, TestId};
use core::error;
use core::fmt;
use core::num::NonZeroU32;
use serde::Deserialize;
use std::collections::BTreeMap;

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
/// complete, internally consistent result.
#[inline]
pub fn parse(jsonl: &str, intended: &[&TestId]) -> Result<RunResult, Error> {
    let expected = Expected::new(intended)?;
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
    tests: BTreeMap<String, u32>,
    suites: BTreeMap<SuiteKey, u32>,
}

impl Expected {
    /// Builds the two expected multisets without deriving runner identity.
    fn new(intended: &[&TestId]) -> Result<Self, Error> {
        if intended.is_empty() {
            return Err(refusal("the intended test set is empty"));
        }
        if intended.len() > MAX_RUN_TESTS {
            return Err(refusal(format!(
                "the intended test set contains {} tests, above the default-task bound of {MAX_RUN_TESTS}",
                intended.len()
            )));
        }
        let mut tests = BTreeMap::new();
        let mut suites = BTreeMap::new();
        for test in intended {
            let suite = SuiteKey::from_test(test);
            increment(&mut suites, suite);
            increment(&mut tests, emitted_name(test));
        }
        Ok(Self { tests, suites })
    }
}

/// Increments one bounded expected or observed count.
fn increment<Key>(counts: &mut BTreeMap<Key, u32>, key: Key)
where
    Key: Ord,
{
    let count = counts.entry(key).or_default();
    *count += 1;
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
#[derive(Debug, Clone, Copy)]
struct TestEvents {
    expected: u32,
    started: u32,
    passed: u32,
    failed: u32,
    skipped: u32,
}

impl TestEvents {
    /// Starts one expected name's accounting.
    const fn new(expected: u32) -> Self {
        Self {
            expected,
            started: 0,
            passed: 0,
            failed: 0,
            skipped: 0,
        }
    }

    /// The number of terminal events already observed.
    const fn terminal(self) -> u32 {
        self.passed + self.failed + self.skipped
    }
}

/// One suite's paired start and summary.
#[derive(Debug, Default)]
struct SuiteEvents {
    started: Option<u64>,
    finished: Option<SuiteSummary>,
}

/// One validated suite summary.
#[derive(Debug, Clone, Copy)]
struct SuiteSummary {
    passed: u64,
    failed: u64,
    ignored: u64,
}

/// Mutable accounting for one complete stream.
struct Accounting {
    tests: BTreeMap<String, TestEvents>,
    suites: BTreeMap<SuiteKey, SuiteEvents>,
}

impl Accounting {
    /// Seeds every counter from the intended identities.
    fn new(expected: Expected) -> Self {
        let tests = expected
            .tests
            .into_iter()
            .map(|(name, count)| (name, TestEvents::new(count)))
            .collect();
        let suites = expected
            .suites
            .into_keys()
            .map(|suite| (suite, SuiteEvents::default()))
            .collect();
        Self { tests, suites }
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
        let events = self
            .tests
            .get_mut(&name)
            .ok_or_else(|| refusal(format!("test event names unexpected test {name:?}")))?;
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
        Ok(())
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
                if events.started.replace(test_count).is_some() {
                    return Err(refusal(format!("suite {key} started more than once")));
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
        let started = events
            .started
            .ok_or_else(|| refusal(format!("suite {key} finished before it started")))?;
        let total = raw
            .passed
            .checked_add(raw.failed)
            .and_then(|count| count.checked_add(raw.ignored))
            .ok_or_else(|| refusal(format!("suite {key} result count exceeded u64")))?;
        if started != total {
            return Err(refusal(format!(
                "suite {key} started {started} tests but summarized {total}"
            )));
        }
        let summary = SuiteSummary {
            passed: raw.passed,
            failed: raw.failed,
            ignored: raw.ignored,
        };
        if events.finished.replace(summary).is_some() {
            return Err(refusal(format!("suite {key} finished more than once")));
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
        let mut suite_passed: u128 = 0;
        let mut suite_failed: u128 = 0;
        let mut suite_ignored: u128 = 0;
        for (key, events) in self.suites {
            if events.started.is_none() {
                return Err(refusal(format!("suite {key} never started")));
            }
            let summary = events
                .finished
                .ok_or_else(|| refusal(format!("suite {key} never finished")))?;
            suite_passed += u128::from(summary.passed);
            suite_failed += u128::from(summary.failed);
            suite_ignored += u128::from(summary.ignored);
        }
        if suite_passed != u128::from(result.passed) || suite_failed != u128::from(result.failed) {
            return Err(refusal(format!(
                "suite totals report {suite_passed} passed and {suite_failed} failed, but test events report {} passed and {} failed",
                result.passed, result.failed
            )));
        }
        if suite_ignored < u128::from(result.skipped) {
            return Err(refusal(format!(
                "suite totals report {suite_ignored} ignored, below {} skipped test events",
                result.skipped
            )));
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
    use super::{MAX_RUN_TESTS, parse};
    use crate::model::contract::{BinaryKind, RunnerBinaryId, TestBinaryId, TestId, TestName};
    use crate::model::function::{PackageName, TargetName};
    use core::num::NonZeroU32;

    fn test(name: &str) -> TestId {
        TestId {
            binary: TestBinaryId {
                package: PackageName::parse("alpha").expect("the package must parse"),
                target: TargetName::parse("alpha").expect("the target must parse"),
                kind: BinaryKind::Library,
                runner_id: RunnerBinaryId::parse("alpha").expect("the binary ID must parse"),
            },
            name: TestName::parse(name).expect("the test name must parse"),
        }
    }

    pub(super) fn intended() -> Vec<TestId> {
        vec![test("tests::double::one"), test("tests::double::two")]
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

    mod parse {
        use super::*;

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

            assert!(error.detail().contains("tests::double::two"));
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

            assert!(error.detail().contains("started more than once"));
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
            let document = without(&passing_stream(), &start);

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

            assert!(error.detail().contains("started 3 tests but summarized 2"));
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

            assert!(error.detail().contains("finished more than once"));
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

            assert!(error.detail().contains("never started"));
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
        fn refuses_suite_pass_fail_totals_that_disagree_with_test_events() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = passing_stream().replace(
                "\"passed\":2,\"failed\":0,\"ignored\":0",
                "\"passed\":1,\"failed\":0,\"ignored\":1",
            );

            let error = parse(&document, &references)
                .expect_err("suite pass totals must account for test events");

            assert!(error.detail().contains("suite totals report"));
        }

        #[test]
        fn refuses_suite_ignored_totals_below_skipped_test_events() {
            let tests = intended();
            let references: Vec<&TestId> = tests.iter().collect();
            let document = skipped_stream()
                .replacen("\"test_count\":2", "\"test_count\":1", 1)
                .replace("\"ignored\":1", "\"ignored\":0");

            let error = parse(&document, &references)
                .expect_err("suite ignored totals must cover skipped test events");

            assert!(error.detail().contains("below 1 skipped test events"));
        }
    }
}

#[cfg(test)]
mod proptests {
    use super::parse;
    use super::tests::{intended, passing_stream};
    use crate::model::contract::TestId;
    use proptest::prelude::*;

    mod parse {
        use super::*;

        proptest! {
            #[test]
            fn refuses_an_appended_non_object_line(suffix in "[a-z]{1,32}") {
                let tests = intended();
                let references: Vec<&TestId> = tests.iter().collect();
                let document = format!("{}\n{suffix}", passing_stream());

                let result = parse(&document, &references);

                prop_assert!(result.is_err());
            }
        }
    }
}
