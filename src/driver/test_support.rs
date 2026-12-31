//! Exercise the public foreground command on an independent dirty Git checkout.

#![expect(
    clippy::pattern_type_mismatch,
    reason = "borrow exactly one owner, challenge or observation from a slice"
)]

use super::alloc::sync::Arc;
use super::{
    Candidate, Challenge, Checkout, DriverError, ExecutionMode, FunctionSelector,
    FunctionSelectors, Journal, Observation, Request, RunEvidence, RunReport, Status, Verification,
    run, verify, verify_with_options,
};
use crate::discovery::DiscoveryError;
use crate::execution::ExecutionError;
use crate::foundation::FoundationError;
use crate::mutation::{MutantId, MutationCampaign};
use crate::workspace::{SourcePath, TargetKind};
use crate::{CheckEvidence, EditSpan, PropertyOutcome, SourceSubstitution, UnitOutcome};
use core::error::Error;
use core::num::NonZeroUsize;
use core::str;
use serde_json::{Value, json};
use std::{fs, io, path::Path, process::Command};

/// Serialize a typed [`RunReport`] to JSON so wire-level integration fixtures act as an unchanged oracle.
#[expect(
    clippy::expect_used,
    reason = "RunReport serialization to serde_json::Value is infallible"
)]
fn wire(report: RunReport) -> Value {
    serde_json::to_value(report).expect("serialize RunReport")
}

/// Test helper result type defaulting to a boxed dynamic error.
pub(super) type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Return an error when a fixture invariant fails without panicking inside a `Result`-returning test.
pub(super) fn ensure_ok(condition: bool, message: impl Into<Box<dyn Error>>) -> TestResult {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

/// Provide `.context(...)` on `Option` inside driver fixture tests.
trait OptionContext<T> {
    /// Convert `None` into a boxed diagnostic error.
    fn context(self, message: &'static str) -> TestResult<T>;
}

impl<T> OptionContext<T> for Option<T> {
    fn context(self, message: &'static str) -> TestResult<T> {
        self.ok_or_else(|| Box::<dyn Error>::from(message))
    }
}

/// Fail a fixture test with a formatted error when `condition` is false.
macro_rules! ensure {
    ($cond:expr $(,)?) => {
        if !$cond {
            return Err(concat!("assertion failed: ", stringify!($cond)).into());
        }
    };
    ($cond:expr, $($arg:tt)+) => {
        if !$cond {
            return Err(format!($($arg)+).into());
        }
    };
}

/// Build a single-function [`Request`] from one non-empty file and qualified identity.
#[expect(
    clippy::expect_used,
    reason = "fixture callers pass non-empty file and identity literals"
)]
fn single_fn<'request>(file: &'request str, identity: &'request str) -> Request<'request> {
    Request::Functions(FunctionSelectors::single(
        FunctionSelector::try_new(file, identity).expect("valid fixture selector"),
    ))
}

/// Build a multi-function [`Request`] from distinct `(file, identity)` pairs.
fn batch_fns<'request>(
    first: (&'request str, &'request str),
    rest: &[(&'request str, &'request str)],
) -> TestResult<Request<'request>> {
    let mut selectors = FunctionSelectors::single(FunctionSelector::try_new(first.0, first.1)?);
    for &(file, identity) in rest {
        let inserted = selectors.insert(FunctionSelector::try_new(file, identity)?);
        ensure!(
            inserted,
            "fixture passed duplicate selector {identity} in {file}"
        );
    }
    Ok(Request::Functions(selectors))
}

/// Run a setup command and surface its diagnostic in the test failure.
fn command(root: &Path, program: &str, args: &[&str]) -> TestResult<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(root)
        .output()?;
    ensure!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Reject unexpected mutation discovery invocations in fixture tests.
fn unexpected_discovery(_: &Checkout) -> Result<Vec<Candidate>, DiscoveryError> {
    Err(DiscoveryError::Io(io::Error::other(
        "unexpected mutation discovery",
    )))
}

/// Reject unexpected mutation evaluation invocations in fixture tests.
fn unexpected_evaluate(
    _: &Checkout,
    _: &Path,
    _: &Path,
    _: &[Challenge],
    _: Option<NonZeroUsize>,
    _: &mut Vec<Observation>,
) -> Result<(), ExecutionError> {
    Err(ExecutionError::Io(io::Error::other(
        "unexpected mutation evaluation",
    )))
}

/// Return one selected mutation and four controls outside the selected scope.
fn inventory(checkout: &Checkout) -> Result<Vec<Candidate>, DiscoveryError> {
    use crate::workspace::PackageName;
    let other = |msg: &str| DiscoveryError::Io(io::Error::other(msg));
    let root = checkout.root();
    let source = fs::read_to_string(root.join("src/lib.rs"))?;
    let (start, matched) = source
        .match_indices('>')
        .next()
        .ok_or_else(|| other("missing comparison"))?;
    let end = start
        .checked_add(matched.len())
        .ok_or_else(|| other("invalid comparison span"))?;
    let candidate = Candidate {
        id: MutantId::try_new("selected".to_owned())
            .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
        campaign: MutationCampaign::Rust,
        package: PackageName::try_new("trial".to_owned())
            .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
        file: SourcePath::try_new("src/lib.rs".to_owned())
            .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
        function: None,
        substitution: Arc::new(
            SourceSubstitution::try_new(
                EditSpan::try_new(start, end)
                    .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
                ">".to_owned(),
                ">=".to_owned(),
            )
            .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
        ),
    };
    let outside = source
        .find("true")
        .ok_or_else(|| other("missing second function"))?;
    let outside_end = outside
        .checked_add("true".len())
        .ok_or_else(|| other("invalid second function span"))?;
    Ok(vec![
        Candidate {
            id: MutantId::try_new("other-function".to_owned())
                .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
            substitution: Arc::new(
                SourceSubstitution::try_new(
                    EditSpan::try_new(outside, outside_end)
                        .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
                    "true".into(),
                    "false".into(),
                )
                .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
            ),
            ..candidate.clone()
        },
        Candidate {
            id: MutantId::try_new("other-package".to_owned())
                .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
            package: PackageName::try_new("another".to_owned())
                .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
            ..candidate.clone()
        },
        Candidate {
            id: MutantId::try_new("other-generator".to_owned())
                .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
            campaign: MutationCampaign::Exec,
            ..candidate.clone()
        },
        Candidate {
            id: MutantId::try_new("other-file".to_owned())
                .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
            file: SourcePath::try_new("src/other.rs".to_owned())
                .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
            ..candidate.clone()
        },
        candidate,
    ])
}

/// Check what the foreground command chose and deliver the two suites' evidence.
fn evaluate(
    checkout: &Checkout,
    cargo_target: &Path,
    output: &Path,
    selected: &[Challenge],
    _jobs: Option<NonZeroUsize>,
    observations: &mut Vec<Observation>,
) -> Result<(), ExecutionError> {
    if !cargo_target.is_absolute() {
        return Err(ExecutionError::Io(io::Error::other(
            "expected an absolute Cargo target directory",
        )));
    }
    let [item] = selected else {
        return Err(ExecutionError::Io(io::Error::other(
            "incorrect selected mutations",
        )));
    };
    if !(item.candidate.id.as_inner() == "selected"
        && item.target_kind == TargetKind::Lib
        && item.target_name.as_inner() == "trial")
    {
        return Err(ExecutionError::Io(io::Error::other(
            "unexpected selected target",
        )));
    }
    let expected = fs::read_to_string(checkout.root().join("expected"))?;
    let (name, status) = expected
        .split_once(' ')
        .ok_or_else(|| ExecutionError::Io(io::Error::other("missing expected test scope")))?;
    let unit_strs: Vec<&str> = item
        .unit_prefixes
        .iter()
        .map(|prefix| prefix.as_inner().as_str())
        .collect();
    let prop_strs: Vec<&str> = item
        .property_prefixes
        .iter()
        .map(|prefix| prefix.as_inner().as_str())
        .collect();
    if !(unit_strs == [format!("tests::{name}::")] && prop_strs == [format!("proptests::{name}::")])
    {
        return Err(ExecutionError::Io(io::Error::other(format!(
            "unexpected suites: {:?} / {:?}",
            item.unit_prefixes, item.property_prefixes
        ))));
    }
    let property = if status == "passed" {
        PropertyOutcome::Killed
    } else {
        PropertyOutcome::Survived
    };
    let evidence = if status == "lint" {
        CheckEvidence::EquivalentByLint
    } else {
        CheckEvidence::Suites(UnitOutcome::Killed, property)
    };
    let result = Observation {
        id: item.candidate.id.clone(),
        evidence,
        detail: json!({"unit":"boundary","property":"generated"}),
    };
    let journal = Journal::open(output, checkout.tree())?;
    journal.record(&crate::JournalEvent::Restored {
        details: Value::Null,
        mutant: result.id.clone(),
    })?;
    journal.record(&crate::JournalEvent::MutantVerdict {
        details: serde_json::to_value(&result)?,
        mutant: result.id.clone(),
    })?;
    observations.push(result);
    Ok(())
}

/// Verify that `ExecutionMode` `jobs` is forwarded unchanged into `tools.evaluate`.
pub(super) fn jobs_forwarded_to_evaluate() -> TestResult {
    fn assert_jobs_three(
        checkout: &Checkout,
        cargo_target: &Path,
        output: &Path,
        selected: &[Challenge],
        jobs: Option<NonZeroUsize>,
        observations: &mut Vec<Observation>,
    ) -> Result<(), ExecutionError> {
        if jobs != NonZeroUsize::new(3) {
            return Err(ExecutionError::Io(io::Error::other(format!(
                "expected jobs=Some(3), got {jobs:?}"
            ))));
        }
        evaluate(checkout, cargo_target, output, selected, jobs, observations)
    }

    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("src/lib.rs"),
        "pub fn check(x:u8)->bool{x > 3} pub fn other()->bool{true}\n",
    )?;
    fs::write(root.join("expected"), "check passed")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "original")?;
    let tools = Verification {
        inventory,
        evaluate: assert_jobs_three,
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected declaration verification",
            )))
        },
    };
    let report = super::verify_with_options(
        &single_fn("src/lib.rs", "check"),
        ExecutionMode::MutationOnly {
            jobs: NonZeroUsize::new(3),
        },
        Ok(root),
        &tools,
    );
    ensure!(report.outcome.status() == Status::Passed, "{report:?}");
    Ok(())
}

/// Observe a completed explicit campaign on a clean tree, and clear diagnostics for unknown names.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn named_request(name: &str, closed: bool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    let file = "src/lib.rs";
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join(file),
        format!("pub fn {name}(x:u8)->bool{{x > 3}} pub fn other()->bool{{true}}\n"),
    )?;
    fs::write(
        root.join("expected"),
        format!("{name} {}", if closed { "passed" } else { "survived" }),
    )?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "original")?;
    let tools = Verification {
        inventory,
        evaluate,
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected declaration verification",
            )))
        },
    };
    let requested_path = "./src//lib.rs";
    let report = wire(verify(
        &single_fn(requested_path, name),
        Ok(root.clone()),
        &tools,
    ));
    check_suite_outcome(&report, name, closed)?;
    ensure!(
        report["scope_request"] == json!({"file":requested_path,"function":name,"kind":"function"})
    );
    ensure!(report["selection"] == format!("{name} in {requested_path}"));
    ensure!(report["working_tree"] == command(&root, "git", &["rev-parse", "HEAD^{tree}"])?);
    let journal = Path::new(report["events"].as_str().context("missing event path")?)
        .parent()
        .context("missing journal root")?;
    ensure!(Journal::replay(journal)? == Some(report));
    for directory in [".", "./", "src/lib.rs/", "src/lib.rs/."] {
        let invalid = wire(verify(
            &single_fn(directory, name),
            Ok(root.clone()),
            &tools,
        ));
        ensure!(invalid["status"] == "incomplete" && invalid["mutants"] == json!([]));
        ensure!(
            invalid["error"] == format!("expected a workspace-relative source file: {directory}")
        );
    }
    let missing = wire(verify(
        &single_fn(file, "nowhere"),
        Ok(root.clone()),
        &tools,
    ));
    ensure!(
        missing["status"] == "incomplete"
            && missing["mutants"] == json!([])
            && missing["error"]
                .as_str()
                .is_some_and(|reason| reason.contains("no production function nowhere"))
    );
    let failed = wire(verify(
        &single_fn(file, name),
        Err(String::from("missing checkout")),
        &tools,
    ));
    ensure!(
        failed["status"] == "incomplete" && failed["error"] == "missing checkout",
        "{failed}"
    );
    let diff = wire(run(None, Ok(root), &tools));
    ensure!(
        diff["status"] == "incomplete"
            && diff["error"]
                .as_str()
                .is_some_and(|reason| reason.contains("empty diff"))
    );
    Ok(())
}

/// Verify selection, source attestation and the final independent verdict through the command.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn campaign(name: &str, threshold: u8, closed: bool) -> TestResult {
    let tools = Verification {
        inventory,
        evaluate,
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected declaration verification",
            )))
        },
    };
    check_root_errors(name, &tools)?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    let src = root.join("src/lib.rs");
    let render = |op: &str| {
        format!(
            "pub fn {name}(x:u8)->bool{{x {op} {threshold}}} pub fn other()->bool{{true}}\n\
        #[cfg(test)] mod tests;\n\
        #[cfg(test)] mod proptests {{mod {name} {{#[test] fn generated(){{}}}}}}\n"
        )
    };
    let status = if closed { "passed" } else { "survived" };
    let suite = root.join("src/tests.rs");
    let boundary = format!("mod {name} {{#[test] fn boundary(){{}}}}");
    fs::write(&suite, &boundary)?;
    fs::write(&src, render("<"))?;
    fs::write(root.join("expected"), format!("{name} {status}"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "original")?;
    fs::write(&src, render(">"))?;
    check_attribution(&root, &tools)?;
    check_malformed(&root, &tools)?;
    fs::write(&suite, boundary.replace("boundary", "boundary_after"))?;
    let report = wire(run(None, Ok(root.join("src").join("..")), &tools));
    check_suite_outcome(&report, name, closed)?;
    let path = Path::new(report["events"].as_str().context("missing event path")?)
        .parent()
        .context("no events directory")?;
    ensure!(
        Journal::replay(path)? == Some(report.clone()),
        "journal differs from output"
    );
    let tree = report["working_tree"].as_str().context("missing tree")?;
    ensure!(command(&root, "git", &["show", &format!("{tree}:src/lib.rs")])? == render(">").trim());
    ensure!(command(&root, "git", &["show", ":src/lib.rs"])? == render("<").trim());
    if closed {
        // A function and an unqualified executable declaration may change in the same file.
        fs::write(
            &src,
            format!("{}\npub const EXTRA: bool = true;\n", render(">")),
        )?;
        let unowned = wire(run(None, Ok(root.clone()), &tools));
        ensure!(
            unowned["status"] == "incomplete"
                && unowned["error"]
                    .as_str()
                    .is_some_and(|message| message.contains("unowned executable")),
            "{unowned}"
        );
        fs::write(&src, render(">"))?;
        check_superseded(&root, &tools)?;
        check_superseded_with_failed_journal(&root, &tools)?;
        check_missing_result(&root, &tools)?;
        check_unrestored(&root, &tools)?;
        check_policy(&root, name, &tools)?;
        // The external suite is now the only modification; its production owner is unchanged.
        fs::write(&suite, boundary.replace("boundary", "different_boundary"))?;
        ensure!(command(&root, "git", &["diff", "--name-only"])? == "src/tests.rs");
        check_malformed(&root, &tools)?;
        let intact = wire(run(None, Ok(root.clone()), &tools));
        check_suite_outcome(&intact, name, true)?;
        fs::write(&suite, boundary.replace("boundary", "boundary_after"))?;
        check_declarations(&root, &tools)?;
    }
    Ok(())
}

/// Check the public account of which suite killed the selected mutation.
fn check_suite_outcome(report: &Value, name: &str, closed: bool) -> TestResult {
    let status = if closed { "passed" } else { "survived" };
    ensure!(report["status"] == status, "{report}");
    let [owner] = report["scope"]
        .as_array()
        .context("missing selection")?
        .as_slice()
    else {
        return Err(format!("wrong scope: {report}").into());
    };
    ensure!(
        owner
            == &json!({
                "function":name, "name":name, "file":"src/lib.rs", "package":"trial", "target":"trial",
                "unit_prefixes":[format!("tests::{name}::")], "property_prefixes":[format!("proptests::{name}::")]
            }),
        "{report}"
    );
    let [row] = report["mutants"]
        .as_array()
        .context("missing results")?
        .as_slice()
    else {
        return Err(format!("wrong results: {report}").into());
    };
    ensure!(
        row["id"] == "selected"
            && row["function"] == name
            && row["file"] == "src/lib.rs"
            && row["line"].as_u64() == Some(1)
            && row["column"].as_u64().is_some_and(|col| col > 1)
            && row["original"] == ">"
            && row["replacement"] == ">="
            && row["closed"] == closed
            && row["outcome"] == "suites"
    );
    ensure!(
        row["unit"] == "killed" && row["property"] == if closed { "killed" } else { "survived" }
    );
    Ok(())
}

/// Reject a malformed inventory row even when an earlier row selects a valid mutation.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_malformed(root: &Path, tools: &Verification) -> TestResult {
    let malformed = Verification {
        inventory: |checkout| {
            let mut listed = inventory(checkout)?;
            let mut invalid = listed
                .last()
                .ok_or_else(|| {
                    DiscoveryError::Io(io::Error::other("missing valid inventory control"))
                })?
                .clone();
            invalid.id = MutantId::try_new("invalid-after-valid".to_owned())
                .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?;
            invalid.substitution = Arc::new(
                SourceSubstitution::try_new(
                    EditSpan::try_new(usize::MAX - 1, usize::MAX)
                        .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
                    invalid.substitution.original().clone(),
                    invalid.substitution.replacement().clone(),
                )
                .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
            );
            listed.push(invalid);
            Ok(listed)
        },
        ..*tools
    };
    let rejected = wire(run(None, Ok(root.to_owned()), &malformed));
    ensure!(
        rejected["status"] == "incomplete"
            && rejected["mutants"] == json!([])
            && rejected["error"].as_str().is_some_and(|error| error
                .contains("mutation invalid-after-valid disagrees with captured bytes")),
        "{rejected}"
    );
    Ok(())
}

/// Root discovery can fail before RTI captures source or creates a journal.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_root_errors(name: &str, tools: &Verification) -> TestResult {
    for cause in ["superseded: source was saved", "cannot resolve Git root"] {
        let error = wire(run(Some(name), Err(cause.to_owned()), tools));
        ensure!(
            error["selection"] == name
                && error["status"] == "incomplete"
                && error["error"] == cause
                && error["mutants"] == json!([])
                && error["working_tree"].is_null()
        );
    }
    Ok(())
}

/// Record the restore and oracle evidence, exactly as an honest evaluator would.
fn attest(journal: &Journal, observation: &Observation) -> Result<(), ExecutionError> {
    journal.record(&crate::JournalEvent::Restored {
        details: Value::Null,
        mutant: observation.id.clone(),
    })?;
    journal.record(&crate::JournalEvent::MutantVerdict {
        details: serde_json::to_value(observation)?,
        mutant: observation.id.clone(),
    })?;
    Ok(())
}

/// Verify a report's `events` path replays identically to `report`.
fn assert_replayed_events(report: Value) -> TestResult {
    let dir = Path::new(
        report
            .get("events")
            .and_then(Value::as_str)
            .context("missing events")?,
    )
    .parent()
    .context("missing directory")?;
    ensure!(Journal::replay(dir)? == Some(report));
    Ok(())
}

/// Borrow verification evidence when present on a report outcome.
fn verification_evidence(report: &RunReport) -> Option<&super::VerificationEvidence> {
    match &report.outcome.evidence()?.detail {
        RunEvidence::Verification(verification) => Some(verification),
        RunEvidence::FastTests(_) => None,
    }
}

/// Verify a typed report's `events` path replays identically to its serialized JSON form.
fn assert_replayed_report(report: &RunReport) -> TestResult {
    assert_replayed_events(serde_json::to_value(report)?)
}

/// Clone `candidate` with a new mutant identifier and replacement text.
fn with_replacement(
    candidate: &Candidate,
    id: &str,
    replacement: &str,
) -> Result<Candidate, DiscoveryError> {
    let mut next = candidate.clone();
    next.id = MutantId::try_new(id.to_owned())
        .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?;
    next.substitution = Arc::new(
        SourceSubstitution::try_new(
            *candidate.substitution.span(),
            candidate.substitution.original().clone(),
            replacement.to_owned(),
        )
        .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
    );
    Ok(next)
}

/// A duplicate invalidates both versions of that ID; legitimate unrelated results retain order.
fn check_attribution(root: &Path, tools: &Verification) -> TestResult {
    let mut verifier = Verification {
        inventory: |checkout| {
            let mut items = inventory(checkout)?;
            let candidate = items
                .last()
                .ok_or_else(|| DiscoveryError::Io(io::Error::other("missing inventory fixture")))?
                .clone();
            for (id, replacement) in [("first", "<="), ("last", "==")] {
                items.push(with_replacement(&candidate, id, replacement)?);
            }
            Ok(items)
        },
        evaluate: |checkout, _, output, _, _, observations| {
            let log = Journal::open(output, checkout.tree())?;
            let flipped = fs::read_to_string(checkout.root().join("expected"))?.ends_with("passed");
            let (prior, later) = if flipped {
                (CheckEvidence::Open, CheckEvidence::Structure)
            } else {
                (CheckEvidence::Structure, CheckEvidence::Open)
            };
            for (id, evidence, second) in [
                ("first", CheckEvidence::Proof, false),
                ("selected", prior, false),
                ("selected", later, true),
                ("last", CheckEvidence::Proof, false),
            ] {
                let value = Observation {
                    id: MutantId::try_new(id.to_owned()).map_err(io::Error::other)?,
                    evidence,
                    detail: json!("witness"),
                };
                if !second {
                    attest(&log, &value)?;
                }
                observations.push(value);
            }
            if flipped {
                observations.push(Observation {
                    id: MutantId::try_new("selected".to_owned()).map_err(io::Error::other)?,
                    evidence: CheckEvidence::Proof,
                    detail: json!("third observation"),
                });
            }
            Ok(())
        },
        ..*tools
    };
    let contradictory = super::run(None, Ok(root.to_owned()), &verifier);
    ensure!(
        contradictory.outcome.status() == Status::Incomplete
            && verification_evidence(&contradictory).is_some_and(|ev| {
                ev.mutants
                    .iter()
                    .map(|row| row.id.as_inner().as_str())
                    .eq(["first", "last"])
            })
            && contradictory
                .outcome
                .error()
                .is_some_and(|error| error.contains("selected") && error.contains("duplicate")),
        "{contradictory:?}"
    );
    assert_replayed_report(&contradictory)?;
    verifier.evaluate = |checkout, _, output, _, _, observations| {
        let log = Journal::open(output, checkout.tree())?;
        let event = Observation {
            id: MutantId::try_new("first".to_owned()).map_err(io::Error::other)?,
            evidence: CheckEvidence::Proof,
            detail: json!("proof without tests"),
        };
        attest(&log, &event)?;
        observations.push(event);
        Err(ExecutionError::Io(io::Error::other(
            "ordinary interruption",
        )))
    };
    let partial = super::run(None, Ok(root.to_owned()), &verifier);
    ensure!(
        partial.outcome.status() == Status::Incomplete
            && verification_evidence(&partial).is_some_and(|ev| {
                matches!(
                    ev.mutants.as_slice(),
                    [only]
                        if only.id.as_inner() == "first"
                            && only.closed()
                            && only.outcome() == "proof"
                )
            })
            && partial.outcome.error() == Some("ordinary interruption"),
        "{partial:?}"
    );
    assert_replayed_report(&partial)
}

/// A passing declaration check cannot cover an omitted selected mutant.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_missing_result(root: &Path, tools: &Verification) -> TestResult {
    let document = root.join("README.md");
    fs::write(&document, "A mixed declaration and executable change")?;
    let incomplete = Verification {
        inventory: tools.inventory,
        evaluate: |_, _, _, _, _, _| Ok(()),
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
    };
    let report = wire(run(None, Ok(root.to_owned()), &incomplete));
    ensure!(
        report["status"] == "incomplete"
            && report["mutants"] == json!([])
            && report["foundation_checks"] == json!(["cargo build"])
            && report["error"]
                .as_str()
                .is_some_and(|message| message.contains("missing mutation results")
                    && message.contains("selected")),
        "{report}"
    );
    let journal = Path::new(
        report["events"]
            .as_str()
            .context("missing incomplete journal")?,
    );
    ensure!(Journal::replay(journal.parent().context("missing run directory")?)? == Some(report));
    let missing_receipt = Verification {
        evaluate: |_, _, _, selected, _, observations| {
            let [challenge] = selected else {
                return Err(ExecutionError::Io(io::Error::other(
                    "expected one mutation",
                )));
            };
            observations.push(Observation {
                id: challenge.candidate.id.clone(),
                evidence: CheckEvidence::Structure,
                detail: json!("unrecorded observation"),
            });
            Ok(())
        },
        ..incomplete
    };
    let unconfirmed = wire(run(None, Ok(root.to_owned()), &missing_receipt));
    ensure!(
        unconfirmed["status"] == "incomplete"
            && unconfirmed["mutants"] == json!([])
            && unconfirmed["foundation_checks"] == json!([])
            && unconfirmed["error"] == "missing oracle verdict",
        "{unconfirmed}"
    );
    let events = Path::new(
        unconfirmed["events"]
            .as_str()
            .context("missing run journal")?,
    );
    ensure!(Journal::replay(events.parent().context("missing run directory")?)?.is_none());
    fs::remove_file(document)?;
    Ok(())
}

/// Losing final restoration attestation withdraws active claims while retaining the observations.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_unrestored(root: &Path, tools: &Verification) -> TestResult {
    let backup = root.join("target/verus-mutants/in-place-original.json");
    let document = root.join("README.md");
    fs::write(&document, "A documentation and executable change")?;
    let interrupted = Verification {
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
        evaluate: |checkout, target, dir, selected, jobs, observations| {
            evaluate(checkout, target, dir, selected, jobs, observations)?;
            fs::write(
                checkout
                    .root()
                    .join("target/verus-mutants/in-place-original.json"),
                "pending recovery",
            )?;
            Ok(())
        },
        ..*tools
    };
    let report = wire(run(None, Ok(root.to_owned()), &interrupted));
    ensure!(
        report["status"] == "incomplete"
            && report["error"]
                .as_str()
                .is_some_and(|error| error.contains("incomplete restoration"))
            && report["mutants"] == json!([])
            && report["foundation_checks"] == json!([]),
        "{report}"
    );
    let event_file = Path::new(report["events"].as_str().context("missing journal")?);
    let events = fs::read_to_string(event_file)?;
    ensure!(events.contains("mutant_verdict") && events.contains("foundation_passed"));
    ensure!(
        Journal::replay(event_file.parent().context("missing journal directory")?)? == Some(report)
    );
    ensure!(fs::read_to_string(&backup)? == "pending recovery");
    fs::remove_file(backup)?;
    fs::remove_file(document)?;
    Ok(())
}

/// A late source save takes precedence over a child failure and invalidates active verdicts.
fn check_superseded(root: &Path, tools: &Verification) -> TestResult {
    const SAVE: &str = "// editor saved while RTI was waiting\n";
    let src = root.join("src/lib.rs");
    let original = fs::read(&src)?;
    let misleading = Verification {
        evaluate: |_, _, _, _, _, _| {
            Err(ExecutionError::Io(io::Error::other(
                "superseded: source was saved",
            )))
        },
        ..*tools
    };
    let unchanged = super::run(None, Ok(root.to_owned()), &misleading);
    ensure!(
        unchanged.outcome.status() == Status::Incomplete
            && unchanged.outcome.error() == Some("superseded: source was saved"),
        "{unchanged:?}"
    );
    let document = root.join("README.md");
    fs::write(&document, "Document the selected change")?;
    let mutating = Verification {
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
        evaluate: |checkout, _, _, _, _, _| {
            fs::write(checkout.root().join("src/lib.rs"), SAVE)?;
            Err(ExecutionError::Io(io::Error::other("child also failed")))
        },
        ..*tools
    };
    let report = super::run(None, Ok(root.to_owned()), &mutating);
    ensure!(
        report.outcome.status() == Status::Superseded && report.outcome.evidence().is_none(),
        "{report:?}"
    );
    ensure!(fs::read_to_string(&src)? == SAVE);
    let path = report
        .events
        .as_deref()
        .context("missing superseded journal")?;
    let receipts = fs::read_to_string(path)?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    let mut saved = receipts
        .iter()
        .filter(|entry| entry["kind"] == "source_superseded");
    let event = saved.next().context("missing supersession event")?;
    ensure!(
        saved.next().is_none()
            && event["mutant"].is_null()
            && event["details"].as_str() == report.outcome.error()
    );
    ensure!(
        Journal::replay(path.parent().context("missing journal directory")?)?
            == Some(serde_json::to_value(&report)?)
    );
    fs::write(src, original)?;
    fs::remove_file(document)?;
    Ok(())
}

/// If journal recording fails after a save, the report still identifies the superseded source.
fn check_superseded_with_failed_journal(root: &Path, tools: &Verification) -> TestResult {
    let source = root.join("src/lib.rs");
    let original = fs::read(&source)?;
    let interrupted = Verification {
        evaluate: |checkout, _, dir, _, _, _| {
            fs::write(checkout.root().join("src/lib.rs"), "// newer edit\n")?;
            fs::write(dir.join("events.jsonl"), "invalid journal\n")?;
            Err(ExecutionError::Io(io::Error::other("child also failed")))
        },
        ..*tools
    };
    let report = super::run(None, Ok(root.to_owned()), &interrupted);
    ensure!(
        report.outcome.status() == Status::Superseded && report.outcome.evidence().is_none(),
        "{report:?}"
    );
    ensure!(fs::read_to_string(&source)? == "// newer edit\n");
    fs::write(source, original)?;
    Ok(())
}

/// Report the outstanding named policy and the genuine test kill when execution ends early.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_interrupted_policy(root: &Path, tools: &Verification) -> TestResult {
    let interrupted = Verification {
        evaluate: |checkout, target, output, selected, jobs, observations| {
            evaluate(checkout, target, output, selected, jobs, observations)?;
            Err(ExecutionError::Io(io::Error::other(
                "interrupted after ordinary tests",
            )))
        },
        ..*tools
    };
    let partial = wire(run(None, Ok(root.to_owned()), &interrupted));
    let error = partial["error"]
        .as_str()
        .context("missing partial policy diagnostic")?;
    ensure!(
        partial["status"] == "incomplete"
            && partial["mutants"][0]["closed"] == true
            && partial["mutants"][0]["id"] == "selected"
            && partial["mutants"][0]["outcome"] == "suites"
            && error.contains("selected")
            && error.contains("is contradicted by a test failure")
            && error.contains("interrupted after ordinary tests"),
        "{partial}"
    );
    Ok(())
}

/// Replay the same approved mutation in a mixed diff and a policy-only diff.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_policy(root: &Path, name: &str, tools: &Verification) -> TestResult {
    let src = "src/lib.rs";
    let start = fs::read_to_string(root.join(src))?
        .find('>')
        .context("missing comparison")?;
    let blob = command(root, "git", &["hash-object", "--no-filters", src])?;
    let policy = root.join(".rti-equivalents.toml");
    let document = format!(
        r#"[[equivalent]]
id = "selected"
file = "src/lib.rs"
source_blob = "{blob}"
start = {start}
original = ">"
replacement = ">="
justification = "scoped policy fixture"
lint = "clippy::bool_comparison"
"#
    );
    fs::write(&policy, document)?;
    // Two generated edits are in scope, but the policy names only one of them.
    let additional_edit = Verification {
        inventory: |checkout| {
            let mut candidates = inventory(checkout)?;
            let base = candidates
                .last()
                .ok_or_else(|| DiscoveryError::Io(io::Error::other("missing source mutation")))?
                .clone();
            candidates.push(with_replacement(&base, "source-only", "<=")?);
            Ok(candidates)
        },
        evaluate: |_, _, _, _, _, _| {
            Err(ExecutionError::Io(io::Error::other("stop after selection")))
        },
        ..*tools
    };
    let selection = wire(run(None, Ok(root.to_owned()), &additional_edit));
    let journal = selection["events"]
        .as_str()
        .context("missing policy journal")?;
    let receipts = fs::read_to_string(journal)?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    let receipt = receipts
        .iter()
        .find(|entry| entry["kind"] == "policy_mutations_selected")
        .context("missing policy selection event")?;
    ensure!(
        receipt["details"] == json!({"mutants":["selected"],"requires_named_lint":["selected"]}),
        "{receipt}"
    );
    let missed = wire(run(None, Ok(root.to_owned()), tools));
    ensure!(
        missed["status"] == "incomplete"
            && missed["mutants"][0]["id"] == "selected"
            && missed["error"]
                .as_str()
                .is_some_and(|message| message.contains("is contradicted by a test failure")),
        "{missed}"
    );
    check_interrupted_policy(root, tools)?;
    fs::write(root.join("expected"), format!("{name} lint"))?;
    // Keep the fixture's test-double configuration out of the comparison while leaving the source dirty.
    command(root, "git", &["add", "expected"])?;
    commit(root, "choose lint verdict")?;
    let mixed = wire(run(None, Ok(root.to_owned()), tools));
    check_lint_report(&mixed, name)?;
    command(root, "git", &["add", src, "src/tests.rs"])?;
    commit(root, "accept changed source")?;
    let policy_only = wire(run(None, Ok(root.to_owned()), tools));
    check_lint_report(&policy_only, name)?;
    check_policy_campaign(root, tools)?;
    command(root, "git", &["add", ".rti-equivalents.toml"])?;
    commit(root, "review the equivalence")?;
    let committed = wire(run(Some("HEAD"), Ok(root.to_owned()), tools));
    check_lint_report(&committed, name)?;
    let no_change = wire(run(None, Ok(root.to_owned()), tools));
    ensure!(
        no_change["status"] == "incomplete" && no_change["mutants"] == json!([]),
        "{no_change}"
    );
    // Removal must reassess the same mutant under ordinary unit and property evidence.
    fs::remove_file(&policy)?;
    fs::write(root.join("expected"), format!("{name} passed"))?;
    command(root, "git", &["add", "expected"])?;
    commit(root, "choose suite verdicts")?;
    let removal = wire(run(None, Ok(root.to_owned()), tools));
    check_suite_outcome(&removal, name, true)?;
    command(root, "git", &["add", "-u", ".rti-equivalents.toml"])?;
    commit(root, "remove the equivalence")?;
    Ok(())
}

/// A reviewed substitution must belong to the generator for its source function.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_policy_campaign(root: &Path, tools: &Verification) -> TestResult {
    let wrong_campaign = Verification {
        inventory: |checkout| {
            let mut candidates = inventory(checkout)?;
            let selected = candidates
                .iter_mut()
                .find(|entry| entry.id.as_inner() == "selected")
                .ok_or_else(|| DiscoveryError::Io(io::Error::other("missing source mutation")))?;
            selected.campaign = MutationCampaign::Exec;
            Ok(candidates)
        },
        ..*tools
    };
    let mismatched = wire(run(None, Ok(root.to_owned()), &wrong_campaign));
    ensure!(
        mismatched["status"] == "incomplete"
            && mismatched["mutants"] == json!([])
            && mismatched["error"]
                .as_str()
                .is_some_and(|error| error.contains("uses campaign exec for a rust function")),
        "{mismatched}"
    );
    Ok(())
}

/// A documentation-only diff reports each completed project check.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_declarations(root: &Path, tools: &Verification) -> TestResult {
    fs::write(root.join("README.md"), "changed declaration evidence")?;
    let checks = Verification {
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
        ..*tools
    };
    let declaration = wire(run(None, Ok(root.to_owned()), &checks));
    ensure!(
        declaration["status"] == "passed"
            && declaration["mutants"] == json!([])
            && declaration["foundation_checks"] == json!(["cargo build"]),
        "{declaration}"
    );
    Ok(())
}

/// Compare the resolved owner and named lint against this fixture's output.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_lint_report(report: &Value, name: &str) -> TestResult {
    ensure!(
        report["status"] == "passed"
            && report["scope"]
                .as_array()
                .is_some_and(|owners| owners.len() == 1)
            && report["scope"][0]["function"] == name
            && report["mutants"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1)
            && report["mutants"][0]["outcome"] == "equivalent_by_lint",
        "{report}"
    );
    Ok(())
}

/// Sign fixture commits with isolated author configuration.
fn commit(root: &Path, message: &str) -> TestResult {
    command(
        root,
        "git",
        &[
            "-c",
            "user.name=RTI",
            "-c",
            "user.email=rti@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            message,
        ],
    )?;
    Ok(())
}

/// Reject an uncommitted type outside the selected commit's declarations.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn nominal_drift() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    let library = root.join("src/lib.rs");
    fs::write(&library, "")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "Create the library")?;
    fs::write(&library, "//! Library description.\n")?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Document the library")?;
    fs::write(
        &library,
        "//! Library description.\npub struct AddedRecord;\n",
    )?;
    let tools = Verification {
        inventory: unexpected_discovery,
        evaluate: unexpected_evaluate,
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
    };
    let rejects = |file: &str| -> TestResult {
        let report = wire(run(Some("HEAD"), Ok(root.clone()), &tools));
        ensure!(
            report["status"] == "incomplete"
                && report["error"]
                    == format!("selected nominal type names differ in the working tree at {file}"),
            "{report}"
        );
        Ok(())
    };
    rejects("src/lib.rs")?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Add the record")?;
    fs::write(&library, "//! Library description.\n")?;
    rejects("src/lib.rs")?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Remove the record")?;
    fs::write(
        &library,
        "//! Library description.\npub struct AddedRecord;\n",
    )?;
    rejects("src/lib.rs")?;
    fs::write(&library, "//! Library description.\n")?;
    let new_file = root.join("src/new.rs");
    fs::write(&new_file, "//! New module.\n")?;
    command(&root, "git", &["add", "src/new.rs"])?;
    commit(&root, "Add a file")?;
    fs::write(&new_file, "//! New module.\npub struct AddedRecord;\n")?;
    rejects("src/new.rs")?;
    fs::remove_file(&new_file)?;
    let report = wire(run(Some("HEAD"), Ok(root.clone()), &tools));
    ensure!(
        report["status"] == "incomplete"
            && report["error"]
                == "selected Rust file is absent from the working tree at src/new.rs",
        "{report}"
    );
    command(&root, "git", &["add", "src/new.rs"])?;
    commit(&root, "Delete the file")?;
    fs::write(&new_file, "//! New module.\n")?;
    let restored = wire(run(Some("HEAD"), Ok(root.clone()), &tools));
    ensure!(
        restored["status"] == "incomplete"
            && restored["error"]
                == "selected Rust file was restored in the working tree at src/new.rs",
        "{restored}"
    );
    Ok(())
}

/// Exercise accepted and rejected presence transitions without invoking Git for every generated input.
pub(super) fn nominal_presence(path_name: &str, record: Option<&str>) -> TestResult {
    use super::{Change, checked_rust_source};
    use crate::checkout::DiffContent;

    let path = Path::new(path_name).with_extension("rs");
    let original = record.map_or_else(String::new, |name| format!("pub struct {name};\n"));
    let edited = format!("//! Revised documentation.\n{original}");
    let declaration = format!("{original}pub struct UnexpectedNominal;\n");
    let change = |after: Option<&str>, working: Option<&str>| Change {
        path: path.clone(),
        content: after.map_or_else(
            || DiffContent::Deleted {
                before: original.as_bytes().to_vec(),
            },
            |text| DiffContent::Added {
                after: text.as_bytes().to_vec(),
            },
        ),
        working: working.map(|text| text.as_bytes().to_vec()),
    };
    let matching = change(Some(&original), Some(&edited));
    ensure!(checked_rust_source(&matching)? == Some(original.as_str()));
    ensure!(checked_rust_source(&change(None, None))?.is_none());

    let absent_change = change(Some(&original), None);
    let absent = checked_rust_source(&absent_change);
    ensure!(
        matches!(
            &absent,
            Err(err @ DriverError::SelectedRustFileAbsent { path: actual })
                if actual == &path
                    && err.to_string()
                        == format!("selected Rust file is absent from the working tree at {}", path.display())
        ),
        "{absent:?}"
    );
    let restored_change = change(None, Some(&original));
    let restored = checked_rust_source(&restored_change);
    ensure!(
        matches!(
            &restored,
            Err(err @ DriverError::SelectedRustFileRestored { path: actual })
                if actual == &path
                    && err.to_string()
                        == format!("selected Rust file was restored in the working tree at {}", path.display())
        ),
        "{restored:?}"
    );
    let diff_change = change(Some(&original), Some(&declaration));
    let diff = checked_rust_source(&diff_change);
    ensure!(
        matches!(
            &diff,
            Err(err @ DriverError::SelectedNominalNamesDiffer { path: actual })
                if actual == &path
                    && err.to_string()
                        == format!("selected nominal type names differ in the working tree at {}", path.display())
        ),
        "{diff:?}"
    );
    Ok(())
}

/// Compare committed and effective declarations, including a type added only in the working tree.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn nominal_changes(name: &str) -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    let file = root.join("src/lib.rs");
    let old = format!("pub mod previous {{ pub struct {name}; }}\n");
    fs::write(&file, &old)?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "Original namespace")?;
    let tools = Verification {
        inventory: unexpected_discovery,
        evaluate: unexpected_evaluate,
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
    };
    let check = || wire(run(Some("HEAD"), Ok(root.clone()), &tools));
    let drift = |report: Value| -> TestResult {
        ensure!(
            report["status"] == "incomplete"
                && report["error"]
                    == "selected nominal type names differ in the working tree at src/lib.rs",
            "{report}"
        );
        Ok(())
    };
    let documented = format!("//! Library description.\n{old}");
    fs::write(&file, &documented)?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Document library")?;
    let clean = check();
    ensure!(
        clean["status"] == "passed" && clean["foundation_checks"] == json!(["cargo build"]),
        "{clean}"
    );
    let empty = Verification {
        foundation: |_, _| Ok(Vec::new()),
        ..tools
    };
    let missing = wire(run(Some("HEAD"), Ok(root.clone()), &empty));
    ensure!(
        missing["status"] == "incomplete"
            && missing["error"] == "empty foundation receipt"
            && missing["foundation_checks"] == json!([]),
        "{missing}"
    );
    let added = format!("{documented}pub struct {name} {{ pub word: u64 }}\n");
    fs::write(&file, &added)?;
    drift(check())?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Add homonymous binding")?;
    let check_prior = |receipt: &Value| -> TestResult {
        ensure!(
            receipt["status"] == "incomplete"
                && receipt["error"].as_str().is_some_and(
                    |error| error.contains(&format!("contains introduced name {name}"))
                ),
            "{receipt}"
        );
        ensure!(receipt["foundation_checks"] == json!([]));
        let events = Path::new(receipt["events"].as_str().context("missing journal")?);
        let contents = fs::read_to_string(events)?;
        let rows: Vec<Value> = contents
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        let requested = rows
            .iter()
            .find(|row| row["kind"] == "nominal_parent_requested")
            .context("missing parent inquiry")?;
        ensure!(requested["details"]["names"] == json!([name]));
        ensure!(
            requested["details"]["left_endpoint"]
                == command(&root, "git", &["rev-parse", "HEAD^"])?
        );
        ensure!(
            Journal::replay(events.parent().context("missing run")?)?.as_ref() == Some(receipt)
        );
        Ok(())
    };
    check_prior(&check())?;
    fs::write(&file, format!("{added}\n// Local commentary.\n"))?;
    check_prior(&check())?;
    let original_body = format!("{added}pub fn counter() -> u8 {{ 1 }}\n");
    fs::write(&file, &original_body)?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Add counter")?;
    let edited_body = original_body.replace("{ 1 }", "{ 2 }");
    fs::write(&file, &edited_body)?;
    command(&root, "git", &["add", "src/lib.rs"])?;
    commit(&root, "Change counter")?;
    fs::write(&file, format!("{edited_body}pub struct Added{name};\n"))?;
    drift(check())
}

/// Distinguish package verification and source ownership through the foreground entry point.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn declarations(name: &str, verified_first: bool, invalid_byte: u8) -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let manifest = |package: &str, verified: bool| {
        format!(
            "[package]\nname='{package}'\nversion='0.1.0'\nedition='2024'\n[package.metadata.verus]\nverify={verified}\n"
        )
    };
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['alpha','beta']\nresolver='3'\n",
    )?;
    let (verified, ordinary) = if verified_first {
        ("alpha", "beta")
    } else {
        ("beta", "alpha")
    };
    for (package, enabled) in [(verified, true), (ordinary, false)] {
        let directory = root.join(package);
        fs::create_dir_all(directory.join("src"))?;
        fs::write(directory.join("Cargo.toml"), manifest(package, enabled))?;
        fs::write(directory.join("src/lib.rs"), "")?;
    }
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initialize two packages")?;
    let tools = Verification {
        inventory: |_| Err(DiscoveryError::Io(io::Error::other("reached inventory"))),
        evaluate: unexpected_evaluate,
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "reached foundation",
            )))
        },
    };
    let check = |expected: &str| -> TestResult<Value> {
        let report = wire(run(None, Ok(root.clone()), &tools));
        ensure!(
            report["status"] == "incomplete" && report["error"] == expected,
            "{expected}: {report}"
        );
        Ok(report)
    };
    let owner = format!("pub fn {name}() -> bool {{ true }}");
    check_verified_declarations(&root, verified, ordinary, name, &owner, &check)?;
    // Keep the production edit in scope throughout both checks against its manifest.
    let binary = root.join("alpha/src/main.rs");
    fs::write(&binary, format!("fn main() {{}} {owner}"))?;
    let package_manifest = root.join("alpha/Cargo.toml");
    let original = manifest("alpha", verified_first);
    fs::write(
        &package_manifest,
        format!("{original}[[bin]]\nname='alpha'\npath='src/main.rs'\n"),
    )?;
    let bound = check("reached foundation")?;
    ensure!(
        bound["scope"].as_array().is_some_and(|owners| owners
            .iter()
            .any(|item| item["function"] == name && item["file"] == "alpha/src/main.rs")),
        "{bound}"
    );
    fs::write(&package_manifest, original)?;
    let foreign = root.join("alpha/src/Cargo.toml");
    fs::write(&foreign, "[[bin]]\nname='alpha'\npath='main.rs'\n")?;
    check("unsupported changes to Cargo target routing or build configuration")?;
    fs::remove_file(foreign)?;
    fs::remove_file(binary)?;
    let bytes = [invalid_byte];
    let error = str::from_utf8(&bytes)
        .err()
        .context("fixture byte must be invalid UTF-8")?;
    fs::write(root.join("README.md"), bytes)?;
    check(&format!("README.md contains invalid UTF-8: {error}"))?;
    Ok(())
}

/// A ghost declaration can share verification only with its selected local Verus executable.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
fn check_verified_declarations(
    root: &Path,
    verified: &str,
    ordinary: &str,
    name: &str,
    owner: &str,
    check: &impl Fn(&str) -> TestResult<Value>,
) -> TestResult {
    let declaration =
        "vstd::prelude::verus! { impl Bounds { spec fn first(self) -> usize { self.low } } }";
    for (package, wrapped) in [(verified, true), (ordinary, true), (verified, false)] {
        let file = Path::new(package).join("src/lib.rs");
        let function = if wrapped {
            format!("vstd::prelude::verus! {{ {owner} }}")
        } else {
            owner.to_owned()
        };
        fs::write(root.join(&file), format!("{declaration}\n{function}"))?;
        if wrapped && package == verified {
            let report = check("reached foundation")?;
            let scope = report["scope"]
                .as_array()
                .context("missing verified function scope")?;
            let [selected] = scope.as_slice() else {
                return Err(format!("expected one verified function: {report}").into());
            };
            ensure!(
                selected["function"] == name
                    && selected["package"] == verified
                    && selected["file"] == json!(file),
                "{report}"
            );
        } else {
            check(&format!(
                "unsupported changed declaration or unowned executable in {}: verus! {{ impl Bounds (line 1) }}",
                file.display()
            ))?;
        }
        fs::write(root.join(file), "")?;
    }
    Ok(())
}

/// Qualify newly added multi-hop module routers while rejecting data-only or pre-existing mounts.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn nested_module_routers(name: &str) -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let write = |rel: &str, body: &str| -> TestResult {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(fs::write(path, body)?)
    };
    write(".gitignore", "/target/\n")?;
    write(
        "Cargo.toml",
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    write("src/lib.rs", "//! Root.\n")?;
    write("src/preexisting.rs", "pub fn hidden() -> u8 { 1 }\n")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "Initial")?;
    let tools = Verification {
        inventory: |_| Err(DiscoveryError::Io(io::Error::other("reached discovery"))),
        evaluate: unexpected_evaluate,
        foundation: |_, _| Ok(vec!["cargo build".to_owned()]),
    };

    write("src/lib.rs", "//! Root.\npub mod outer;\n")?;
    write(
        "src/outer/mod.rs",
        &format!("//! Outer.\npub mod {name};\n"),
    )?;
    write(
        &format!("src/outer/{name}.rs"),
        "//! Inner.\npub mod leaf;\n",
    )?;
    write(
        &format!("src/outer/{name}/leaf.rs"),
        "//! Leaf.\npub fn check() -> u8 { 1 }\n",
    )?;
    let routed = wire(run(None, Ok(root.clone()), &tools));
    ensure!(
        routed["status"] == "incomplete"
            && routed["error"] == "reached discovery"
            && routed["foundation_checks"] == json!(["cargo build"]),
        "{routed}"
    );
    let scope = routed["scope"].as_array().context("missing routed scope")?;
    let [selected] = scope.as_slice() else {
        return Err(format!("expected one routed function: {routed}").into());
    };
    ensure!(
        selected["function"] == format!("outer::{name}::leaf::check")
            && selected["file"] == format!("src/outer/{name}/leaf.rs"),
        "{routed}"
    );
    let events = Path::new(routed["events"].as_str().context("missing journal")?);
    let rows: Vec<Value> = fs::read_to_string(events)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let scope_event = rows
        .iter()
        .find(|row| row["kind"] == "scope_selected")
        .context("missing scope_selected event")?;
    let mut expected = vec![
        "src/lib.rs".to_owned(),
        "src/outer/mod.rs".to_owned(),
        format!("src/outer/{name}.rs"),
        format!("src/outer/{name}/leaf.rs"),
    ];
    expected.sort();
    ensure!(
        scope_event["details"]["declarations"] == json!(expected),
        "{scope_event}"
    );

    write(
        "src/outer/mod.rs",
        &format!("//! Outer.\npub mod {name};\nconst LIMIT: u8 = 1;\n"),
    )?;
    rejects_declaration(
        "src/outer/mod.rs",
        &wire(run(None, Ok(root.clone()), &tools)),
    )?;

    fs::remove_dir_all(root.join("src/outer"))?;
    write("src/lib.rs", "//! Root.\npub mod empty;\n")?;
    write("src/empty.rs", "//! Data only.\npub struct Empty;\n")?;
    rejects_declaration("src/lib.rs", &wire(run(None, Ok(root.clone()), &tools)))?;

    fs::remove_file(root.join("src/empty.rs"))?;
    write("src/lib.rs", "//! Root.\npub mod preexisting;\n")?;
    write(
        "src/preexisting.rs",
        "pub mod leaf;\npub fn hidden() -> u8 { 1 }\n",
    )?;
    write(
        "src/preexisting/leaf.rs",
        "//! Leaf.\npub fn check() -> u8 { 1 }\n",
    )?;
    rejects_declaration("src/lib.rs", &wire(run(None, Ok(root), &tools)))
}

/// Assert an incomplete declaration diagnostic names the exact failing source file.
fn rejects_declaration(file: &str, report: &Value) -> TestResult {
    let prefix = format!("unsupported changed declaration or unowned executable in {file}: ");
    ensure!(
        report["status"] == "incomplete"
            && report["error"]
                .as_str()
                .is_some_and(|message| message.starts_with(&prefix)),
        "{report}"
    );
    Ok(())
}

/// Skip integration tests, fixtures, docs, and non-workspace packages during diff scoping while
/// still rejecting orphan files in `src/` and weakened `clippy.toml` rules.
#[expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "end-to-end fixture verifies mixed, non-production-only, orphan, and clippy diffs"
)]
pub(super) fn skips_non_production_diff_files() -> TestResult {
    let tools = Verification {
        inventory,
        evaluate,
        foundation: |_, _| Ok(vec!["cargo check".to_owned()]),
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n/xtask/target/\n")?;
    fs::write(
        root.join("clippy.toml"),
        "disallowed-methods = [\"core::primitive::u8::saturating_add\"]\n",
    )?;
    fs::write(
        root.join("src/lib.rs"),
        "pub fn parse(x: u8) -> bool { x < 3 } pub fn other() -> bool { true }\n",
    )?;
    fs::write(root.join("expected"), "parse passed")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    // Mixed diff: production change alongside integration test, fixture, docs, and standalone xtask.
    fs::create_dir_all(root.join("tests/integration"))?;
    fs::create_dir_all(root.join("tests/fixtures"))?;
    fs::create_dir_all(root.join("docs"))?;
    fs::create_dir_all(root.join("xtask/src"))?;
    fs::write(
        root.join("src/lib.rs"),
        "pub fn parse(x: u8) -> bool { x > 3 } pub fn other() -> bool { true }\n",
    )?;
    fs::write(
        root.join("tests/integration/scenario.rs"),
        "#[test] fn end_to_end() {}\n",
    )?;
    fs::write(root.join("tests/fixtures/golden.json"), "{\"ok\":true}\n")?;
    fs::write(root.join("docs/notes.md"), "# Notes\n")?;
    fs::write(
        root.join("xtask/Cargo.toml"),
        "[package]\nname='xtask'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join("xtask/src/main.rs"), "fn main() {}\n")?;

    let mixed = wire(run(None, Ok(root.clone()), &tools));
    check_suite_outcome(&mixed, "parse", true)?;
    let skipped = mixed["skipped"]
        .as_array()
        .context("missing skipped entries")?;
    let skipped_pairs: Vec<(&str, &str)> = skipped
        .iter()
        .filter_map(|entry| Some((entry["path"].as_str()?, entry["reason"].as_str()?)))
        .collect();
    for expected in [
        ("docs/notes.md", "auxiliary non-Rust file"),
        ("tests/fixtures/golden.json", "auxiliary non-Rust file"),
        (
            "tests/integration/scenario.rs",
            "non-production Cargo target",
        ),
        ("xtask/Cargo.toml", "non-workspace Cargo manifest"),
        ("xtask/src/main.rs", "non-workspace Cargo package"),
    ] {
        ensure!(
            skipped_pairs.contains(&expected),
            "expected {expected:?} in skipped: {mixed}"
        );
    }

    // Commit everything, then edit only non-production files: diff run passes cleanly,
    // and checking an earlier commit ignores nominal drift in skipped non-production files.
    command(&root, "git", &["add", "."])?;
    commit(&root, "mixed commit")?;
    fs::write(
        root.join("tests/integration/scenario.rs"),
        "pub struct DriftedNonProd;\n#[test] fn end_to_end_v2() {}\n",
    )?;
    fs::write(root.join("docs/notes.md"), "# Updated Notes\n")?;
    fs::write(root.join("tests/fixtures/binary.bin"), b"\x89PNG\xff")?;
    let historical_with_non_prod_drift = wire(run(Some("HEAD"), Ok(root.clone()), &tools));
    ensure!(
        historical_with_non_prod_drift["status"] == "passed"
            && historical_with_non_prod_drift["scope"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1 && rows[0]["function"] == "parse"),
        "{historical_with_non_prod_drift}"
    );
    let non_prod_only = wire(run(None, Ok(root.clone()), &tools));
    ensure!(
        non_prod_only["status"] == "passed"
            && non_prod_only["scope"] == json!([])
            && non_prod_only["skipped"]
                .as_array()
                .is_some_and(|rows| rows.len() == 3),
        "{non_prod_only}"
    );

    // An orphan Rust file inside src/ must still fail closed.
    fs::write(root.join("src/orphan.rs"), "pub fn unused() {}\n")?;
    let orphan = wire(run(None, Ok(root.clone()), &tools));
    ensure!(
        orphan["status"] == "incomplete"
            && orphan["error"].as_str().is_some_and(
                |msg| msg.contains("no library or binary declares source src/orphan.rs")
            ),
        "{orphan}"
    );
    fs::remove_file(root.join("src/orphan.rs"))?;

    // Weakening clippy.toml must still fail closed.
    fs::write(root.join("clippy.toml"), "disallowed-methods = []\n")?;
    let weakened_clippy = wire(run(None, Ok(root), &tools));
    ensure!(
        weakened_clippy["status"] == "incomplete"
            && weakened_clippy["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("no qualification")),
        "{weakened_clippy}"
    );
    Ok(())
}

/// Record explicit zero-mutant evidence and pass cleanly when a selected trivial function has no mutants.
#[expect(
    clippy::indexing_slicing,
    reason = "read named fields from the JSON report fixture"
)]
pub(super) fn zero_mutant_function() -> TestResult {
    fn corrupt_run_journals(checkout_root: &Path) -> Result<(), DiscoveryError> {
        let rti_dir = checkout_root.join("target/rti");
        let entries =
            fs::read_dir(&rti_dir).map_err(|source| DiscoveryError::CheckoutResolve { source })?;
        for entry in entries {
            let events_path = entry
                .map_err(|source| DiscoveryError::CheckoutResolve { source })?
                .path()
                .join("events.jsonl");
            if events_path.exists() {
                fs::write(&events_path, "invalid journal\n")
                    .map_err(|source| DiscoveryError::CheckoutResolve { source })?;
            }
        }
        Ok(())
    }

    let tools = Verification {
        inventory: |_| Ok(Vec::new()),
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected declaration verification",
            )))
        },
        evaluate: unexpected_evaluate,
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn noop() {}\n")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    let request = single_fn("src/lib.rs", "noop");
    let report = wire(verify(&request, Ok(root.clone()), &tools));
    ensure!(
        report["status"] == "passed"
            && report["mutants"] == json!([])
            && report["zero_mutant_functions"]
                == json!([{
                    "function": "noop",
                    "file": "src/lib.rs",
                    "reason": "no viable mutation sites",
                }]),
        "{report}"
    );
    let journal = Path::new(report["events"].as_str().context("missing event path")?)
        .parent()
        .context("missing journal root")?;
    ensure!(Journal::replay(journal)? == Some(report));

    // Failing journal append on a non-superseded run must retain confirmed zero_mutant_functions.
    fs::remove_dir_all(root.join("target/rti"))?;
    let failing_journal = Verification {
        inventory: |checkout| {
            corrupt_run_journals(checkout.root())?;
            Ok(Vec::new())
        },
        ..tools
    };
    let incomplete = verify(&request, Ok(root.clone()), &failing_journal);
    ensure!(
        incomplete.outcome.status() == Status::Incomplete
            && incomplete.outcome.error().is_some()
            && verification_evidence(&incomplete).is_some_and(|ev| {
                ev.zero_mutant_functions.len() == 1
                    && ev
                        .zero_mutant_functions
                        .first()
                        .is_some_and(|entry| entry.function.as_inner() == "noop")
            }),
        "{incomplete:?}"
    );

    // Failing journal append after a superseding edit must discard zero_mutant_functions.
    fs::remove_dir_all(root.join("target/rti"))?;
    let superseded_journal = Verification {
        inventory: |checkout| {
            corrupt_run_journals(checkout.root())?;
            fs::write(
                checkout.root().join("src/lib.rs"),
                "pub fn noop() { /* edited */ }\n",
            )
            .map_err(|source| DiscoveryError::CheckoutResolve { source })?;
            Ok(Vec::new())
        },
        ..tools
    };
    let superseded = verify(&request, Ok(root), &superseded_journal);
    ensure!(
        superseded.outcome.status() == Status::Superseded
            && superseded.outcome.error().is_some()
            && superseded.outcome.evidence().is_none(),
        "{superseded:?}"
    );
    Ok(())
}

/// Reject blank foundation check names before storing claims and withdraw valid claims when journal recording fails.
pub(super) fn foundation_journal_rejection() -> TestResult {
    let tools = Verification {
        inventory: unexpected_discovery,
        foundation: |_, _| Ok(vec!["   ".to_owned()]),
        evaluate: unexpected_evaluate,
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='decl_fx'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(root.join("src/lib.rs"), "pub struct Initial;\n")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;
    fs::write(
        root.join("src/lib.rs"),
        "pub struct Initial;\npub struct Added;\n",
    )?;

    let report = run(None, Ok(root.clone()), &tools);
    ensure!(
        report.outcome.status() == Status::Incomplete
            && report.outcome.error().is_some()
            && report
                .outcome
                .evidence()
                .is_some_and(|evidence| evidence.foundation_checks.is_empty()),
        "{report:?}"
    );
    assert_replayed_report(&report)?;

    fs::remove_dir_all(root.join("target/rti"))?;
    let failing_journal = Verification {
        foundation: |checkout, _| {
            let rti_dir = checkout.root().join("target/rti");
            for entry in fs::read_dir(&rti_dir).map_err(FoundationError::runner)? {
                let events_path = entry
                    .map_err(FoundationError::runner)?
                    .path()
                    .join("events.jsonl");
                if events_path.exists() {
                    fs::write(&events_path, "invalid journal\n")
                        .map_err(FoundationError::runner)?;
                }
            }
            Ok(vec!["cargo check".to_owned()])
        },
        ..tools
    };
    let withdrawn = run(None, Ok(root), &failing_journal);
    ensure!(
        withdrawn.outcome.status() == Status::Incomplete
            && withdrawn.outcome.error().is_some()
            && withdrawn
                .outcome
                .evidence()
                .is_some_and(|evidence| evidence.foundation_checks.is_empty()),
        "{withdrawn:?}"
    );
    let journal = withdrawn
        .events
        .as_deref()
        .context("missing event path")?
        .parent()
        .context("missing journal root")?;
    ensure!(Journal::replay(journal).is_err());
    Ok(())
}

/// Exercise `--no-coverage --no-mutate` end-to-end through `verify_with_options` and `Journal::replay`:
/// passing, failing, missing-suite (`--fail-fast`), `#[ignore]`d suite, `CARGO_MANIFEST_DIR`,
/// `.rti-equivalents.toml` rejection without `--mutate`, and checkout supersession.
#[expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "end-to-end test verifies seven fast-mode contracts against one real Cargo checkout"
)]
pub(super) fn fast_aggregate_test_mode() -> TestResult {
    use super::{ExecutionMode, Request};

    let tools = Verification {
        inventory: unexpected_discovery,
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected declaration verification",
            )))
        },
        evaluate: unexpected_evaluate,
    };
    let fast = ExecutionMode::FastTests {
        fail_fast: false,
        jobs: None,
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fast_trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    let lib_source = "\
pub fn ok(x: i32) -> bool { x > 0 }\n\
pub fn broken(x: i32) -> bool { x > 0 }\n\
pub fn missing_prop(x: i32) -> bool { x == 0 }\n\
pub fn ignored_prop(x: i32) -> bool { x > 0 }\n\
pub fn mutates_source(x: i32) -> bool { x > 0 }\n\
#[cfg(test)] mod tests {\n\
    mod ok {\n\
        #[test] fn runs() {\n\
            assert!(std::env::var(\"CARGO_MANIFEST_DIR\").is_ok());\n\
            assert_eq!(std::env::var(\"CARGO_PKG_NAME\").as_deref(), Ok(\"fast_trial\"));\n\
            let _ = std::process::Command::new(\"/usr/bin/printf\").arg(\"hi\").status();\n\
            assert!(super::super::ok(1));\n\
        }\n\
    }\n\
    mod broken { #[test] fn fails() { assert!(!super::super::broken(1)); } }\n\
    mod missing_prop { #[test] fn runs() { assert!(super::super::missing_prop(0)); } }\n\
    mod ignored_prop { #[test] fn runs() { assert!(super::super::ignored_prop(1)); } }\n\
    mod mutates_source { #[test] fn drifts() { std::fs::write(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/lib.rs\"), \"// drifted\\n\").unwrap(); assert!(super::super::mutates_source(1)); } }\n\
}\n\
#[cfg(test)] mod proptests {\n\
    mod ok { #[test] fn runs() { assert!(super::super::ok(2)); } }\n\
    mod broken { #[test] fn runs() { assert!(super::super::broken(2)); } }\n\
    mod ignored_prop {\n\
        #[test]\n\
        #[ignore = \"saved transcript\\ntest proptests::ignored_prop::skipped ... ok\\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured;\"]\n\
        fn skipped() { panic!(\"must not pass\"); }\n\
    }\n\
    mod mutates_source { #[test] fn runs() { assert!(super::super::mutates_source(2)); } }\n\
}\n";
    fs::write(root.join("src/lib.rs"), lib_source)?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    let check_replay = |report: &Value| -> TestResult {
        let journal = Path::new(report["events"].as_str().context("missing event path")?)
            .parent()
            .context("missing journal root")?;
        ensure!(
            Journal::replay(journal)? == Some(report.clone()),
            "{report}"
        );
        Ok(())
    };

    // 1. Passing unit + property suites (including CARGO_MANIFEST_DIR).
    let passed = wire(verify_with_options(
        &single_fn("src/lib.rs", "ok"),
        fast,
        Ok(root.clone()),
        &tools,
    ));
    ensure!(
        passed["status"] == "passed"
            && passed["tests"]["passed"] == true
            && passed["tests"]["unit_tests"].as_u64() == Some(1)
            && passed["tests"]["property_tests"].as_u64() == Some(1),
        "{passed}"
    );
    check_replay(&passed)?;

    // 2. Failing test reports `failed` and replays cleanly.
    let failed = wire(verify_with_options(
        &single_fn("src/lib.rs", "broken"),
        fast,
        Ok(root.clone()),
        &tools,
    ));
    ensure!(
        failed["status"] == "failed"
            && failed["tests"]["passed"] == false
            && failed["tests"]["failures"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1),
        "{failed}"
    );
    check_replay(&failed)?;

    // 3. Missing suite under `--fail-fast` skips execution and reports 0 executed tests.
    let missing = wire(verify_with_options(
        &single_fn("src/lib.rs", "missing_prop"),
        ExecutionMode::FastTests {
            fail_fast: true,
            jobs: None,
        },
        Ok(root.clone()),
        &tools,
    ));
    ensure!(
        missing["status"] == "failed"
            && missing["tests"]["passed"] == false
            && missing["tests"]["unit_tests"].as_u64() == Some(0)
            && missing["tests"]["property_tests"].as_u64() == Some(0)
            && missing["tests"]["missing"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1),
        "{missing}"
    );
    check_replay(&missing)?;

    // 4. Multiline `#[ignore = "..."]` property test fails strict libtest verification and is not counted.
    let ignored = wire(verify_with_options(
        &single_fn("src/lib.rs", "ignored_prop"),
        fast,
        Ok(root.clone()),
        &tools,
    ));
    ensure!(
        ignored["status"] == "failed"
            && ignored["tests"]["passed"] == false
            && ignored["tests"]["unit_tests"].as_u64() == Some(1)
            && ignored["tests"]["property_tests"].as_u64() == Some(0),
        "{ignored}"
    );
    check_replay(&ignored)?;

    // 5. `.rti-equivalents.toml` edits must fail closed when mutation is disabled.
    fs::write(root.join(".rti-equivalents.toml"), "[[equivalent]]\n")?;
    let policy_rejected = wire(verify_with_options(
        &Request::Diff(None),
        fast,
        Ok(root.clone()),
        &tools,
    ));
    ensure!(
        policy_rejected["status"] == "incomplete"
            && policy_rejected["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("equivalence policy .rti-equivalents.toml changed")),
        "{policy_rejected}"
    );
    fs::remove_file(root.join(".rti-equivalents.toml"))?;

    // 6. A test mutating a tracked source file supersedes the run and drops `tests` evidence.
    let superseded = wire(verify_with_options(
        &single_fn("src/lib.rs", "mutates_source"),
        fast,
        Ok(root),
        &tools,
    ));
    ensure!(
        superseded["status"] == "superseded" && superseded.get("tests").is_none(),
        "{superseded}"
    );
    check_replay(&superseded)?;
    Ok(())
}

/// Exercise Round 2 source-attestation, `$OUT_DIR`, stale-cache freshness, and external-prefix guards.
pub(super) fn fast_mode_attestation_and_external_guards() -> TestResult {
    use super::ExecutionMode;

    let tools = Verification {
        inventory: unexpected_discovery,
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected declaration verification",
            )))
        },
        evaluate: unexpected_evaluate,
    };
    let fast = ExecutionMode::FastTests {
        fail_fast: false,
        jobs: None,
    };
    check_out_dir_and_freshness(&tools, fast)?;
    check_untracked_local_dep(&tools, fast)?;
    check_external_prefix_guards(&tools, fast)
}

/// Verify `$OUT_DIR` generated code, `cargo:rustc-env`, mtime-preserving edits, and untracked `build.rs` inputs.
#[expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "fixture verifies OUT_DIR, mtime-preserving edits, build.rs inputs, and rerun-if-changed against one crate"
)]
fn check_out_dir_and_freshness(tools: &Verification, fast: super::ExecutionMode) -> TestResult {
    use super::ExecutionMode;
    use crate::artifacts;
    use std::env;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='out_dir_fx'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(
        root.join(".gitignore"),
        "/target/\nignored_secret.txt\ndata/ignored_flag.txt\n",
    )?;
    fs::write(
        root.join("build.rs"),
        "fn main() {\n\
         let out = std::env::var(\"OUT_DIR\").unwrap();\n\
         let gen_path = format!(\"{out}/gen.rs\");\n\
         std::fs::write(&gen_path, \"pub const GEN: i32 = 1;\\n\").unwrap();\n\
         println!(\"cargo:rerun-if-changed=build.rs\");\n\
         println!(\"cargo:rerun-if-changed=.git/HEAD\");\n\
         println!(\"cargo:rerun-if-changed={gen_path}\");\n\
         println!(\"cargo:rerun-if-changed=/usr/bin/true\");\n\
         println!(\"cargo:rustc-env=CUSTOM_ENV=hello\");\n\
         }\n",
    )?;
    let lib_ok = "\
include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n\
pub fn check(x: i32) -> bool { x > 0 && GEN == 1 }\n\
#[cfg(test)] mod tests {\n\
    mod check { #[test] fn ok() { assert_eq!(std::env::var(\"CUSTOM_ENV\").as_deref(), Ok(\"hello\")); assert!(super::super::check(5)); assert!(!super::super::check(0)); } }\n\
}\n\
#[cfg(test)] mod proptests {\n\
    mod check { #[test] fn ok() { assert!(super::super::check(3)); assert!(!super::super::check(-1)); } }\n\
}\n";
    let lib_path = root.join("src/lib.rs");
    fs::write(&lib_path, lib_ok)?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    let fast_pass = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(fast_pass["status"] == "passed", "{fast_pass}");

    let cov_pass = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        ExecutionMode::Coverage {
            fail_fast: false,
            jobs: None,
            then_mutate: false,
        },
        Ok(root.clone()),
        tools,
    ));
    ensure!(cov_pass["status"] == "passed", "{cov_pass}");

    // Tampering directly with cached `$OUT_DIR/gen.rs` without changing `build.rs` must force a
    // producer refresh so stale/tampered generated code cannot override the captured tree.
    let configured_target =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let target_dirs = artifacts::cargo_target(&root, &configured_target)?;
    let mut tampered = false;
    let mut stack = vec![target_dirs.effective().to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|name| name == "gen.rs") {
                fs::write(&path, "pub const GEN: i32 = 99;\n")?;
                tampered = true;
            } else {
                // Ignore unrelated target files while locating generated `gen.rs`.
            }
        }
    }
    ensure!(tampered, "expected generated OUT_DIR/gen.rs in target/");
    let after_tamper = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(after_tamper["status"] == "passed", "{after_tamper}");

    // Mtime-preserving source edit (`x > 0` -> `x < 0`, exact same length) must invalidate cache and fail.
    let mtime_ref = root.join("target/.mtime-ref");
    fs::create_dir_all(root.join("target"))?;
    fs::copy(&lib_path, &mtime_ref)?;
    command(&root, "touch", &["-r", "src/lib.rs", "target/.mtime-ref"])?;
    fs::write(&lib_path, lib_ok.replace("x > 0", "x < 0"))?;
    command(&root, "touch", &["-r", "target/.mtime-ref", "src/lib.rs"])?;
    let stale_rebuilt = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(stale_rebuilt["status"] == "failed", "{stale_rebuilt}");

    // Git-ignored compile-time input in `build.rs` must be rejected by artifact attestation.
    fs::write(&lib_path, lib_ok)?;
    fs::write(root.join("ignored_secret.txt"), "secret")?;
    fs::write(
        root.join("build.rs"),
        "fn main() {\n\
         let _ = include_str!(\"ignored_secret.txt\");\n\
         let out = std::env::var(\"OUT_DIR\").unwrap();\n\
         std::fs::write(format!(\"{out}/gen.rs\"), \"pub const GEN: i32 = 1;\\n\").unwrap();\n\
         }\n",
    )?;
    let untracked_build = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        untracked_build["status"] == "incomplete"
            && untracked_build["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("ignored_secret.txt")),
        "{untracked_build}"
    );

    // Git-ignored `cargo:rerun-if-changed` input read at runtime by `build.rs` must also be rejected.
    fs::write(
        root.join("build.rs"),
        "fn main() {\n\
         println!(\"cargo:rerun-if-changed=ignored_secret.txt\");\n\
         println!(\"cargo:rustc-env=CUSTOM_ENV=hello\");\n\
         let _ = std::fs::read_to_string(\"ignored_secret.txt\");\n\
         let out = std::env::var(\"OUT_DIR\").unwrap();\n\
         std::fs::write(format!(\"{out}/gen.rs\"), \"pub const GEN: i32 = 1;\\n\").unwrap();\n\
         }\n",
    )?;
    let untracked_rerun = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        untracked_rerun["status"] == "incomplete"
            && untracked_rerun["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("ignored_secret.txt")),
        "{untracked_rerun}"
    );

    // Git-ignored file inside a `cargo:rerun-if-changed=<dir>` directory must also be rejected.
    fs::create_dir_all(root.join("data"))?;
    fs::write(root.join("data/keep.txt"), "ok")?;
    fs::write(root.join("data/ignored_flag.txt"), "secret")?;
    fs::write(
        root.join("build.rs"),
        "fn main() {\n\
         println!(\"cargo:rerun-if-changed=data\");\n\
         println!(\"cargo:rustc-env=CUSTOM_ENV=hello\");\n\
         let out = std::env::var(\"OUT_DIR\").unwrap();\n\
         std::fs::write(format!(\"{out}/gen.rs\"), \"pub const GEN: i32 = 1;\\n\").unwrap();\n\
         }\n",
    )?;
    let untracked_dir_rerun = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        untracked_dir_rerun["status"] == "incomplete"
            && untracked_dir_rerun["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("ignored_flag.txt")),
        "{untracked_dir_rerun}"
    );

    // Git-ignored symlink alias (`data/active.txt -> keep.txt`) must be rejected even though its target is tracked.
    fs::remove_file(root.join("data/ignored_flag.txt"))?;
    fs::write(
        root.join(".gitignore"),
        "/target/\nignored_secret.txt\ndata/ignored_flag.txt\ndata/active.txt\n",
    )?;
    command(&root, "git", &["add", "data/keep.txt", ".gitignore"])?;
    commit(&root, "track data keep")?;
    symlink("keep.txt", root.join("data/active.txt"))?;
    let ignored_symlink = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        ignored_symlink["status"] == "incomplete"
            && ignored_symlink["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("uncaptured symlink")),
        "{ignored_symlink}"
    );
    fs::remove_file(root.join("data/active.txt"))?;

    // Tracked directory symlink (`schemas/link -> ../shared`), `..`-prefixed symlink traversal,
    // and tracked dangling symlink (`schemas/gone -> nowhere`) inside `cargo:rerun-if-changed` must pass.
    fs::create_dir_all(root.join("shared"))?;
    fs::create_dir_all(root.join("schemas"))?;
    fs::write(root.join("shared/val.txt"), "ok")?;
    symlink("../shared", root.join("schemas/link"))?;
    symlink("nowhere", root.join("schemas/gone"))?;
    fs::write(
        root.join("build.rs"),
        "fn main() {\n\
         println!(\"cargo:rerun-if-changed=schemas\");\n\
         println!(\"cargo:rerun-if-changed=schemas/../schemas/link\");\n\
         println!(\"cargo:rustc-env=CUSTOM_ENV=hello\");\n\
         let out = std::env::var(\"OUT_DIR\").unwrap();\n\
         std::fs::write(format!(\"{out}/gen.rs\"), \"pub const GEN: i32 = 1;\\n\").unwrap();\n\
         }\n",
    )?;
    command(&root, "git", &["add", "shared", "schemas", "build.rs"])?;
    commit(&root, "track symlinked schema dir and dangling link")?;
    let tracked_dir_symlink = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        tracked_dir_symlink["status"] == "passed",
        "{tracked_dir_symlink}"
    );

    // Git-ignored directory symlink alias (`schemas/z_alias -> ../shared`) whose target was already
    // visited via `schemas/link` must still be caught and rejected (Fable R6 P1-2).
    fs::write(
        root.join(".gitignore"),
        "/target/\nignored_secret.txt\ndata/ignored_flag.txt\ndata/active.txt\nschemas/z_alias\n",
    )?;
    command(&root, "git", &["add", ".gitignore"])?;
    commit(&root, "ignore directory symlink alias")?;
    symlink("../shared", root.join("schemas/z_alias"))?;
    let ignored_dir_alias = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        ignored_dir_alias["status"] == "incomplete"
            && ignored_dir_alias["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("uncaptured symlink")),
        "{ignored_dir_alias}"
    );
    fs::remove_file(root.join("schemas/z_alias"))?;

    // Tracked self-referencing symlink (`schemas/self_loop -> self_loop`) must pass (Fable R7 P3-2).
    symlink("self_loop", root.join("schemas/self_loop"))?;
    command(&root, "git", &["add", "schemas/self_loop"])?;
    commit(&root, "track self-referencing symlink")?;
    let tracked_loop = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(tracked_loop["status"] == "passed", "{tracked_loop}");

    // Tracked symlink pointing through a Git-ignored second symlink (`schemas/hop -> ../current`,
    // `current -> shared`) must be rejected for both directory and file targets (Fable R7 P2-1).
    fs::write(
        root.join(".gitignore"),
        "/target/\nignored_secret.txt\ndata/ignored_flag.txt\ndata/active.txt\nschemas/z_alias\ncurrent\n",
    )?;
    symlink("../current", root.join("schemas/hop"))?;
    command(&root, "git", &["add", ".gitignore", "schemas/hop"])?;
    commit(&root, "track symlink into ignored hop")?;
    symlink("shared", root.join("current"))?;
    let ignored_hop = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root),
        tools,
    ));
    ensure!(
        ignored_hop["status"] == "incomplete"
            && ignored_hop["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("uncaptured symlink")),
        "{ignored_hop}"
    );
    Ok(())
}

/// Verify Git-ignored files in local workspace path dependencies are rejected by artifact attestation.
#[expect(
    clippy::indexing_slicing,
    reason = "fixture inspects named report fields"
)]
fn check_untracked_local_dep(tools: &Verification, fast: super::ExecutionMode) -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("dep/src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app_fx'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ndep = { path = 'dep' }\n",
    )?;
    fs::write(
        root.join("dep/Cargo.toml"),
        "[package]\nname='dep'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\ndep/src/hidden.rs\n")?;
    fs::write(
        root.join("dep/src/lib.rs"),
        "mod hidden;\npub fn t() -> i32 { hidden::T }\n",
    )?;
    fs::write(root.join("dep/src/hidden.rs"), "pub const T: i32 = 0;\n")?;
    fs::write(
        root.join("src/lib.rs"),
        "pub fn check(x: i32) -> bool { x > dep::t() }\n\
         #[cfg(test)] mod tests { mod check { #[test] fn ok() { assert!(super::super::check(1)); } } }\n\
         #[cfg(test)] mod proptests { mod check { #[test] fn ok() { assert!(super::super::check(2)); } } }\n",
    )?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;
    let dep_rejected = wire(verify_with_options(
        &single_fn("src/lib.rs", "check"),
        fast,
        Ok(root),
        tools,
    ));
    ensure!(
        dep_rejected["status"] == "incomplete"
            && dep_rejected["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("hidden.rs")),
        "{dep_rejected}"
    );
    Ok(())
}

/// Verify external shorthand collision rejection, canonical-prefix reservation,
/// `pub mod tests`, and `impl api::Tests` external test resolution.
#[expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "fixture verifies shorthand collisions, canonical-prefix reservation, mod tests, and impl Tests against one crate"
)]
fn check_external_prefix_guards(tools: &Verification, fast: super::ExecutionMode) -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("tests"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='ext_guard'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("src/lib.rs"),
        "pub struct Foo;\n\
         impl Foo { pub fn f() -> u8 { 0 } }\n\
         pub mod foo { pub fn f() -> u8 { 1 } }\n\
         pub struct Bar;\n\
         impl Bar { pub fn f() -> u8 { 4 } }\n\
         pub mod api {\n\
             pub struct Tests;\n\
             impl Tests {\n\
                 pub fn f() -> u8 { 3 }\n\
                 #[cfg(test)] pub fn _marker() {}\n\
             }\n\
             #[cfg(test)] mod tests { mod tests { mod f { #[test] fn ok() { assert_eq!(super::super::super::Tests::f(), 3); } } } }\n\
             #[cfg(test)] mod proptests { mod tests { mod f { #[test] fn ok() { assert_eq!(super::super::super::Tests::f(), 3); } } } }\n\
         }\n\
         pub mod tests {\n\
             pub mod bar { pub fn f() -> u8 { 5 } }\n\
             pub mod math {\n\
                 pub fn f() -> u8 { 2 }\n\
                 #[cfg(test)] mod tests { mod f { #[test] fn ok() { assert_eq!(super::super::f(), 2); } } }\n\
                 #[cfg(test)] mod proptests { mod f { #[test] fn ok() { assert_eq!(super::super::f(), 2); } } }\n\
             }\n\
         }\n",
    )?;
    fs::write(
        root.join("tests/unit.rs"),
        "mod foo { mod f { #[test] fn ok() { assert_eq!(ext_guard::foo::f(), 1); } } }\n\
         mod api { mod tests { mod f { #[test] fn regression() { panic!(\"api tests failure\"); } } } }\n\
         mod tests {\n\
             mod bar { mod f { #[test] fn ok() { assert_eq!(ext_guard::Bar::f(), 4); } } }\n\
             mod math { mod f { #[test] fn regression() { panic!(\"external failure\"); } } }\n\
         }\n",
    )?;
    fs::write(
        root.join("tests/property.rs"),
        "mod foo { mod f { #[test] fn ok() { assert_eq!(ext_guard::foo::f(), 1); } } }\n\
         mod tests { mod bar { mod f { #[test] fn ok() { assert_eq!(ext_guard::Bar::f(), 4); } } } }\n",
    )?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    let collision = wire(verify_with_options(
        &single_fn("src/lib.rs", "Foo::f"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        collision["status"] == "failed"
            && collision["tests"]["missing"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
        "{collision}"
    );

    // `tests::bar::f::` is `Bar::f`'s canonical unit prefix, so `tests::bar::f` must not claim it as shorthand.
    let reserved_canonical = wire(verify_with_options(
        &single_fn("src/lib.rs", "tests::bar::f"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        reserved_canonical["status"] == "failed"
            && reserved_canonical["tests"]["missing"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
        "{reserved_canonical}"
    );

    // `impl api::Tests { pub fn f() }` keeps exact shorthand `api::tests::f::` without stripping `tests::`.
    let impl_tests = wire(verify_with_options(
        &single_fn("src/lib.rs", "api::Tests::f"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        impl_tests["status"] == "failed"
            && impl_tests["tests"]["failures"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1),
        "{impl_tests}"
    );

    let mod_tests = wire(verify_with_options(
        &single_fn("src/lib.rs", "tests::math::f"),
        fast,
        Ok(root),
        tools,
    ));
    ensure!(
        mod_tests["status"] == "failed"
            && mod_tests["tests"]["failures"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1),
        "{mod_tests}"
    );
    Ok(())
}

/// Exercise Round 3 fixes: lib+bin+external tests (`CARGO_BIN_EXE_*` + top-level bin `.d`),
/// unselected target with unsupported impl owner, per-target shorthand isolation across workspace
/// members, and mixed warm/cold path-dependency cache persistence.
pub(super) fn round3_regression_guards() -> TestResult {
    use super::ExecutionMode;

    let tools = Verification {
        inventory: unexpected_discovery,
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected declaration verification",
            )))
        },
        evaluate: unexpected_evaluate,
    };
    let fast = ExecutionMode::FastTests {
        fail_fast: false,
        jobs: None,
    };
    check_lib_bin_external_and_unselected_target(&tools, fast)?;
    check_workspace_shorthands_and_mixed_cache(&tools, fast)?;
    check_incomplete_target_and_canonical_ambiguity(&tools, fast)
}

/// Verify that an unindexable sibling module disables external shorthands for its target (Astra #1)
/// and distinct owners sharing a canonical prefix fail closed (Astra #2).
fn check_incomplete_target_and_canonical_ambiguity(
    tools: &Verification,
    fast: super::ExecutionMode,
) -> TestResult {
    use super::Request;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("tests"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='inc_guard'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("src/lib.rs"),
        "pub struct Foo;\nimpl Foo { pub fn f() -> u8 { 0 } }\npub mod foo;\n",
    )?;
    fs::write(
        root.join("src/foo.rs"),
        "pub fn f() -> u8 { 1 }\ntrait Marker { fn mark(); }\nimpl Marker for fn() { fn mark() {} }\n",
    )?;
    let ext = "mod foo { mod f { #[test] fn ok() { assert_eq!(inc_guard::foo::f(), 1); } } }\n";
    fs::write(root.join("tests/unit.rs"), ext)?;
    fs::write(root.join("tests/property.rs"), ext)?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    let run_fast = |req: &Request<'_>| verify_with_options(req, fast, Ok(root.clone()), tools);

    // Unindexable sibling `src/foo.rs` disables shorthands for target `inc_guard`, so `Foo::f` cannot steal `foo::f::ok`.
    let blocked = run_fast(&single_fn("src/lib.rs", "Foo::f"));
    ensure!(
        blocked.outcome.status() == Status::Failed
            && blocked.outcome.evidence().is_some_and(|evidence| {
                matches!(&evidence.detail, RunEvidence::FastTests(tests) if !tests.missing.is_empty())
            }),
        "{blocked:?}"
    );

    // Distinct owners `Tests::f` and `mod tests { pub fn f() }` share canonical `tests::tests::f::` and must fail closed.
    fs::write(
        root.join("src/lib.rs"),
        "pub struct Tests;\nimpl Tests { pub fn f() -> u8 { 0 } }\npub mod tests { pub fn f() -> u8 { 1 } }\n",
    )?;
    let ambiguous = run_fast(&single_fn("src/lib.rs", "Tests::f"));
    ensure!(
        ambiguous.outcome.status() == Status::Incomplete,
        "{ambiguous:?}"
    );

    // Cross-suite canonical collision (`Proptests::f` unit `tests::proptests::f::` vs `tests::f` property `tests::proptests::f::`).
    fs::write(
        root.join("src/lib.rs"),
        "pub struct Proptests;\nimpl Proptests { pub fn f() -> u8 { 0 } }\npub mod tests { pub fn f() -> u8 { 1 } }\n",
    )?;
    let cross_suite = run_fast(&single_fn("src/lib.rs", "Proptests::f"));
    ensure!(
        cross_suite.outcome.status() == Status::Incomplete,
        "{cross_suite:?}"
    );

    // Unindexable root `src/lib.rs` must not block inline suites in a child file module `src/foo.rs` (Fable R6 P2-1).
    fs::remove_file(root.join("tests/unit.rs"))?;
    fs::remove_file(root.join("tests/property.rs"))?;
    fs::write(
        root.join("src/lib.rs"),
        "pub mod foo;\ntrait Marker { fn m(); }\nimpl Marker for fn() { fn m() {} }\n",
    )?;
    fs::write(
        root.join("src/foo.rs"),
        "pub fn check(x: i32) -> bool { x > 0 }\n\
         #[cfg(test)] mod tests { mod check { #[test] fn ok() { assert!(super::super::check(1)); } } }\n\
         #[cfg(test)] mod proptests { mod check { #[test] fn ok() { assert!(super::super::check(2)); } } }\n",
    )?;
    let child_module_pass = run_fast(&single_fn("src/foo.rs", "foo::check"));
    ensure!(
        child_module_pass.outcome.status() == Status::Passed,
        "{child_module_pass:?}"
    );

    // Separate Cargo targets (`lib` vs `bin`) with identical normalized owners (`Url::parse` vs `URL::parse`) do not collide.
    fs::remove_file(root.join("src/foo.rs"))?;
    fs::write(
        root.join("src/lib.rs"),
        "pub struct Url;\nimpl Url { pub fn parse() -> u8 { 1 } }\n\
         #[cfg(test)] mod tests { mod url { mod parse { #[test] fn ok() { println!(\"captured stdout\"); assert_eq!(super::super::super::Url::parse(), 1); } } } }\n\
         #[cfg(test)] mod proptests { mod url { mod parse { #[test] fn ok() { assert_eq!(super::super::super::Url::parse(), 1); } } } }\n",
    )?;
    fs::write(
        root.join("src/main.rs"),
        "pub struct URL;\nimpl URL { pub fn parse() -> u8 { 2 } }\nfn main() {}\n\
         #[cfg(test)] mod tests { mod url { mod parse { #[test] fn ok() { assert_eq!(super::super::super::URL::parse(), 2); } } } }\n\
         #[cfg(test)] mod proptests { mod url { mod parse { #[test] fn ok() { assert_eq!(super::super::super::URL::parse(), 2); } } } }\n",
    )?;
    let separate_targets = run_fast(&Request::AllFunctions);
    ensure!(
        separate_targets.outcome.status() == Status::Passed,
        "{separate_targets:?}"
    );
    Ok(())
}

/// Verify lib+bin crate with external `tests/unit.rs` + `tests/property.rs` using `CARGO_BIN_EXE_*`
/// and an unselected bin target with an unsupported `fn()` impl passes cold/warm `--fast` and `--coverage`.
#[expect(
    clippy::indexing_slicing,
    reason = "fixture inspects named report fields"
)]
fn check_lib_bin_external_and_unselected_target(
    tools: &Verification,
    fast: super::ExecutionMode,
) -> TestResult {
    use super::ExecutionMode;
    use crate::artifacts;
    use std::env;
    use std::path::PathBuf;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src/bin"))?;
    fs::create_dir_all(root.join("tests"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='combo-fx'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("src/lib.rs"),
        "pub fn check(x: i32) -> bool { if x > 0 { true } else { false } }\n",
    )?;
    fs::write(
        root.join("src/main.rs"),
        "fn main() { let _ = combo_fx::check(1); }\n",
    )?;
    fs::write(
        root.join("src/bin/unselected_fn_impl.rs"),
        "trait Marker {}\nimpl Marker for fn() {}\nfn main() {}\n",
    )?;
    let ext_test = "\
mod check {\n\
    #[test]\n\
    fn ok() {\n\
        assert!(std::env::var(\"CARGO_BIN_EXE_combo-fx\").is_ok());\n\
        assert_eq!(std::env::var(\"CARGO_PKG_NAME\").as_deref(), Ok(\"combo-fx\"));\n\
        assert!(combo_fx::check(1));\n\
        assert!(!combo_fx::check(0));\n\
    }\n\
}\n";
    fs::write(root.join("tests/unit.rs"), ext_test)?;
    fs::write(root.join("tests/property.rs"), ext_test)?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    let req = single_fn("src/lib.rs", "check");
    let fast_cold = wire(verify_with_options(&req, fast, Ok(root.clone()), tools));
    ensure!(fast_cold["status"] == "passed", "{fast_cold}");

    let fast_warm = wire(verify_with_options(&req, fast, Ok(root.clone()), tools));
    ensure!(fast_warm["status"] == "passed", "{fast_warm}");

    // Editing `src/main.rs` and running `cargo build` outside RTI must refresh cleanly on the next `--fast` run.
    fs::write(
        root.join("src/main.rs"),
        "fn main() { let _ = combo_fx::check(2); }\n",
    )?;
    command(&root, "cargo", &["build", "--locked"])?;
    let after_cargo_build = wire(verify_with_options(&req, fast, Ok(root.clone()), tools));
    ensure!(
        after_cargo_build["status"] == "passed",
        "{after_cargo_build}"
    );

    // Removing only the unit's `out/combo_fx.d` while leaving binary + fingerprint intact must self-heal on `--fast`.
    let configured_target =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let target_dirs = artifacts::cargo_target(&root, &configured_target)?;
    let mut removed_bin_dep = false;
    let mut dep_stack = vec![target_dirs.effective().to_path_buf()];
    while let Some(dir) = dep_stack.pop() {
        for entry in fs::read_dir(&dir)?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dep_stack.push(path);
            } else if path.file_name().is_some_and(|name| name == "combo_fx.d") {
                fs::remove_file(&path)?;
                removed_bin_dep = true;
            } else {
                // Skip unrelated files while locating `combo_fx.d`.
            }
        }
    }
    ensure!(removed_bin_dep, "expected combo_fx.d in target/");
    let after_missing_dep = wire(verify_with_options(&req, fast, Ok(root.clone()), tools));
    ensure!(
        after_missing_dep["status"] == "passed",
        "{after_missing_dep}"
    );

    let cov_pass = wire(verify_with_options(
        &req,
        ExecutionMode::Coverage {
            fail_fast: false,
            jobs: None,
            then_mutate: false,
        },
        Ok(root),
        tools,
    ));
    ensure!(cov_pass["status"] == "passed", "{cov_pass}");
    Ok(())
}

/// Verify per-target external shorthand isolation across workspace members and mixed warm/cold cache updates.
#[expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "workspace fixture inspects named report fields across fast, coverage, mutation, and mixed cache checks"
)]
fn check_workspace_shorthands_and_mixed_cache(
    tools: &Verification,
    fast: super::ExecutionMode,
) -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    for dir in [
        "pkg_a/src",
        "pkg_a/tests",
        "pkg_b/src",
        "pkg_b/tests",
        "dep_one/src",
        "dep_two/src",
    ] {
        fs::create_dir_all(root.join(dir))?;
    }
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['pkg_a', 'pkg_b', 'dep_one', 'dep_two']\nresolver = '2'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("dep_one/Cargo.toml"),
        "[package]\nname='dep_one'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join("dep_one/src/lib.rs"), "pub fn a() -> u8 { 1 }\n")?;
    fs::write(
        root.join("dep_two/Cargo.toml"),
        "[package]\nname='dep_two'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join("dep_two/src/lib.rs"), "pub fn b() -> u8 { 2 }\n")?;
    fs::write(
        root.join("pkg_a/Cargo.toml"),
        "[package]\nname='pkg_a'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(
        root.join("pkg_a/src/lib.rs"),
        "pub struct Foo;\nimpl Foo { pub fn f() -> u8 { 1 } }\n",
    )?;
    let first_pkg_test =
        "mod foo { mod f { #[test] fn ok() { assert_eq!(pkg_a::Foo::f(), 1); } } }\n";
    fs::write(root.join("pkg_a/tests/unit.rs"), first_pkg_test)?;
    fs::write(root.join("pkg_a/tests/property.rs"), first_pkg_test)?;
    fs::write(
        root.join("pkg_b/Cargo.toml"),
        "[package]\nname='pkg_b'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ndep_one = { path = '../dep_one' }\ndep_two = { path = '../dep_two' }\n",
    )?;
    fs::write(
        root.join("pkg_b/src/lib.rs"),
        "pub mod foo { pub fn f() -> u8 { dep_one::a().wrapping_add(dep_two::b()) } }\n",
    )?;
    let second_pkg_test =
        "mod foo { mod f { #[test] fn ok() { assert!(pkg_b::foo::f() >= 3); } } }\n";
    fs::write(root.join("pkg_b/tests/unit.rs"), second_pkg_test)?;
    fs::write(root.join("pkg_b/tests/property.rs"), second_pkg_test)?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    // Per-target isolation: `pkg_a::Foo::f` and `pkg_b::foo::f` both use `foo::f::` without colliding.
    let pkg_a_pass = wire(verify_with_options(
        &single_fn("pkg_a/src/lib.rs", "Foo::f"),
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(pkg_a_pass["status"] == "passed", "{pkg_a_pass}");

    let pkg_b_req = single_fn("pkg_b/src/lib.rs", "foo::f");
    let pkg_b_warm = wire(verify_with_options(
        &pkg_b_req,
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(pkg_b_warm["status"] == "passed", "{pkg_b_warm}");

    // Batched multi-package request exercises --fast, --coverage, and single-call --mutate across workspace members.
    let multi_pkg_req = batch_fns(
        ("pkg_b/src/lib.rs", "foo::f"),
        &[("pkg_a/src/lib.rs", "Foo::f")],
    )?;
    let multi_pkg_fast = wire(verify_with_options(
        &multi_pkg_req,
        fast,
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        multi_pkg_fast["status"] == "passed"
            && multi_pkg_fast["scope"]
                .as_array()
                .is_some_and(|rows| rows.len() == 2
                    && rows[0]["package"] == "pkg_a"
                    && rows[1]["package"] == "pkg_b"),
        "{multi_pkg_fast}"
    );
    let multi_pkg_cov = wire(verify_with_options(
        &multi_pkg_req,
        super::ExecutionMode::Coverage {
            fail_fast: false,
            jobs: None,
            then_mutate: false,
        },
        Ok(root.clone()),
        tools,
    ));
    ensure!(
        multi_pkg_cov["status"] == "passed"
            && multi_pkg_cov["coverage"]
                .as_array()
                .is_some_and(|rows| rows.len() == 2
                    && rows.iter().all(|row| row["passed"] == true)),
        "{multi_pkg_cov}"
    );
    verify_multi_package_mutation(&root, &multi_pkg_req)?;

    // Mixed warm/cold cache scenario: edit `dep_one` and build outside RTI via `cargo test`,
    // then edit `dep_two` and rerun RTI — RTI must persist freshly built `dep_two` while refreshing `dep_one`.
    fs::write(root.join("dep_one/src/lib.rs"), "pub fn a() -> u8 { 10 }\n")?;
    command(
        &root,
        "cargo",
        &["test", "--locked", "-p", "pkg_b", "--no-run"],
    )?;
    fs::write(root.join("dep_two/src/lib.rs"), "pub fn b() -> u8 { 20 }\n")?;
    let mixed_pass = wire(verify_with_options(&pkg_b_req, fast, Ok(root), tools));
    ensure!(mixed_pass["status"] == "passed", "{mixed_pass}");
    Ok(())
}

/// Verify `driver::verify` stays mutation-only on a real repository while `ExecutionMode::default()` enables both phases.
#[expect(
    clippy::indexing_slicing,
    reason = "fixture inspects named report keys"
)]
pub(super) fn verify_runs_mutation_only() -> TestResult {
    use super::ExecutionMode;

    ensure!(
        ExecutionMode::default()
            == ExecutionMode::Coverage {
                fail_fast: false,
                jobs: None,
                then_mutate: true,
            }
    );
    let tools = Verification {
        inventory: |_| Ok(Vec::new()),
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected foundation",
            )))
        },
        evaluate: unexpected_evaluate,
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='verify_mut_only'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn noop() {}\n")?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    let report = wire(verify(&single_fn("src/lib.rs", "noop"), Ok(root), &tools));
    ensure!(
        report["status"] == "passed"
            && report.get("coverage").is_none()
            && report.get("tests").is_none(),
        "{report}"
    );
    Ok(())
}

/// Construct a synthetic Rust mutation candidate located by substring match in `relative_path`.
fn make_candidate(
    root: &Path,
    id: &str,
    pkg: &str,
    relative_path: &str,
    needle: &str,
    replacement: &str,
) -> Result<Candidate, DiscoveryError> {
    use crate::workspace::PackageName;

    let text = fs::read_to_string(root.join(relative_path))?;
    let start = text.find(needle).ok_or_else(|| {
        DiscoveryError::Io(io::Error::other(format!(
            "missing {needle} in {relative_path}"
        )))
    })?;
    let end = start
        .checked_add(needle.len())
        .ok_or_else(|| DiscoveryError::Io(io::Error::other("span overflow")))?;
    Ok(Candidate {
        id: MutantId::try_new(id.to_owned())
            .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
        campaign: MutationCampaign::Rust,
        package: PackageName::try_new(pkg.to_owned())
            .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
        file: SourcePath::try_new(relative_path.to_owned())
            .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
        function: None,
        substitution: Arc::new(
            SourceSubstitution::try_new(
                EditSpan::try_new(start, end)
                    .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
                needle.to_owned(),
                replacement.to_owned(),
            )
            .map_err(|err| DiscoveryError::Io(io::Error::other(err)))?,
        ),
    })
}

/// Verify multi-package batched `--mutate` invokes discovery and evaluation once across both members.
#[expect(
    clippy::indexing_slicing,
    reason = "fixture inspects named report fields"
)]
fn verify_multi_package_mutation(root: &Path, request: &Request<'_>) -> TestResult {
    use super::ExecutionMode;
    use core::sync::atomic::{AtomicUsize, Ordering};

    static PKG_INVENTORY_CALLS: AtomicUsize = AtomicUsize::new(0);
    static PKG_EVALUATE_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn pkg_inventory(checkout: &Checkout) -> Result<Vec<Candidate>, DiscoveryError> {
        let _prev = PKG_INVENTORY_CALLS.fetch_add(1, Ordering::SeqCst);
        let base = checkout.root();
        Ok(vec![
            make_candidate(base, "m-pkg-a", "pkg_a", "pkg_a/src/lib.rs", "1", "0")?,
            make_candidate(
                base,
                "m-pkg-b",
                "pkg_b",
                "pkg_b/src/lib.rs",
                "dep_one::a().wrapping_add(dep_two::b())",
                "0",
            )?,
        ])
    }

    fn pkg_evaluate(
        checkout: &Checkout,
        _cargo_target: &Path,
        output: &Path,
        selected: &[Challenge],
        _jobs: Option<NonZeroUsize>,
        observations: &mut Vec<Observation>,
    ) -> Result<(), ExecutionError> {
        let _prev = PKG_EVALUATE_CALLS.fetch_add(1, Ordering::SeqCst);
        let ids: Vec<&str> = selected
            .iter()
            .map(|challenge| challenge.candidate.id.as_inner().as_str())
            .collect();
        if ids != ["m-pkg-a", "m-pkg-b"] {
            return Err(ExecutionError::Io(io::Error::other(format!(
                "unexpected multi-package mutant set: {ids:?}"
            ))));
        }
        let journal = Journal::open(output, checkout.tree())?;
        for challenge in selected {
            let obs = Observation {
                id: challenge.candidate.id.clone(),
                evidence: CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed),
                detail: json!({"package": challenge.candidate.package}),
            };
            attest(&journal, &obs)?;
            observations.push(obs);
        }
        Ok(())
    }

    PKG_INVENTORY_CALLS.store(0, Ordering::SeqCst);
    PKG_EVALUATE_CALLS.store(0, Ordering::SeqCst);
    let mut_tools = Verification {
        inventory: pkg_inventory,
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected foundation",
            )))
        },
        evaluate: pkg_evaluate,
    };
    let report = wire(verify_with_options(
        request,
        ExecutionMode::MutationOnly { jobs: None },
        Ok(root.to_path_buf()),
        &mut_tools,
    ));
    ensure!(
        report["status"] == "passed"
            && PKG_INVENTORY_CALLS.load(Ordering::SeqCst) == 1
            && PKG_EVALUATE_CALLS.load(Ordering::SeqCst) == 1
            && report["mutants"]
                .as_array()
                .is_some_and(|rows| rows.len() == 2),
        "{report}"
    );
    assert_replayed_events(report)
}

/// Verify repeatable `--function` batching across files, lib+bin targets, `--fast`, `--coverage`,
/// deduplicated `--mutate`, deterministic `OwnerKey` ordering, colliding-name qualification,
/// and fail-closed invalid batches.
#[expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "end-to-end fixture verifies multi-file, multi-target batching across fast, coverage, mutate, and error paths"
)]
pub(super) fn batched_named_functions() -> TestResult {
    use super::ExecutionMode;
    use core::sync::atomic::{AtomicUsize, Ordering};

    static INVENTORY_CALLS: AtomicUsize = AtomicUsize::new(0);
    static EVALUATE_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn batch_inventory(checkout: &Checkout) -> Result<Vec<Candidate>, DiscoveryError> {
        let _prev = INVENTORY_CALLS.fetch_add(1, Ordering::SeqCst);
        let root = checkout.root();
        Ok(vec![
            make_candidate(root, "m-alpha", "batch_fx", "src/lib.rs", "x > 1", "x >= 1")?,
            make_candidate(root, "m-beta", "batch_fx", "src/lib.rs", "y > 2", "y >= 2")?,
            make_candidate(
                root,
                "m-gamma",
                "batch_fx",
                "src/extra.rs",
                "z > 3",
                "z >= 3",
            )?,
            make_candidate(root, "m-run", "batch_fx", "src/main.rs", "v > 4", "v >= 4")?,
        ])
    }

    fn batch_evaluate(
        checkout: &Checkout,
        _cargo_target: &Path,
        output: &Path,
        selected: &[Challenge],
        _jobs: Option<NonZeroUsize>,
        observations: &mut Vec<Observation>,
    ) -> Result<(), ExecutionError> {
        let _prev = EVALUATE_CALLS.fetch_add(1, Ordering::SeqCst);
        let expected_specs = [
            (
                "m-alpha",
                TargetKind::Lib,
                "tests::alpha::",
                "proptests::alpha::",
            ),
            (
                "m-beta",
                TargetKind::Lib,
                "tests::beta::",
                "proptests::beta::",
            ),
            (
                "m-gamma",
                TargetKind::Lib,
                "extra::tests::gamma::",
                "extra::proptests::gamma::",
            ),
            ("m-run", TargetKind::Bin, "tests::run::", "proptests::run::"),
        ];
        if selected.len() != expected_specs.len() {
            return Err(ExecutionError::Io(io::Error::other(format!(
                "expected {} batched challenges, got {}",
                expected_specs.len(),
                selected.len()
            ))));
        }
        let journal = Journal::open(output, checkout.tree())?;
        for (challenge, &(id, kind, unit, prop)) in selected.iter().zip(&expected_specs) {
            let units: Vec<&str> = challenge
                .unit_prefixes
                .iter()
                .map(|prefix| prefix.as_inner().as_str())
                .collect();
            let props: Vec<&str> = challenge
                .property_prefixes
                .iter()
                .map(|prefix| prefix.as_inner().as_str())
                .collect();
            if !(challenge.candidate.id.as_inner() == id
                && challenge.target_kind == kind
                && units == [unit]
                && props == [prop])
            {
                return Err(ExecutionError::Io(io::Error::other(format!(
                    "unexpected challenge metadata for {id}: kind={:?} units={units:?} props={props:?}",
                    challenge.target_kind
                ))));
            }
            let obs = Observation {
                id: challenge.candidate.id.clone(),
                evidence: CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed),
                detail: json!({"batched": true}),
            };
            attest(&journal, &obs)?;
            observations.push(obs);
        }
        Ok(())
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='batch_fx'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("src/lib.rs"),
        "pub mod extra;\n\
         pub fn alpha(x: i32) -> bool { if x > 1 { true } else { false } }\n\
         pub fn beta(y: i32) -> bool { if y > 2 { true } else { false } }\n\
         pub fn run(w: i32) -> bool { w > 0 }\n\
         pub struct Boxed<T>(pub T);\n\
         impl<T: Copy> Boxed<T> { pub fn get(&self) -> T { self.0 } }\n\
         pub struct Pair<T>(pub T);\n\
         impl Pair<u8> { pub fn val(&self) -> u8 { self.0 } }\n\
         impl Pair<u16> { pub fn val(&self) -> u16 { self.0 } }\n\
         #[expect(dead_code, reason = \"fixture exercises private direct-test rejection\")]\n\
         fn priv_bad() -> bool { true }\n\
         pub fn unselected_legacy() -> bool { false }\n\
         #[cfg(test)] mod tests {\n\
             mod alpha { #[test] fn ok() { assert!(super::super::alpha(2)); assert!(!super::super::alpha(1)); } }\n\
             mod beta { #[test] fn ok() { assert!(super::super::beta(3)); assert!(!super::super::beta(2)); } }\n\
             mod run { #[test] fn ok() { assert!(super::super::run(1)); } }\n\
             mod priv_bad { #[test] fn direct() { assert!(super::super::priv_bad()); } }\n\
         }\n\
         #[cfg(test)] mod proptests {\n\
             mod alpha { #[test] fn ok() { assert!(super::super::alpha(2)); assert!(!super::super::alpha(1)); } }\n\
             mod beta { #[test] fn ok() { assert!(super::super::beta(3)); assert!(!super::super::beta(2)); } }\n\
         }\n",
    )?;
    fs::write(
        root.join("src/extra.rs"),
        "pub fn gamma(z: i32) -> bool { if z > 3 { true } else { false } }\n\
         #[cfg(test)] mod tests { mod gamma { #[test] fn ok() { assert!(super::super::gamma(4)); assert!(!super::super::gamma(3)); } } }\n\
         #[cfg(test)] mod proptests { mod gamma { #[test] fn ok() { assert!(super::super::gamma(4)); assert!(!super::super::gamma(3)); } } }\n",
    )?;
    fs::write(
        root.join("src/main.rs"),
        "pub fn run(v: i32) -> bool { if v > 4 { true } else { false } }\n\
         fn main() { let _ = run(5); }\n\
         #[cfg(test)] mod tests { mod run { #[test] fn ok() { assert!(super::super::run(5)); assert!(!super::super::run(4)); } } }\n\
         #[cfg(test)] mod proptests { mod run { #[test] fn ok() { assert!(super::super::run(5)); assert!(!super::super::run(4)); } } }\n",
    )?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    let tools = Verification {
        inventory: batch_inventory,
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected foundation",
            )))
        },
        evaluate: batch_evaluate,
    };

    // Unsorted multi-file, multi-target request (lib + bin) resolves into canonical OwnerKey order.
    let multi_req = batch_fns(
        ("src/lib.rs", "beta"),
        &[
            ("src/lib.rs", "alpha"),
            ("src/extra.rs", "extra::gamma"),
            ("src/main.rs", "run"),
        ],
    )?;
    let expected_order = [
        ("src/main.rs", "run"),
        ("src/extra.rs", "extra::gamma"),
        ("src/lib.rs", "alpha"),
        ("src/lib.rs", "beta"),
    ];

    // 1. Batched `--fast` mode passes all 4 functions in one run while ignoring unselected legacy items.
    let fast_report = wire(verify_with_options(
        &multi_req,
        ExecutionMode::FastTests {
            fail_fast: false,
            jobs: None,
        },
        Ok(root.clone()),
        &tools,
    ));
    let fast_scope: Vec<(&str, &str)> = fast_report["scope"]
        .as_array()
        .context("missing fast scope")?
        .iter()
        .filter_map(|row| Some((row["file"].as_str()?, row["function"].as_str()?)))
        .collect();
    ensure!(
        fast_report["status"] == "passed"
            && fast_scope == expected_order
            && fast_report["scope_request"]["kind"] == "functions"
            && fast_report["tests"]["passed"] == true,
        "{fast_report}"
    );

    // 1b. Colliding identities across `src/lib.rs::run` and `src/main.rs::run` qualify missing-suite diagnostics by file.
    let colliding_req = batch_fns(("src/lib.rs", "run"), &[("src/main.rs", "run")])?;
    let colliding_fast = wire(verify_with_options(
        &colliding_req,
        ExecutionMode::FastTests {
            fail_fast: false,
            jobs: None,
        },
        Ok(root.clone()),
        &tools,
    ));
    ensure!(
        colliding_fast["status"] == "failed"
            && colliding_fast["tests"]["missing"]
                .as_array()
                .is_some_and(|rows| rows
                    .iter()
                    .any(|item| item == "missing property tests for run in src/lib.rs")),
        "{colliding_fast}"
    );

    // 2. Batched `--coverage` mode measures all 4 functions in one invocation.
    let cov_report = wire(verify_with_options(
        &multi_req,
        ExecutionMode::Coverage {
            fail_fast: false,
            jobs: None,
            then_mutate: false,
        },
        Ok(root.clone()),
        &tools,
    ));
    ensure!(
        cov_report["status"] == "passed"
            && cov_report["coverage"]
                .as_array()
                .is_some_and(|rows| rows.len() == 4
                    && rows.iter().all(|row| row["passed"] == true)),
        "{cov_report}"
    );

    // 3. Batched `--mutate` mode calls inventory and evaluate exactly once across all 4 functions.
    INVENTORY_CALLS.store(0, Ordering::SeqCst);
    EVALUATE_CALLS.store(0, Ordering::SeqCst);
    let mut_report = wire(verify_with_options(
        &multi_req,
        ExecutionMode::MutationOnly { jobs: None },
        Ok(root.clone()),
        &tools,
    ));
    let mut_ids: Vec<&str> = mut_report["mutants"]
        .as_array()
        .context("missing mutants")?
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    ensure!(
        mut_report["status"] == "passed"
            && INVENTORY_CALLS.load(Ordering::SeqCst) == 1
            && EVALUATE_CALLS.load(Ordering::SeqCst) == 1
            && mut_ids == ["m-alpha", "m-beta", "m-gamma", "m-run"],
        "{mut_report}"
    );
    assert_replayed_events(mut_report)?;

    // 4. Fail-closed diagnostics for duplicate aliases, missing file/function, private direct tests,
    //    ambiguity, and malformed generics.
    INVENTORY_CALLS.store(0, Ordering::SeqCst);
    EVALUATE_CALLS.store(0, Ordering::SeqCst);
    let mutate_only = ExecutionMode::MutationOnly { jobs: None };
    for (req, expected_fragment) in [
        (
            batch_fns(("src/lib.rs", "alpha"), &[("./src//lib.rs", "alpha")])?,
            "duplicate --function selection alpha in src/lib.rs",
        ),
        (
            batch_fns(
                ("src/lib.rs", "Boxed<T>::get"),
                &[("src/lib.rs", "Boxed::get")],
            )?,
            "duplicate --function selection Boxed < T >::get in src/lib.rs",
        ),
        (
            batch_fns(("src/lib.rs", "alpha"), &[("src/lib.rs", "missing_fn")])?,
            "no production function missing_fn",
        ),
        (
            batch_fns(("src/lib.rs", "alpha"), &[("src/missing.rs", "nope")])?,
            "missing from the captured working tree",
        ),
        (
            batch_fns(("src/lib.rs", "alpha"), &[("src/lib.rs", "priv_bad")])?,
            "private function priv_bad",
        ),
        (
            batch_fns(("src/lib.rs", "alpha"), &[("src/lib.rs", "Pair::val")])?,
            "ambiguous production function Pair::val",
        ),
        (
            batch_fns(("src/lib.rs", "alpha"), &[("src/lib.rs", "beta<oops")])?,
            "no production function beta<oops",
        ),
    ] {
        let rejected = wire(verify_with_options(
            &req,
            mutate_only,
            Ok(root.clone()),
            &tools,
        ));
        ensure!(
            rejected["status"] == "incomplete"
                && rejected["error"]
                    .as_str()
                    .is_some_and(|message| message.contains(expected_fragment)),
            "expected '{expected_fragment}' in {rejected}"
        );
    }
    ensure!(
        INVENTORY_CALLS.load(Ordering::SeqCst) == 0 && EVALUATE_CALLS.load(Ordering::SeqCst) == 0,
        "rejected batches must not invoke mutation tools"
    );
    Ok(())
}

/// Property-driven workspace-backed verification of `named_scope` batch resolution:
/// same-file cache hit, normalized path duplicate, generic duplicate, malformed generic rejection,
/// and zero mutation dispatch on rejected batches.
#[expect(
    clippy::indexing_slicing,
    reason = "fixture inspects named report fields"
)]
pub(super) fn batched_named_property(
    first_fn: &str,
    second_fn: &str,
    type_name: &str,
) -> TestResult {
    use super::ExecutionMode;
    use core::sync::atomic::{AtomicUsize, Ordering};

    static PROP_INVENTORY_CALLS: AtomicUsize = AtomicUsize::new(0);

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='prop_batch'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("src/lib.rs"),
        format!(
            "pub fn {first_fn}(x: i32) -> bool {{ x > 0 }}\n\
             pub fn {second_fn}(y: i32) -> bool {{ y > 1 }}\n\
             pub struct {type_name}<T>(pub T);\n\
             impl<T: Copy> {type_name}<T> {{ pub fn get(&self) -> T {{ self.0 }} }}\n"
        ),
    )?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "initial")?;

    let tools = Verification {
        inventory: |_| {
            let _prev = PROP_INVENTORY_CALLS.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        },
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected foundation",
            )))
        },
        evaluate: unexpected_evaluate,
    };
    let mutate_only = ExecutionMode::MutationOnly { jobs: None };

    // 1. Distinct same-file selectors hit the per-file target cache and resolve in OwnerKey order.
    PROP_INVENTORY_CALLS.store(0, Ordering::SeqCst);
    let valid_req = batch_fns(("src/lib.rs", second_fn), &[("src/lib.rs", first_fn)])?;
    let valid_report = wire(verify_with_options(
        &valid_req,
        mutate_only,
        Ok(root.clone()),
        &tools,
    ));
    let resolved_names: Vec<&str> = valid_report["scope"]
        .as_array()
        .context("missing property batch scope")?
        .iter()
        .filter_map(|row| row["function"].as_str())
        .collect();
    let mut expected_names = vec![first_fn, second_fn];
    expected_names.sort_unstable();
    ensure!(
        valid_report["status"] == "passed"
            && resolved_names == expected_names
            && PROP_INVENTORY_CALLS.load(Ordering::SeqCst) == 1,
        "{valid_report}"
    );

    PROP_INVENTORY_CALLS.store(0, Ordering::SeqCst);
    let generic_full = format!("{type_name}<T>::get");
    let generic_omitted = format!("{type_name}::get");
    let malformed = format!("{second_fn}<oops");
    let failures = [
        (
            batch_fns(("src/lib.rs", first_fn), &[("./src//lib.rs", first_fn)])?,
            format!("duplicate --function selection {first_fn} in src/lib.rs"),
        ),
        (
            batch_fns(
                ("src/lib.rs", &generic_full),
                &[("src/lib.rs", &generic_omitted)],
            )?,
            format!("duplicate --function selection {type_name} < T >::get in src/lib.rs"),
        ),
        (
            batch_fns(("src/lib.rs", first_fn), &[("src/lib.rs", &malformed)])?,
            format!("no production function {malformed}"),
        ),
    ];
    for (req, expected_fragment) in failures {
        let rejected = wire(verify_with_options(
            &req,
            mutate_only,
            Ok(root.clone()),
            &tools,
        ));
        ensure!(
            rejected["status"] == "incomplete"
                && rejected["error"]
                    .as_str()
                    .is_some_and(|message| message.contains(expected_fragment.as_str())),
            "expected '{expected_fragment}' in {rejected}"
        );
    }
    ensure!(
        PROP_INVENTORY_CALLS.load(Ordering::SeqCst) == 0,
        "rejected property batch must not invoke inventory"
    );
    Ok(())
}

/// Exercise `verify_with_options` when a superseding edit occurs and journal recording also fails.
pub(super) fn superseded_with_failed_journal_via_verify_with_options(marker: &str) -> TestResult {
    fn supersede_and_corrupt_journal(
        checkout: &Checkout,
        _target: &Path,
        dir: &Path,
        _selected: &[Challenge],
        _jobs: Option<NonZeroUsize>,
        _observations: &mut Vec<Observation>,
    ) -> Result<(), ExecutionError> {
        fs::write(checkout.root().join("src/lib.rs"), "// newer edit\n")?;
        fs::write(dir.join("events.jsonl"), "invalid journal\n")?;
        Err(ExecutionError::Io(io::Error::other("child also failed")))
    }

    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='trial'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("src/lib.rs"),
        format!(
            "pub fn check(x: u8) -> bool {{ /* {marker} */ x > 3 }} pub fn other() -> bool {{ true }}\n"
        ),
    )?;
    command(&root, "cargo", &["generate-lockfile", "--offline"])?;
    command(&root, "git", &["init", "-q"])?;
    command(&root, "git", &["add", "."])?;
    commit(&root, "original")?;
    let tools = Verification {
        inventory,
        evaluate: supersede_and_corrupt_journal,
        foundation: |_, _| {
            Err(FoundationError::runner(io::Error::other(
                "unexpected declaration verification",
            )))
        },
    };
    let report = super::verify_with_options(
        &single_fn("src/lib.rs", "check"),
        ExecutionMode::MutationOnly { jobs: None },
        Ok(root),
        &tools,
    );
    ensure!(
        report.outcome.status() == Status::Superseded
            && report.outcome.evidence().is_none()
            && report.outcome.error().is_some(),
        "{report:?}"
    );
    Ok(())
}
