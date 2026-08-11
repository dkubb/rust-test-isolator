//! Versioned JSONL evidence (ARCHITECTURE Section 11.1).
//!
//! Standard output carries one self-contained object per line: one
//! task observation for every planned task, then one run summary. The
//! summary repeats every terminal task in canonical plan order, so an
//! embedding caller determines the verdict from the last line alone
//! without reconstructing timing.
//!
//! The supported schema versions are an enumeration, so an unknown
//! version is not an inhabitant: [`crate::evidence::SchemaVersion::parse`] fails closed
//! rather than admitting a version this build cannot interpret. The
//! run identity is a digest of the recorded inputs computed at
//! construction, so it can never disagree with the snapshot,
//! selector, mode, options, and tool versions it names; identical
//! invocations therefore share it, which is what makes it a
//! correlation key rather than a temporary-directory name.
//!
//! Canonical ordering lives in the model, not here. The run summary
//! already keys its outcomes by task identity and the JSON object
//! already keys its entries, so the renderer walks what it is given
//! and has no ordering decision left to get wrong.

#![expect(
    clippy::implicit_return,
    reason = "the renderer uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible composition is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from schema version to rendered document"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::single_call_fn,
    reason = "the composer factors one helper per evidence object so each field set reads beside its type"
)]
#![expect(
    clippy::struct_field_names,
    reason = "ARCHITECTURE Section 11.1 names the run identity field; the model keeps the documented spelling"
)]

/// The deterministic digest run identity is built from.
#[path = "evidence/digest.rs"]
pub mod digest;

/// The canonical JSON value model the renderer emits.
#[path = "evidence/json.rs"]
pub mod json;

use crate::cli::Mode;
use crate::evidence::digest::{Digest, Encoder};
use crate::evidence::json::{Key, KnownKey, Object, Value};
use crate::model::function::TargetFunction;
use crate::model::mutation::MutationCandidate;
use crate::model::repository::{AbsolutePath, RepositorySnapshot};
use crate::model::selector::{Selector, SelectorKind};
use crate::model::task::{
    Capture, CoverageClaim, CoverageDimension, JobLimit, MutationEvidence, MutationFailure,
    MutationFailures, Observation, RunSummary, SourceLocation, SourcePosition, TaskFailure,
    TaskOutcome, TaskScope, TerminalState, UncoveredItem, UncoveredItems,
};
use alloc::collections::BTreeSet;
use core::error;
use core::fmt;
use core::num::NonZeroU64;

/// The domain tag every run digest starts from, so a digest of this
/// product's inputs can never coincide with one taken elsewhere.
pub const RUN_ID_DOMAIN: &str = "rust-test-isolator/run-id";

/// One failure while composing evidence.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the evidence refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The JSON document could not be composed.
    Json {
        /// The underlying composition failure.
        source: json::Error,
    },
    /// A consumer offered a schema version this build cannot
    /// interpret, so the evidence fails closed.
    UnsupportedSchemaVersion {
        /// The refused version text.
        version: String,
    },
    /// A model count cannot fit the JSON integer carrier.
    IntegerOutOfRange {
        /// The count's semantic domain.
        domain: &'static str,
        /// The refused platform-sized count.
        value: usize,
    },
}

impl fmt::Display for Error {
    #[inline]
    #[expect(
        clippy::use_debug,
        reason = "a refused schema version is untrusted input; Debug formatting escapes it"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json { source } => write!(f, "evidence could not be composed: {source}"),
            Self::UnsupportedSchemaVersion { version } => write!(
                f,
                "evidence schema version {version:?} is not supported by this build"
            ),
            Self::IntegerOutOfRange { domain, value } => {
                write!(
                    f,
                    "{domain} {value} cannot fit the evidence integer carrier"
                )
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
            Self::Json { source } => Some(source),
            Self::UnsupportedSchemaVersion { .. } | Self::IntegerOutOfRange { .. } => None,
        }
    }
}

impl From<json::Error> for Error {
    #[inline]
    fn from(source: json::Error) -> Self {
        Self::Json { source }
    }
}

/// One supported evidence schema version.
///
/// Only supported versions are inhabitants, so an unknown version
/// cannot be carried past the parser and every consumer that holds
/// one holds a version this build understands.
#[expect(
    clippy::exhaustive_enums,
    reason = "the supported schema versions are closed per build: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SchemaVersion {
    /// The initial schema.
    V1,
    /// Adds terminal cause and retained invocation-artifact paths.
    V2,
}

impl SchemaVersion {
    /// The version this build emits.
    pub const CURRENT: Self = Self::V2;

    /// The version number carried on the wire.
    #[inline]
    #[must_use]
    pub const fn number(self) -> u64 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
        }
    }

    /// Parses one schema version from a consumer's input.
    ///
    /// # Errors
    ///
    /// Returns an error for every version this build does not
    /// support, including versions newer than this one: an unknown
    /// version fails closed rather than being interpreted as the
    /// nearest supported one.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        match text {
            "1" => Ok(Self::V1),
            "2" => Ok(Self::V2),
            unsupported => Err(Error::UnsupportedSchemaVersion {
                version: unsupported.to_owned(),
            }),
        }
    }
}

/// How one invocation reached its terminal summary.
#[expect(
    clippy::exhaustive_enums,
    reason = "the terminal causes are a closed evidence vocabulary"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunTermination {
    /// The invocation reached ordinary completion, including fail-fast.
    Completed,
    /// The invocation owner requested interruption.
    Interrupted,
}

impl RunTermination {
    /// The stable JSONL name.
    #[inline]
    #[must_use]
    const fn name(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
        }
    }
}

/// Cleanup presentation attached to one terminal run summary.
///
/// The carrier contains cloneable presentation values only. Descriptor,
/// root-token, reader, child, and aggregate-budget authority remain with the
/// invocation owner.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunFinalization {
    /// The cause that ended the invocation.
    termination: RunTermination,
    /// Every cleanup-proven invocation-owned path that remains.
    retained_artifacts: BTreeSet<AbsolutePath>,
}

impl RunFinalization {
    /// Ordinary completion after successful cleanup.
    #[inline]
    #[must_use]
    const fn completed() -> Self {
        Self {
            termination: RunTermination::Completed,
            retained_artifacts: BTreeSet::new(),
        }
    }

    /// One terminal cause after cleanup proved that no artifact remains.
    #[inline]
    #[must_use]
    const fn removed(termination: RunTermination) -> Self {
        Self {
            termination,
            retained_artifacts: BTreeSet::new(),
        }
    }

    /// One exact root retained by a refused cleanup attempt.
    #[inline]
    #[must_use]
    fn retained(termination: RunTermination, artifact: AbsolutePath) -> Self {
        Self {
            termination,
            retained_artifacts: BTreeSet::from([artifact]),
        }
    }

    /// Constructs unreachable schema states for evidence-boundary tests.
    ///
    /// Production construction stays closed until the pipeline owner can
    /// supply constructive post-cleanup evidence.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn for_test(termination: RunTermination, retained_artifacts: Vec<AbsolutePath>) -> Self {
        Self {
            termination,
            retained_artifacts: retained_artifacts.into_iter().collect(),
        }
    }
}

impl fmt::Display for SchemaVersion {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.number())
    }
}

/// The command-line options that shape one invocation's plan.
#[expect(
    clippy::exhaustive_structs,
    reason = "the option set is closed by ARCHITECTURE Section 3: a new option must break every constructor"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOptions {
    /// The maximum number of outer tasks in flight.
    pub jobs: JobLimit,
    /// Whether scheduling stops after the first decisive failure.
    pub fail_fast: bool,
}

/// One invocation's deterministic identity (ARCHITECTURE
/// Section 11.1).
///
/// The identity is a digest of the recorded repository snapshot, the
/// effective build configuration, the normalized selector, the mode,
/// the command-line options, and the supported tool versions.
/// Equivalent selector spellings share a normal form and therefore
/// share a run identity; nothing invocation-unique enters the digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunId(Digest);

impl RunId {
    /// The identity of one invocation's recorded inputs.
    #[inline]
    #[must_use]
    pub fn of(
        snapshot: &RepositorySnapshot,
        selector: &SelectorKind,
        mode: Mode,
        options: RunOptions,
    ) -> Self {
        let mut encoder = Encoder::new();
        encoder.field(RUN_ID_DOMAIN);
        encoder.field(&snapshot.root().to_string());
        encoder.field(&snapshot.head().to_string());
        encoder.field(&snapshot.checkout().to_string());
        encoder.field(&snapshot.workspace_root().to_string());
        let configuration = snapshot.build_configuration();
        encoder.field(configuration.target.text());
        encoder.field(configuration.profile.name());
        encoder.field(configuration.features.name());
        for root in snapshot.excluded_roots() {
            encoder.field(&root.to_string());
        }
        encoder.field("");
        for (tool, version) in snapshot.tool_versions().pins() {
            encoder.field(tool.name());
            if let Some(probe) = snapshot.tool_versions().exact(tool) {
                encoder.field("exact-tool-probe");
                encoder.field(probe.reported_name());
                encoder.field(&probe.version().to_string());
                match probe.build() {
                    Some(build) => {
                        encoder.field("build");
                        encoder.field(build);
                    }
                    None => {
                        encoder.field("no-build");
                    }
                }
            } else {
                encoder.field(&version.to_string());
            }
        }
        encoder.field("");
        encoder.field(selector.name());
        match selector {
            SelectorKind::CurrentChange => encoder.field(""),
            SelectorKind::BaseToHead { start } => encoder.field(start.text()),
        };
        encoder.field(mode.name());
        encoder.field(&options.jobs.get().to_string());
        encoder.field(if options.fail_fast { "true" } else { "false" });
        Self(encoder.finish())
    }

    /// The digest value.
    #[inline]
    #[must_use]
    pub const fn digest(self) -> Digest {
        self.0
    }
}

impl fmt::Display for RunId {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One already validated evidence object.
///
/// The only constructors are the composers below, so an event that
/// omits a required field or names a key twice cannot reach standard
/// output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event(Object);

impl Event {
    /// The event's object.
    #[inline]
    #[must_use]
    pub const fn object(&self) -> &Object {
        &self.0
    }

    /// The event's canonical single-line rendering.
    #[inline]
    #[must_use]
    pub fn render(&self) -> String {
        self.0.render()
    }
}

/// One invocation's complete evidence (ARCHITECTURE Section 11.1).
///
/// The run identity is derived at construction from the summary's own
/// snapshot and mode together with the selector and options, so the
/// rendered identity always describes the rendered run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// The schema version this evidence is emitted under.
    schema_version: SchemaVersion,
    /// The invocation's deterministic identity.
    run_id: RunId,
    /// The selector this invocation resolved.
    selector: Selector,
    /// The command-line options that shaped the plan.
    options: RunOptions,
    /// The canonical record of the invocation.
    summary: RunSummary,
    /// The terminal cause and cleanup presentation.
    finalization: RunFinalization,
}

/// One injectable coverage-claim evidence boundary.
type ClaimComposer<'composer> = dyn FnMut(CoverageClaim) -> Result<Value, Error> + 'composer;

impl Run {
    /// Composes one invocation's evidence.
    #[inline]
    #[must_use]
    pub fn new(selector: Selector, options: RunOptions, summary: RunSummary) -> Self {
        let run_id = RunId::of(summary.snapshot(), selector.kind(), summary.mode(), options);
        Self {
            schema_version: SchemaVersion::CURRENT,
            run_id,
            selector,
            options,
            summary,
            finalization: RunFinalization::completed(),
        }
    }

    /// Attaches one terminal cause after explicit cleanup succeeded.
    ///
    /// This boundary cannot represent retained paths; cleanup refusal belongs
    /// to the invocation owner and produces no run evidence in this stage.
    #[inline]
    #[must_use]
    pub(crate) fn after_cleanup(mut self, termination: RunTermination) -> Self {
        self.finalization = RunFinalization::removed(termination);
        self
    }

    /// Attaches one root proven retained by a refused cleanup attempt.
    ///
    /// This boundary admits exactly one presentation path. Descriptor,
    /// root-token, reader, child, and budget authority stay with the
    /// invocation owner.
    #[inline]
    #[must_use]
    pub(crate) fn after_cleanup_refusal(
        mut self,
        termination: RunTermination,
        retained: AbsolutePath,
    ) -> Self {
        self.finalization = RunFinalization::retained(termination, retained);
        self
    }

    /// Selects one supported schema in evidence-boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    const fn with_schema_version_for_test(mut self, schema_version: SchemaVersion) -> Self {
        self.schema_version = schema_version;
        self
    }

    /// Attaches unreachable finalization input in evidence-boundary tests.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn with_finalization_for_test(
        mut self,
        termination: RunTermination,
        retained_artifacts: Vec<AbsolutePath>,
    ) -> Self {
        self.finalization = RunFinalization::for_test(termination, retained_artifacts);
        self
    }

    /// The schema version this evidence is emitted under.
    #[inline]
    #[must_use]
    pub const fn schema_version(&self) -> SchemaVersion {
        self.schema_version
    }

    /// The invocation's deterministic identity.
    #[inline]
    #[must_use]
    pub const fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Every event, in emission order: one observation per planned
    /// task in canonical plan order, then the run summary.
    ///
    /// # Errors
    ///
    /// Returns an error when an evidence object could not be
    /// composed.
    #[inline]
    pub fn events(&self) -> Result<Vec<Event>, Error> {
        self.composed_events(&mut coverage_claim)
    }

    /// Every event after the fixed schema has composed its known keys.
    fn composed_events(&self, compose_claim: &mut ClaimComposer<'_>) -> Result<Vec<Event>, Error> {
        let mut events: Vec<Event> = Vec::new();
        for outcome in self.summary.outcomes() {
            events.push(self.task_event(outcome, compose_claim)?);
        }
        events.push(self.summary_event(compose_claim)?);
        Ok(events)
    }

    /// The complete JSONL document, one event per line.
    ///
    /// # Errors
    ///
    /// Returns an error when an evidence object could not be
    /// composed.
    #[inline]
    pub fn render(&self) -> Result<String, Error> {
        self.render_with(&mut coverage_claim)
    }

    /// Renders with an injectable claim composer for refusal testing.
    fn render_with(&self, compose_claim: &mut ClaimComposer<'_>) -> Result<String, Error> {
        let mut rendered = String::new();
        for event in self.composed_events(compose_claim)? {
            rendered.push_str(&event.render());
            rendered.push('\n');
        }
        Ok(rendered)
    }

    /// The fields every event carries (ARCHITECTURE Section 11.1).
    fn common(&self, event: &str) -> Vec<(Key, Value)> {
        let snapshot = self.summary.snapshot();
        vec![
            (
                KnownKey::SchemaVersion.into(),
                Value::Number(self.schema_version.number()),
            ),
            (KnownKey::Event.into(), Value::Text(event.to_owned())),
            (KnownKey::RunId.into(), Value::Text(self.run_id.to_string())),
            (
                KnownKey::Head.into(),
                Value::Text(snapshot.head().to_string()),
            ),
            (
                KnownKey::Checkout.into(),
                Value::Text(snapshot.checkout().to_string()),
            ),
            (
                KnownKey::Selector.into(),
                Value::Text(self.selector.original().to_owned()),
            ),
            (
                KnownKey::SelectorKind.into(),
                Value::Text(self.selector.kind().name().to_owned()),
            ),
            (
                KnownKey::Mode.into(),
                Value::Text(self.summary.mode().name().to_owned()),
            ),
            (
                KnownKey::Jobs.into(),
                Value::Number(u64::from(self.options.jobs.get())),
            ),
            (
                KnownKey::FailFast.into(),
                Value::Bool(self.options.fail_fast),
            ),
            (KnownKey::Tools.into(), tools(snapshot)),
        ]
    }

    /// One task observation event.
    fn task_event(
        &self,
        outcome: &TaskOutcome,
        compose_claim: &mut ClaimComposer<'_>,
    ) -> Result<Event, Error> {
        let mut entries = self.common("task_observation");
        entries.push((
            KnownKey::TaskId.into(),
            Value::Text(outcome.task.id().to_string()),
        ));
        entries.push((
            KnownKey::Target.into(),
            Value::Text(outcome.task.id().target.qualified()),
        ));
        entries.push((
            KnownKey::TaskKind.into(),
            Value::Text(outcome.task.id().discriminator.name().to_owned()),
        ));
        entries.push((
            KnownKey::TargetDetail.into(),
            target_detail(outcome.task.target()),
        ));
        entries.push((KnownKey::Contracts.into(), contracts(outcome.task.scope())));
        entries.push((
            KnownKey::State.into(),
            Value::Text(outcome.state.name().to_owned()),
        ));
        match &outcome.state {
            TerminalState::Passed { observation } => {
                entries.push((KnownKey::Observation.into(), observed(observation)));
            }
            TerminalState::Failed {
                observation,
                failure,
            } => {
                entries.push((KnownKey::Observation.into(), observed(observation)));
                entries.push((KnownKey::Failure.into(), failed(failure)));
            }
            TerminalState::Withheld { .. } => {}
        }
        if let Some(claim) = outcome.state.coverage_claim() {
            entries.push((KnownKey::CoverageClaim.into(), compose_claim(*claim)?));
        }
        if let Some(evidence) = outcome.state.mutation_evidence() {
            entries.push((
                KnownKey::MutationEvidence.into(),
                mutation_evidence(evidence),
            ));
        }
        Ok(Event(Object::from_known(entries)))
    }

    /// The run summary event.
    fn summary_event(&self, compose_claim: &mut ClaimComposer<'_>) -> Result<Event, Error> {
        let mut entries = self.common("run_summary");
        entries.push((
            KnownKey::Verdict.into(),
            Value::Text(self.summary.verdict().name().to_owned()),
        ));
        entries.push((
            KnownKey::TaskCount.into(),
            Value::Number(u64::try_from(self.summary.count()).unwrap_or(u64::MAX)),
        ));
        if self.schema_version == SchemaVersion::V2 {
            entries.push((
                KnownKey::Termination.into(),
                Value::Text(self.finalization.termination.name().to_owned()),
            ));
            entries.push((
                KnownKey::RetainedArtifacts.into(),
                Value::Array(
                    self.finalization
                        .retained_artifacts
                        .iter()
                        .map(|path| Value::Text(path.to_string()))
                        .collect(),
                ),
            ));
        }
        let mut tasks: Vec<Value> = Vec::new();
        for outcome in self.summary.outcomes() {
            let mut task = vec![
                (
                    KnownKey::TaskId.into(),
                    Value::Text(outcome.task.id().to_string()),
                ),
                (
                    KnownKey::TaskKind.into(),
                    Value::Text(outcome.task.id().discriminator.name().to_owned()),
                ),
                (
                    KnownKey::State.into(),
                    Value::Text(outcome.state.name().to_owned()),
                ),
            ];
            if let TerminalState::Failed { failure, .. } = &outcome.state {
                task.push((
                    KnownKey::FailureClass.into(),
                    Value::Text(failure.class().name().to_owned()),
                ));
            }
            if let Some(claim) = outcome.state.coverage_claim() {
                task.push((KnownKey::CoverageClaim.into(), compose_claim(*claim)?));
            }
            if let Some(evidence) = outcome.state.mutation_evidence() {
                task.push((
                    KnownKey::MutationEvidence.into(),
                    mutation_evidence(evidence),
                ));
            }
            tasks.push(Value::Object(Object::from_known(task)));
        }
        entries.push((KnownKey::Tasks.into(), Value::Array(tasks)));
        Ok(Event(Object::from_known(entries)))
    }
}

/// The pinned tool versions, as an array because a tool name is not
/// a valid object key.
fn tools(snapshot: &RepositorySnapshot) -> Value {
    let mut pins: Vec<Value> = Vec::new();
    for (tool, version) in snapshot.tool_versions().pins() {
        let mut fields = vec![
            (KnownKey::Name.into(), Value::Text(tool.name().to_owned())),
            (KnownKey::Version.into(), Value::Text(version.to_string())),
        ];
        if let Some(probe) = snapshot.tool_versions().exact(tool) {
            fields.push((KnownKey::Exact.into(), Value::Bool(true)));
            fields.push((
                KnownKey::ReportedName.into(),
                Value::Text(probe.reported_name().to_owned()),
            ));
            if let Some(build) = probe.build() {
                fields.push((KnownKey::Build.into(), Value::Text(build.to_owned())));
            }
        }
        pins.push(Value::Object(Object::from_known(fields)));
    }
    Value::Array(pins)
}

/// One target function's structured evidence.
fn target_detail(target: &TargetFunction) -> Value {
    let identity = target.id();
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Package.into(),
            Value::Text(identity.key.target.package.to_string()),
        ),
        (
            KnownKey::CargoTarget.into(),
            Value::Text(identity.key.target.name.to_string()),
        ),
        (
            KnownKey::TargetKind.into(),
            Value::Text(identity.key.target.kind.name().to_owned()),
        ),
        (
            KnownKey::ModulePath.into(),
            Value::Text(identity.key.module_path.to_string()),
        ),
        (
            KnownKey::FunctionKind.into(),
            Value::Text(identity.key.kind().name().to_owned()),
        ),
        (
            KnownKey::Visibility.into(),
            Value::Text(target.visibility().name().to_owned()),
        ),
        (
            KnownKey::File.into(),
            Value::Text(identity.file.to_string()),
        ),
        (
            KnownKey::SpanStart.into(),
            Value::Number(u64::from(identity.span.start())),
        ),
        (
            KnownKey::SpanEnd.into(),
            Value::Number(u64::from(identity.span.end())),
        ),
    ]))
}

/// One task scope's contract evidence.
fn contracts(scope: &TaskScope) -> Value {
    let mut sets: Vec<Value> = Vec::new();
    match scope {
        TaskScope::Test { unit, property } => {
            sets.push(contract(unit.class().name(), &unit.scope(), unit.count()));
            sets.push(contract(
                property.class().name(),
                &property.scope(),
                property.count(),
            ));
        }
        TaskScope::CoverageUnit { unit } | TaskScope::MutationUnit { unit } => {
            sets.push(contract(unit.class().name(), &unit.scope(), unit.count()));
        }
        TaskScope::CoverageProperty { property } | TaskScope::MutationProperty { property } => {
            sets.push(contract(
                property.class().name(),
                &property.scope(),
                property.count(),
            ));
        }
    }
    Value::Array(sets)
}

/// One contract set's evidence.
fn contract(class: &str, prefix: &str, count: usize) -> Value {
    Value::Object(Object::from_known(vec![
        (KnownKey::Class.into(), Value::Text(class.to_owned())),
        (KnownKey::Prefix.into(), Value::Text(prefix.to_owned())),
        (
            KnownKey::TestCount.into(),
            Value::Number(u64::try_from(count).unwrap_or(u64::MAX)),
        ),
    ]))
}

/// One bounded child result's evidence.
fn observed(observation: &Observation) -> Value {
    Value::Object(Object::from_known(vec![
        (KnownKey::Stdout.into(), captured(observation.stdout())),
        (KnownKey::Stderr.into(), captured(observation.stderr())),
    ]))
}

/// One coverage verdict's exact claim boundary.
fn coverage_claim(claim: CoverageClaim) -> Result<Value, Error> {
    coverage_claim_with(claim, |count| evidence_integer(count, count))
}

/// Composes one claim with an injectable integer boundary.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "tests also call the isolated integer-conversion boundary"
    )
)]
fn coverage_claim_with(
    claim: CoverageClaim,
    convert: fn(usize) -> Result<u64, Error>,
) -> Result<Value, Error> {
    let count = claim.generated_function_count().get();
    let generated_function_count = convert(count)?;
    Ok(Value::Object(Object::from_known(vec![
        (KnownKey::Kind.into(), Value::Text(claim.kind().to_owned())),
        (
            KnownKey::Boundary.into(),
            Value::Text(claim.boundary().to_owned()),
        ),
        (
            KnownKey::GeneratedFunctionCount.into(),
            Value::Number(generated_function_count),
        ),
    ])))
}

/// Converts one count into the evidence carrier without truncation.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "tests instantiate the conversion with a wider refusal carrier"
    )
)]
#[inline]
fn evidence_integer<Count>(count: Count, value: usize) -> Result<u64, Error>
where
    Count: TryInto<u64>,
{
    count.try_into().map_err(|_error| Error::IntegerOutOfRange {
        domain: "generated function count",
        value,
    })
}

/// One mutation verdict's complete non-gating evidence.
fn mutation_evidence(evidence: &MutationEvidence) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Caught.into(),
            mutation_candidates(evidence.caught()),
        ),
        (
            KnownKey::Unviable.into(),
            mutation_candidates(evidence.unviable()),
        ),
    ]))
}

/// One named mutation outcome set with its exact structured items.
fn mutation_candidates(candidates: &[MutationCandidate]) -> Value {
    let count = u64::try_from(candidates.len()).unwrap_or(u64::MAX);
    let items = candidates.iter().map(mutation_candidate).collect();
    Value::Object(Object::from_known(vec![
        (KnownKey::Count.into(), Value::Number(count)),
        (KnownKey::Items.into(), Value::Array(items)),
    ]))
}

/// One bounded capture's evidence.
fn captured(capture: &Capture) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Retained.into(),
            Value::Text(capture.retained().to_owned()),
        ),
        (
            KnownKey::TotalBytes.into(),
            Value::Number(capture.total_bytes()),
        ),
        (
            KnownKey::Truncated.into(),
            Value::Bool(capture.is_truncated()),
        ),
    ]))
}

/// One task failure's evidence.
fn failed(failure: &TaskFailure) -> Value {
    let mut entries = vec![
        (
            KnownKey::Class.into(),
            Value::Text(failure.class().name().to_owned()),
        ),
        (
            KnownKey::Kind.into(),
            Value::Text(failure.name().to_owned()),
        ),
    ];
    match failure {
        TaskFailure::ChildExit { exit } => {
            entries.push((KnownKey::Exit.into(), Value::Text(exit.to_string())));
        }
        TaskFailure::SkippedRequiredTests { count } => {
            entries.push((
                KnownKey::Count.into(),
                Value::Number(u64::from(count.get())),
            ));
        }
        TaskFailure::MutationFailures { findings } => {
            let item_count = findings.iter().count();
            let count = u64::try_from(item_count).unwrap_or(u64::MAX);
            entries.push((KnownKey::Count.into(), Value::Number(count)));
            entries.push((KnownKey::Items.into(), mutation_failures(findings)));
        }
        TaskFailure::UncoveredItems { findings } => {
            entries.push((
                KnownKey::Count.into(),
                Value::Number(u64::try_from(findings.iter().count()).unwrap_or(u64::MAX)),
            ));
            entries.push((KnownKey::Items.into(), uncovered_items(findings)));
        }
        TaskFailure::RunnerFailure { detail, .. } => {
            entries.push((
                KnownKey::Detail.into(),
                Value::Text(detail.text().to_owned()),
            ));
        }
        TaskFailure::ZeroTestsSelected => {}
    }
    Value::Object(Object::from_known(entries))
}

/// Every exact mutation failure's structured evidence.
fn mutation_failures(findings: &MutationFailures) -> Value {
    Value::Array(findings.iter().map(mutation_failure).collect())
}

/// One exact mutation candidate and gating state.
fn mutation_failure(finding: &MutationFailure) -> Value {
    let candidate = &finding.candidate;
    Value::Object(Object::from_known(vec![
        (KnownKey::Candidate.into(), mutation_candidate(candidate)),
        (
            KnownKey::Kind.into(),
            Value::Text(finding.kind.name().to_owned()),
        ),
    ]))
}

/// One complete structured cargo-mutants candidate identity.
fn mutation_candidate(candidate: &MutationCandidate) -> Value {
    let (package, file, function, function_span) = candidate.attribution();
    let (return_type, replacement, genre) = candidate.evidence();
    Value::Object(Object::from_known(vec![
        (KnownKey::File.into(), Value::Text(file.to_string())),
        (KnownKey::Function.into(), Value::Text(function.to_string())),
        (
            KnownKey::FunctionSpan.into(),
            source_location(function_span),
        ),
        (KnownKey::Genre.into(), Value::Text(genre.to_owned())),
        (
            KnownKey::MutationSpan.into(),
            source_location(candidate.mutation_span()),
        ),
        (
            KnownKey::Name.into(),
            Value::Text(candidate.name().to_owned()),
        ),
        (KnownKey::Package.into(), Value::Text(package.to_string())),
        (
            KnownKey::Replacement.into(),
            Value::Text(replacement.to_owned()),
        ),
        (
            KnownKey::ReturnType.into(),
            Value::Text(return_type.to_owned()),
        ),
    ]))
}

/// Every exact uncovered item's structured evidence.
fn uncovered_items(findings: &UncoveredItems) -> Value {
    Value::Array(findings.iter().map(uncovered_item).collect())
}

/// One exact uncovered item's structured evidence.
fn uncovered_item(finding: &UncoveredItem) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Dimension.into(),
            coverage_dimension(finding.dimension),
        ),
        (KnownKey::ExecutionCount.into(), Value::Number(0)),
        (KnownKey::Location.into(), source_location(finding.location)),
    ]))
}

/// One coverage dimension's closed structured evidence.
fn coverage_dimension(dimension: CoverageDimension) -> Value {
    let (kind, side_option) = match dimension {
        CoverageDimension::Function => ("function", None),
        CoverageDimension::Line => ("line", None),
        CoverageDimension::Region => ("region", None),
        CoverageDimension::Branch { side } => ("branch", Some(side)),
    };
    let mut entries = vec![(KnownKey::Kind.into(), Value::Text(kind.to_owned()))];
    if let Some(found_side) = side_option {
        entries.push((KnownKey::Side.into(), Value::Text(found_side.to_string())));
    }
    Value::Object(Object::from_known(entries))
}

/// One exact half-open source location's structured evidence.
fn source_location(location: SourceLocation) -> Value {
    Value::Object(Object::from_known(vec![
        (KnownKey::Start.into(), source_position(location.start())),
        (
            KnownKey::EndExclusive.into(),
            source_position(location.end()),
        ),
    ]))
}

/// One exact one-based source position's structured evidence.
fn source_position(position: SourcePosition) -> Value {
    Value::Object(Object::from_known(vec![
        (
            KnownKey::Line.into(),
            Value::Number(NonZeroU64::from(position.line()).get()),
        ),
        (
            KnownKey::Column.into(),
            Value::Number(NonZeroU64::from(position.column()).get()),
        ),
    ]))
}

/// Evidence tests grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::inline_modules,
    reason = "the repository convention colocates unit tests with the code under test"
)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::single_call_fn,
    reason = "each fixture helper names one evidence input so the group bodies read as their contract"
)]
#[expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]
mod tests {
    use crate::cli::Mode;
    use crate::evidence::{Run, RunOptions};
    use crate::model::contract::{
        BinaryKind, ClassTag, ContractPrefix, ContractSet, Property, RunnerBinaryId, TestBinaryId,
        TestId, TestName, Unit,
    };
    use crate::model::function::{
        CargoTarget, CfgActivity, FunctionId, FunctionKey, Identifier, ModulePath, Owner,
        PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::{
        AbsolutePath, BuildConfiguration, FeatureSelection, ObjectId, Profile, RepositoryPath,
        RepositorySnapshot, Subdirectory, TargetTriple, ToolName, ToolProbe, ToolVersions, Version,
    };
    use crate::model::selector::Selector;
    use crate::model::task::{
        Capture, JobLimit, Observation, RunSummary, Task, TaskOutcome, TaskScope, TerminalState,
    };
    use core::iter;
    use core::num::NonZeroUsize;
    use std::collections::BTreeSet;

    /// The fixture repository snapshot with the given excluded roots.
    fn snapshot_with_roots(
        head: char,
        excluded_roots: BTreeSet<AbsolutePath>,
    ) -> RepositorySnapshot {
        snapshot_with(
            head,
            excluded_roots,
            ToolVersions::new(vec![(
                ToolName::Rustc,
                Version::parse("1.97.0").expect("the fixture version must parse"),
            )])
            .expect("the fixture pins must build"),
        )
    }

    /// The fixture repository snapshot, with explicit tool identities.
    fn snapshot_with_tools(head: char, tools: ToolVersions) -> RepositorySnapshot {
        snapshot_with(head, BTreeSet::new(), tools)
    }

    /// The fixture repository snapshot, with explicit roots and tools.
    fn snapshot_with(
        head: char,
        excluded_roots: BTreeSet<AbsolutePath>,
        tools: ToolVersions,
    ) -> RepositorySnapshot {
        let head_id = ObjectId::parse(&iter::repeat_n(head, 40).collect::<String>())
            .expect("the fixture ID must parse");
        RepositorySnapshot::new(
            AbsolutePath::parse("/home/user/repo").expect("the fixture path must parse"),
            head_id,
            head_id,
            Subdirectory::Root,
            BuildConfiguration {
                target: TargetTriple::parse("aarch64-apple-darwin")
                    .expect("the fixture triple must parse"),
                profile: Profile::Test,
                features: FeatureSelection::Default,
            },
            excluded_roots,
            tools,
        )
        .expect("the fixture snapshot must record")
    }

    /// The fixture repository snapshot, with the given `HEAD`.
    fn snapshot(head: char) -> RepositorySnapshot {
        snapshot_with_roots(head, BTreeSet::new())
    }

    /// A function key in the `model` module with the given name.
    fn key(name: &str) -> FunctionKey {
        FunctionKey {
            target: CargoTarget {
                package: PackageName::parse("rust-test-isolator")
                    .expect("the fixture package must parse"),
                name: TargetName::parse("rust-test-isolator").expect("the fixture target parses"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::parse("model").expect("the fixture module must parse"),
            owner: Owner::Free,
            name: Identifier::parse(name).expect("the fixture name must parse"),
        }
    }

    /// A contract set of one covered test for the given key.
    fn contracts<Class>(function: &FunctionKey) -> ContractSet<Class>
    where
        Class: ClassTag,
    {
        let name = format!(
            "model::{}::{}::covers_the_contract",
            Class::CLASS.module_name(),
            function.name
        );
        ContractSet::new(
            function.clone(),
            ContractPrefix::<Class>::new(
                ModulePath::parse("model").expect("the fixture module must parse"),
                Identifier::parse(function.name.text()).expect("the fixture name parses"),
            ),
            vec![TestId {
                binary: TestBinaryId {
                    package: PackageName::parse("rust-test-isolator")
                        .expect("the fixture package must parse"),
                    target: TargetName::parse("rust-test-isolator")
                        .expect("the fixture target parses"),
                    kind: BinaryKind::Library,
                    runner_id: RunnerBinaryId::parse("rust-test-isolator")
                        .expect("the fixture binary ID parses"),
                },
                name: TestName::parse(&name).expect("the fixture test name must parse"),
            }],
        )
        .expect("one covered test builds a contract set")
    }

    /// An active public target for the given name.
    fn target(name: &str) -> TargetFunction {
        let function = key(name);
        TargetFunction::new(
            FunctionId {
                key: function,
                file: RepositoryPath::parse("src/lib.rs").expect("the fixture path must parse"),
                span: SourceRange::new(0, 32).expect("the fixture span must build"),
            },
            Visibility::PublicContract,
            &CfgActivity::Active,
        )
        .expect("an active function is a valid target")
    }

    /// A default-mode task for the given name.
    fn task(name: &str) -> Task {
        let function = key(name);
        Task::new(
            target(name),
            TaskScope::Test {
                unit: contracts::<Unit>(&function),
                property: contracts::<Property>(&function),
            },
        )
        .expect("a scope naming its own target builds a task")
    }

    /// A passing terminal state.
    fn passed() -> TerminalState {
        TerminalState::Passed {
            observation: Observation::captured(
                Capture::new("", 0).expect("an empty capture records"),
                Capture::new("", 0).expect("an empty capture records"),
            ),
        }
    }

    /// The fixture run options.
    fn options() -> RunOptions {
        RunOptions {
            jobs: JobLimit::new(NonZeroUsize::new(4).expect("four is positive"))
                .expect("the fixture limit builds"),
            fail_fast: false,
        }
    }

    /// A run with the given selector text, `HEAD`, and task names.
    fn run(selector: &str, head: char, tasks: &[&str]) -> Run {
        let outcomes: Vec<TaskOutcome> = tasks
            .iter()
            .map(|name| TaskOutcome {
                task: task(name),
                state: passed(),
            })
            .collect();
        Run::new(
            Selector::parse(selector).expect("the fixture selector must parse"),
            options(),
            RunSummary::new(snapshot(head), Mode::Test, outcomes)
                .expect("the fixture outcomes record"),
        )
    }

    /// The `Error` rendering and source contracts.
    mod error_contract {
        use super::super::{coverage_claim_with, evidence_integer};
        use crate::evidence::json;
        use crate::evidence::{Error, SchemaVersion};
        use crate::model::task::CoverageClaim;
        use core::error::Error as _;
        use core::num::NonZeroUsize;

        #[test]
        fn a_json_error_retains_and_renders_its_source() {
            let error = Error::from(json::Error::EmptyKey);
            assert_eq!(
                error.to_string(),
                "evidence could not be composed: an object key must not be empty"
            );
            assert!(error.source().is_some());
        }

        #[test]
        fn an_unsupported_version_has_no_source() {
            let error = SchemaVersion::parse("3").expect_err("version three is unsupported");
            assert_eq!(
                error.to_string(),
                "evidence schema version \"3\" is not supported by this build"
            );
            assert!(error.source().is_none());
        }

        #[test]
        fn an_out_of_range_integer_has_no_source() {
            let error = evidence_integer(u128::MAX, usize::MAX)
                .expect_err("a wider integer must fail closed");

            assert_eq!(
                error.to_string(),
                format!(
                    "generated function count {} cannot fit the evidence integer carrier",
                    usize::MAX
                )
            );
            assert!(error.source().is_none());
        }

        #[test]
        fn claim_composition_propagates_an_integer_refusal() {
            let claim = CoverageClaim::source_level_union(NonZeroUsize::MIN);
            let refuse = |_count| {
                Err(Error::IntegerOutOfRange {
                    domain: "generated function count",
                    value: 1,
                })
            };

            let error = coverage_claim_with(claim, refuse)
                .expect_err("the injected integer refusal must propagate");

            assert!(matches!(error, Error::IntegerOutOfRange { value: 1, .. }));
        }
    }

    /// The `SchemaVersion::parse` contract.
    mod schema_version_parse {
        use crate::evidence::{Error, SchemaVersion};

        #[test]
        fn accepts_the_initial_version() {
            assert_eq!(SchemaVersion::parse("1"), Ok(SchemaVersion::V1));
        }

        #[test]
        fn accepts_the_terminal_evidence_version() {
            assert_eq!(SchemaVersion::parse("2"), Ok(SchemaVersion::V2));
        }

        #[test]
        fn the_current_version_round_trips_through_its_rendering() {
            let rendered = SchemaVersion::CURRENT.to_string();
            assert_eq!(SchemaVersion::parse(&rendered), Ok(SchemaVersion::CURRENT));
        }

        #[test]
        fn fails_closed_on_a_newer_version() {
            assert_eq!(
                SchemaVersion::parse("3"),
                Err(Error::UnsupportedSchemaVersion {
                    version: "3".to_owned()
                })
            );
        }

        #[test]
        fn fails_closed_on_an_older_version() {
            assert_eq!(
                SchemaVersion::parse("0"),
                Err(Error::UnsupportedSchemaVersion {
                    version: "0".to_owned()
                })
            );
        }

        #[test]
        fn fails_closed_on_an_empty_version() {
            assert_eq!(
                SchemaVersion::parse(""),
                Err(Error::UnsupportedSchemaVersion {
                    version: String::new()
                })
            );
        }

        #[test]
        fn fails_closed_on_a_decorated_version() {
            assert_eq!(
                SchemaVersion::parse("1.0"),
                Err(Error::UnsupportedSchemaVersion {
                    version: "1.0".to_owned()
                })
            );
        }
    }

    /// The `RunId::of` contract.
    mod run_id_of {
        use super::super::tools;
        use super::{ToolProbe, options, run, snapshot, snapshot_with_roots, snapshot_with_tools};
        use crate::cli::Mode;
        use crate::evidence::{RunId, RunOptions};
        use crate::model::repository::{AbsolutePath, RepositorySnapshot, ToolName, ToolVersions};
        use crate::model::selector::Selector;
        use std::collections::BTreeSet;

        /// The identity of one invocation's inputs.
        fn identity(selector: &str, head: char, mode: Mode) -> RunId {
            let parsed = Selector::parse(selector).expect("the fixture selector must parse");
            RunId::of(&snapshot(head), parsed.kind(), mode, options())
        }

        /// One snapshot carrying an exact compiler report.
        fn exact_snapshot(build: Option<&str>) -> RepositorySnapshot {
            let suffix = build.map_or_else(String::new, |value| format!(" {value}"));
            let probe = ToolProbe::parse(ToolName::Rustc, &format!("rustc 1.97.0{suffix}"))
                .expect("the exact fixture probe must parse");
            let tools =
                ToolVersions::from_probes(vec![probe]).expect("the exact fixture pins must build");
            snapshot_with_tools('a', tools)
        }

        /// The identity of one invocation carrying an exact compiler report.
        fn exact_identity(build: Option<&str>) -> RunId {
            let recorded = exact_snapshot(build);
            let selector = Selector::parse("HEAD").expect("the fixture selector must parse");
            RunId::of(&recorded, selector.kind(), Mode::Test, options())
        }

        #[test]
        fn identical_invocations_share_one_identity() {
            assert_eq!(
                identity("main..", 'a', Mode::Test),
                identity("main..", 'a', Mode::Test)
            );
        }

        #[test]
        fn equivalent_selector_spellings_share_one_identity() {
            assert_eq!(
                identity("main..", 'a', Mode::Test),
                identity("main..HEAD", 'a', Mode::Test)
            );
        }

        #[test]
        fn a_different_head_gives_a_different_identity() {
            assert_ne!(
                identity("main..", 'a', Mode::Test),
                identity("main..", 'b', Mode::Test)
            );
        }

        #[test]
        fn a_different_mode_gives_a_different_identity() {
            assert_ne!(
                identity("main..", 'a', Mode::Test),
                identity("main..", 'a', Mode::Coverage)
            );
        }

        #[test]
        fn an_excluded_root_changes_the_identity() {
            let parsed = Selector::parse("HEAD").expect("the fixture selector must parse");
            let excluded = BTreeSet::from([AbsolutePath::parse("/tmp/rust-test-isolator")
                .expect("the fixture output root must parse")]);
            assert_ne!(
                RunId::of(&snapshot('a'), parsed.kind(), Mode::Test, options()),
                RunId::of(
                    &snapshot_with_roots('a', excluded),
                    parsed.kind(),
                    Mode::Test,
                    options()
                )
            );
        }

        #[test]
        fn fail_fast_changes_the_identity() {
            let parsed = Selector::parse("HEAD").expect("the fixture selector must parse");
            let regular = options();
            let fail_fast = RunOptions {
                fail_fast: true,
                ..regular
            };
            assert_ne!(
                RunId::of(&snapshot('a'), parsed.kind(), Mode::Test, regular),
                RunId::of(&snapshot('a'), parsed.kind(), Mode::Test, fail_fast)
            );
        }

        #[test]
        fn a_different_range_start_gives_a_different_identity() {
            assert_ne!(
                identity("main..", 'a', Mode::Test),
                identity("topic..", 'a', Mode::Test)
            );
        }

        #[test]
        fn the_shorthand_and_a_range_give_different_identities() {
            assert_ne!(
                identity("HEAD", 'a', Mode::Test),
                identity("main..", 'a', Mode::Test)
            );
        }

        #[test]
        fn renders_as_thirty_two_hexadecimal_digits() {
            let identity = identity("HEAD", 'a', Mode::Test);
            let rendered = identity.to_string();
            assert_eq!(rendered.len(), 32);
            assert!(rendered.chars().all(|digit| digit.is_ascii_hexdigit()));
            assert_eq!(format!("{:032x}", identity.digest().get()), rendered);
        }

        #[test]
        fn a_run_carries_the_identity_of_its_own_inputs() {
            let composed = run("main..", 'a', &[]);
            assert_eq!(composed.run_id(), identity("main..", 'a', Mode::Test));
        }

        #[test]
        fn exact_probe_metadata_is_part_of_the_identity_and_evidence() {
            let first = exact_identity(Some("(alpha 2026-08-01)"));
            let second = exact_identity(Some("(beta 2026-08-01)"));
            let no_build = exact_identity(None);
            let first_tools = tools(&exact_snapshot(Some("(alpha 2026-08-01)")));
            let second_tools = tools(&exact_snapshot(Some("(beta 2026-08-01)")));
            let no_build_tools = tools(&exact_snapshot(None));
            let declared_tools = tools(&snapshot('a'));

            assert_ne!(first, second);
            assert_ne!(first_tools, second_tools);
            assert_ne!(first, no_build);
            assert_ne!(no_build, identity("HEAD", 'a', Mode::Test));
            assert_ne!(no_build_tools, declared_tools);
            assert!(no_build_tools.render().contains("\"exact\":true"));
        }
    }

    /// The closed `TaskFailure` evidence projection.
    mod failure_evidence {
        use super::super::{coverage_dimension, failed};
        use crate::failure::FailureClass;
        use crate::model::task::{CoverageDimension, Diagnostic, FailedExit, TaskFailure};
        use core::num::{NonZeroU8, NonZeroU32};

        /// Renders one failure object.
        fn rendered(failure: &TaskFailure) -> String {
            failed(failure).render()
        }

        #[test]
        fn renders_a_child_exit() {
            assert_eq!(
                rendered(&TaskFailure::ChildExit {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(101).expect("one hundred and one is positive"),
                    },
                }),
                "{\"class\":\"verification\",\"exit\":\"exit code 101\",\"kind\":\"child-exit\"}"
            );
        }

        #[test]
        fn renders_a_counted_test_failure() {
            let count = NonZeroU32::new(2).expect("two is positive");
            let failure = TaskFailure::SkippedRequiredTests { count };

            assert!(rendered(&failure).contains("\"count\":2"));
        }

        #[test]
        fn renders_a_runner_failure() {
            let failure = TaskFailure::RunnerFailure {
                class: FailureClass::Tooling,
                detail: Diagnostic::bounded("cargo-nextest could not start"),
            };
            assert_eq!(
                rendered(&failure),
                "{\"class\":\"tooling\",\"detail\":\"cargo-nextest could not start\",\"kind\":\"runner-failure\"}"
            );
        }

        #[test]
        fn renders_a_zero_test_selection() {
            assert_eq!(
                rendered(&TaskFailure::ZeroTestsSelected),
                "{\"class\":\"verification\",\"kind\":\"zero-tests-selected\"}"
            );
        }

        #[test]
        fn renders_each_plain_coverage_dimension() {
            assert_eq!(
                [CoverageDimension::Line, CoverageDimension::Region]
                    .map(|dimension| coverage_dimension(dimension).render()),
                ["{\"kind\":\"line\"}", "{\"kind\":\"region\"}"]
            );
        }
    }

    /// The `Run::render` contract.
    mod run_render {
        use super::super::{coverage_claim, failed};
        use super::{
            ToolProbe, contracts, key, options, run, snapshot, snapshot_with_tools, target,
        };
        use crate::cli::Mode;
        use crate::evidence::json::{Key, Value};
        use crate::evidence::{Error, Event, Run, RunTermination, SchemaVersion};
        use crate::failure::FailureClass;
        use crate::model::contract::{Property, Unit};
        use crate::model::function::{Identifier, PackageName};
        use crate::model::mutation::MutationCandidate;
        use crate::model::repository::{
            AbsolutePath, RepositoryPath, RepositorySnapshot, ToolName, ToolVersions,
        };
        use crate::model::selector::Selector;
        use crate::model::task::{
            BranchSide, Capture, CoverageClaim, CoverageDimension, Diagnostic, MutationEvidence,
            MutationFailure, MutationFailureKind, MutationFailures, Observation, RunSummary,
            SourceLocation, SourcePosition, Task, TaskFailure, TaskOutcome, TaskScope,
            TerminalState, UncoveredItem, UncoveredItems, Withheld,
        };
        use core::num::NonZeroUsize;

        /// Canonical JSON for the source-level union boundary.
        const CLAIM_JSON: &str = "{\"boundary\":\"task-target-owned-source-span\",\
             \"generated_function_count\":2,\"kind\":\"source-level-union\"}";

        /// Renders one task with the given mode, scope, and state.
        fn rendered_task(mode: Mode, scope: TaskScope, state: TerminalState) -> String {
            let task = Task::new(target("double"), scope)
                .expect("a scope naming its own target must build");
            Run::new(
                Selector::parse("HEAD").expect("the fixture selector must parse"),
                options(),
                RunSummary::new(snapshot('a'), mode, vec![TaskOutcome { task, state }])
                    .expect("the fixture outcome must record"),
            )
            .render()
            .expect("the fixed evidence schema must compose")
        }

        /// An empty observation.
        fn observation() -> Observation {
            Observation::captured(
                Capture::new("", 0).expect("an empty capture records"),
                Capture::new("", 0).expect("an empty capture records"),
            )
        }

        /// One valid fixture location.
        fn location(start: (u64, u64), end: (u64, u64)) -> SourceLocation {
            SourceLocation::new(
                SourcePosition::new(start.0, start.1).expect("the fixture start must build"),
                SourcePosition::new(end.0, end.1).expect("the fixture end must build"),
            )
            .expect("the fixture location must build")
        }

        /// One exact structured mutation candidate at the given line.
        fn mutant(name: &str, line: u64) -> MutationCandidate {
            MutationCandidate::new(
                RepositoryPath::parse("alpha/src/lib.rs").expect("the path must parse"),
                Identifier::parse("double").expect("the function must parse"),
                location((1, 1), (9, 2)),
                "FnValue".to_owned(),
                location((line, 5), (line, 6)),
                name.to_owned(),
                PackageName::parse("alpha").expect("the package must parse"),
                "0".to_owned(),
                "-> u64".to_owned(),
            )
        }

        /// One coverage snapshot carrying exact stable and nightly probes.
        fn coverage_snapshot() -> RepositorySnapshot {
            let stable =
                ToolProbe::parse(ToolName::Rustc, "rustc 1.97.0 (stable-a1b2c3 2026-07-15)")
                    .expect("the stable fixture probe must parse");
            let nightly = ToolProbe::parse(
                ToolName::RustcBranchCoverage,
                "rustc 1.98.0-nightly (nightly-d4e5f6 2026-08-01)",
            )
            .expect("the nightly fixture probe must parse");
            let tools = ToolVersions::from_probes(vec![stable, nightly])
                .expect("the coverage fixture pins must build");
            snapshot_with_tools('a', tools)
        }

        /// The canonical evidence for the exact coverage probes.
        fn coverage_tools() -> String {
            "[{\"build\":\"(stable-a1b2c3 2026-07-15)\",\"exact\":true,\
             \"name\":\"rustc\",\"reported_name\":\"rustc\",\"version\":\"1.97.0\"},\
             {\"build\":\"(nightly-d4e5f6 2026-08-01)\",\"exact\":true,\
             \"name\":\"rustc-branch-coverage\",\"reported_name\":\"rustc\",\
             \"version\":\"1.98.0-nightly\"}]"
                .to_owned()
        }

        /// One two-generated-function source-level union.
        fn claim() -> CoverageClaim {
            CoverageClaim::source_level_union(
                NonZeroUsize::new(2).expect("two generated functions is positive"),
            )
        }

        /// The coverage task shared by passing and failing fixtures.
        fn coverage_task() -> Task {
            let function = key("double");
            Task::new(
                target("double"),
                TaskScope::CoverageUnit {
                    unit: contracts::<Unit>(&function),
                },
            )
            .expect("the coverage task must build")
        }

        /// One run carrying the given coverage terminal state.
        fn coverage_run(state: TerminalState) -> Run {
            let outcome = TaskOutcome {
                task: coverage_task(),
                state,
            };
            Run::new(
                Selector::parse("HEAD").expect("the fixture selector must parse"),
                options(),
                RunSummary::new(coverage_snapshot(), Mode::Coverage, vec![outcome])
                    .expect("the fixture outcome must record"),
            )
        }

        /// One passing coverage-unit run.
        fn coverage_pass() -> Run {
            coverage_run(TerminalState::Passed {
                observation: Observation::blank().with_coverage_claim(claim()),
            })
        }

        /// One failed coverage-unit run with two exact findings.
        fn coverage_failure() -> Run {
            let first = UncoveredItem {
                dimension: CoverageDimension::Function,
                location: location((3, 2), (7, 4)),
            };
            let branch = UncoveredItem {
                dimension: CoverageDimension::Branch {
                    side: BranchSide::NotTaken,
                },
                location: location((4, 1), (4, 9)),
            };
            coverage_run(TerminalState::Failed {
                observation: Observation::blank().with_coverage_claim(claim()),
                failure: TaskFailure::UncoveredItems {
                    findings: UncoveredItems::new(first, vec![branch]),
                },
            })
        }

        /// The mutation task shared by verdict and refusal fixtures.
        fn mutation_task() -> Task {
            let function = key("double");
            Task::new(
                target("double"),
                TaskScope::MutationUnit {
                    unit: contracts::<Unit>(&function),
                },
            )
            .expect("the mutation task must build")
        }

        /// One mutation run carrying the given terminal state.
        fn mutation_run_with(state: TerminalState) -> Run {
            let outcome = TaskOutcome {
                task: mutation_task(),
                state,
            };
            Run::new(
                Selector::parse("HEAD").expect("the fixture selector must parse"),
                options(),
                RunSummary::new(snapshot('a'), Mode::Mutation, vec![outcome])
                    .expect("the mutation outcome must record"),
            )
        }

        /// One passing mutation run with the given non-gating evidence.
        fn mutation_pass(caught: Vec<MutationCandidate>, unviable: Vec<MutationCandidate>) -> Run {
            mutation_run_with(TerminalState::Passed {
                observation: Observation::blank()
                    .with_mutation_evidence(MutationEvidence::new(caught, unviable)),
            })
        }

        /// One mutation run with distinct caught and unviable candidates.
        fn mutation_run() -> Run {
            mutation_pass(vec![mutant("caught", 2)], vec![mutant("unviable", 3)])
        }

        /// One rendered event field.
        fn field(event: &Event, name: &str) -> String {
            event
                .object()
                .get(&Key::parse(name).expect("the fixture key must parse"))
                .map(Value::render)
                .expect("the fixture event must carry the field")
        }

        /// The rendered lines of one run.
        fn lines(selector: &str, head: char, tasks: &[&str]) -> Vec<String> {
            run(selector, head, tasks)
                .render()
                .expect("the fixture evidence composes")
                .lines()
                .map(str::to_owned)
                .collect()
        }

        #[test]
        fn v1_schema_bytes_remain_exact() {
            let rendered = run("HEAD", 'a', &[])
                .with_schema_version_for_test(SchemaVersion::V1)
                .render()
                .expect("the V1 fixture evidence composes");

            assert_eq!(
                rendered,
                "{\"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"event\":\"run_summary\",\"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\
                 \"run_id\":\"4d5e81416bb13da36160d8245aa4d4a8\",\
                 \"schema_version\":1,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":0,\
                 \"tasks\":[],\"tools\":[{\"name\":\"rustc\",\
                 \"version\":\"1.97.0\"}],\"verdict\":\"empty_selection\"}\n"
            );
        }

        #[test]
        fn ordinary_completion_renders_exact_v2_finalization() {
            let rendered = run("HEAD", 'a', &[])
                .render()
                .expect("the V2 fixture evidence composes");

            assert_eq!(
                rendered,
                "{\"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"event\":\"run_summary\",\"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\"retained_artifacts\":[],\
                 \"run_id\":\"4d5e81416bb13da36160d8245aa4d4a8\",\
                 \"schema_version\":2,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":0,\
                 \"tasks\":[],\"termination\":\"completed\",\
                 \"tools\":[{\"name\":\"rustc\",\"version\":\"1.97.0\"}],\
                 \"verdict\":\"empty_selection\"}\n"
            );
        }

        #[test]
        fn cleanup_refusal_renders_exactly_one_retained_root() {
            let retained =
                AbsolutePath::parse("/tmp/retained").expect("the fixture path must parse");
            let rendered = run("HEAD", 'a', &[])
                .after_cleanup_refusal(RunTermination::Interrupted, retained)
                .render()
                .expect("the retained fixture evidence composes");

            assert_eq!(
                rendered,
                "{\"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"event\":\"run_summary\",\"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\"retained_artifacts\":[\
                 \"/tmp/retained\"],\
                 \"run_id\":\"4d5e81416bb13da36160d8245aa4d4a8\",\
                 \"schema_version\":2,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":0,\
                 \"tasks\":[],\"termination\":\"interrupted\",\
                 \"tools\":[{\"name\":\"rustc\",\"version\":\"1.97.0\"}],\
                 \"verdict\":\"empty_selection\"}\n"
            );
        }

        #[test]
        fn interruption_canonicalizes_retained_artifact_paths() {
            let retained = vec![
                AbsolutePath::parse("/tmp/z").expect("the fixture path must parse"),
                AbsolutePath::parse("/tmp/a").expect("the fixture path must parse"),
                AbsolutePath::parse("/tmp/z").expect("the fixture path must parse"),
            ];
            let rendered = run("HEAD", 'a', &[])
                .with_finalization_for_test(RunTermination::Interrupted, retained)
                .render()
                .expect("the interrupted fixture evidence composes");

            assert_eq!(
                rendered,
                "{\"checkout\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"event\":\"run_summary\",\"fail_fast\":false,\
                 \"head\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\
                 \"jobs\":4,\"mode\":\"test\",\"retained_artifacts\":[\
                 \"/tmp/a\",\"/tmp/z\"],\
                 \"run_id\":\"4d5e81416bb13da36160d8245aa4d4a8\",\
                 \"schema_version\":2,\"selector\":\"HEAD\",\
                 \"selector_kind\":\"current-change\",\"task_count\":0,\
                 \"tasks\":[],\"termination\":\"interrupted\",\
                 \"tools\":[{\"name\":\"rustc\",\"version\":\"1.97.0\"}],\
                 \"verdict\":\"empty_selection\"}\n"
            );
        }

        #[test]
        fn terminal_finalization_appears_only_on_the_run_summary() {
            let events = run("HEAD", 'a', &["double"])
                .events()
                .expect("the fixture evidence composes");
            let task = events.first().expect("the task event must exist");
            let summary = events.last().expect("the summary event must exist");
            let termination = Key::parse("termination").expect("the key must parse");
            let retained = Key::parse("retained_artifacts").expect("the key must parse");

            assert_eq!(task.object().get(&termination), None);
            assert_eq!(task.object().get(&retained), None);
            assert_eq!(
                summary.object().get(&termination).map(Value::render),
                Some("\"completed\"".to_owned())
            );
            assert_eq!(
                summary.object().get(&retained).map(Value::render),
                Some("[]".to_owned())
            );
        }

        #[test]
        fn an_empty_plan_renders_only_the_summary() {
            let rendered = lines("HEAD", 'a', &[]);
            assert_eq!(rendered.len(), 1);
            assert!(
                rendered
                    .concat()
                    .contains("\"verdict\":\"empty_selection\"")
            );
        }

        #[test]
        fn exposes_its_schema_and_composed_events() {
            let composed = run("HEAD", 'a', &["double"]);
            let events = composed.events().expect("the fixed schema must compose");
            assert_eq!(composed.schema_version(), SchemaVersion::CURRENT);
            assert_eq!(events.len(), 2);
            assert!(
                !events
                    .first()
                    .expect("one task event must exist")
                    .object()
                    .is_empty()
            );
        }

        #[test]
        fn renders_each_non_default_contract_scope() {
            let function = key("double");
            let cases = [
                (
                    Mode::Coverage,
                    TaskScope::CoverageUnit {
                        unit: contracts::<Unit>(&function),
                    },
                ),
                (
                    Mode::Coverage,
                    TaskScope::CoverageProperty {
                        property: contracts::<Property>(&function),
                    },
                ),
                (
                    Mode::Mutation,
                    TaskScope::MutationUnit {
                        unit: contracts::<Unit>(&function),
                    },
                ),
                (
                    Mode::Mutation,
                    TaskScope::MutationProperty {
                        property: contracts::<Property>(&function),
                    },
                ),
            ];
            for (mode, scope) in cases {
                let state = if mode == Mode::Coverage {
                    TerminalState::Passed {
                        observation: Observation::blank().with_coverage_claim(claim()),
                    }
                } else {
                    TerminalState::Passed {
                        observation: Observation::blank()
                            .with_mutation_evidence(MutationEvidence::new(Vec::new(), Vec::new())),
                    }
                };
                assert!(rendered_task(mode, scope, state).contains("\"contracts\""));
            }
        }

        #[test]
        fn renders_failed_and_withheld_tasks() {
            let function = key("double");
            let failed = rendered_task(
                Mode::Test,
                TaskScope::Test {
                    unit: contracts::<Unit>(&function),
                    property: contracts::<Property>(&function),
                },
                TerminalState::Failed {
                    observation: observation(),
                    failure: TaskFailure::ZeroTestsSelected,
                },
            );
            let withheld = rendered_task(
                Mode::Test,
                TaskScope::Test {
                    unit: contracts::<Unit>(&function),
                    property: contracts::<Property>(&function),
                },
                TerminalState::Withheld {
                    reason: Withheld::Cancelled,
                },
            );
            assert!(failed.contains("\"failure\""));
            assert!(withheld.contains("\"state\":\"cancelled\""));
        }

        #[test]
        fn every_planned_task_gets_one_observation_line() {
            assert_eq!(lines("HEAD", 'a', &["double", "triple"]).len(), 3);
        }

        #[test]
        fn the_summary_is_the_last_line() {
            let rendered = lines("HEAD", 'a', &["double"]);
            let last = rendered.last().expect("a run renders at least one line");
            assert!(last.contains("\"event\":\"run_summary\""));
        }

        #[test]
        fn every_line_carries_the_schema_version() {
            let expected = format!("\"schema_version\":{}", SchemaVersion::CURRENT.number());
            assert!(
                lines("HEAD", 'a', &["double"])
                    .iter()
                    .all(|line| line.contains(&expected))
            );
        }

        #[test]
        fn every_line_carries_the_head_and_the_selector() {
            let rendered = lines("main..", 'a', &["double"]);
            assert!(
                rendered
                    .iter()
                    .all(|line| line.contains("\"selector\":\"main..\""))
            );
            assert!(rendered.iter().all(|line| line.contains("\"head\":\"aaaa")));
        }

        #[test]
        fn every_line_carries_the_pinned_tool_versions() {
            assert!(
                lines("HEAD", 'a', &["double"])
                    .iter()
                    .all(|line| line.contains("{\"name\":\"rustc\",\"version\":\"1.97.0\"}"))
            );
        }

        #[test]
        fn observations_precede_the_summary_in_canonical_plan_order() {
            let rendered = lines("HEAD", 'a', &["beta", "alpha"]);
            let first = rendered.first().expect("a run renders its first task");
            assert!(first.contains("\"task_id\":\"model::alpha#test\""));
        }

        #[test]
        fn a_permuted_plan_renders_identically() {
            assert_eq!(
                lines("HEAD", 'a', &["alpha", "beta"]),
                lines("HEAD", 'a', &["beta", "alpha"])
            );
        }

        #[test]
        fn every_line_is_a_single_line_object() {
            assert!(
                lines("HEAD", 'a', &["double"])
                    .iter()
                    .all(|line| line.starts_with('{') && line.ends_with('}'))
            );
        }

        #[test]
        fn a_passing_plan_reports_a_passing_verdict() {
            let rendered = lines("HEAD", 'a', &["double"]);
            let last = rendered.last().expect("a run renders at least one line");
            assert!(last.contains("\"verdict\":\"passed\""));
        }
        #[test]
        fn a_pre_observation_refusal_is_named_as_a_runner_failure() {
            let failure = TaskFailure::RunnerFailure {
                class: FailureClass::Tooling,
                detail: Diagnostic::bounded("cargo-nextest could not start"),
            };

            let rendered = failed(&failure).render();

            assert_eq!(
                rendered,
                "{\"class\":\"tooling\",\"detail\":\"cargo-nextest could not start\",\
                 \"kind\":\"runner-failure\"}"
            );
        }

        #[test]
        fn default_mode_omits_the_coverage_claim() {
            let events = run("HEAD", 'a', &["double"])
                .events()
                .expect("the fixture evidence must compose");
            let task = events.first().expect("the task event must exist");
            let summary = events.last().expect("the summary event must exist");
            let claim = Key::parse("coverage_claim").expect("the claim key must parse");

            assert_eq!(task.object().get(&claim), None);
            assert_eq!(
                field(summary, "tasks"),
                "[{\"state\":\"passed\",\"task_id\":\"model::double#test\",\
                 \"task_kind\":\"test\"}]"
            );
        }

        #[test]
        fn propagates_a_task_claim_composition_refusal() {
            let mut refuse = |_claim| {
                Err(Error::IntegerOutOfRange {
                    domain: "generated function count",
                    value: 2,
                })
            };

            let error = coverage_pass()
                .composed_events(&mut refuse)
                .expect_err("a task claim refusal must propagate");

            assert!(matches!(error, Error::IntegerOutOfRange { .. }));
        }

        #[test]
        fn propagates_a_summary_claim_composition_refusal() {
            let mut calls: u8 = 0;
            let mut refuse_second = |claim| {
                calls = calls.wrapping_add(1);
                if calls == 1 {
                    coverage_claim(claim)
                } else {
                    Err(Error::IntegerOutOfRange {
                        domain: "generated function count",
                        value: 2,
                    })
                }
            };

            let error = coverage_pass()
                .composed_events(&mut refuse_second)
                .expect_err("a summary claim refusal must propagate");

            assert!(matches!(error, Error::IntegerOutOfRange { .. }));
        }

        #[test]
        fn rendering_propagates_a_claim_composition_refusal() {
            let mut refuse = |_claim| {
                Err(Error::IntegerOutOfRange {
                    domain: "generated function count",
                    value: 2,
                })
            };

            let error = coverage_pass()
                .render_with(&mut refuse)
                .expect_err("a rendering refusal must propagate");

            assert!(matches!(error, Error::IntegerOutOfRange { .. }));
        }

        #[test]
        fn mutation_scopes_render_their_exact_contract_class() {
            let function = key("double");
            let unit = super::super::contracts(&TaskScope::MutationUnit {
                unit: contracts::<Unit>(&function),
            })
            .render();
            let property = super::super::contracts(&TaskScope::MutationProperty {
                property: contracts::<Property>(&function),
            })
            .render();

            assert_eq!(
                (unit, property),
                (
                    "[{\"class\":\"unit\",\"prefix\":\"model::tests::double\",\
                     \"test_count\":1}]"
                        .to_owned(),
                    "[{\"class\":\"property\",\"prefix\":\"model::proptests::double\",\
                     \"test_count\":1}]"
                        .to_owned(),
                )
            );
        }

        #[test]
        fn mutation_verdict_evidence_is_identical_in_task_and_summary() {
            let events = mutation_run()
                .events()
                .expect("the mutation evidence must compose");
            let task = events.first().expect("the mutation task event must exist");
            let summary = events
                .last()
                .expect("the mutation summary event must exist");
            let key = Key::parse("mutation_evidence").expect("the evidence key must parse");
            let evidence = task.object().get(&key).map(Value::render);
            let tasks = field(summary, "tasks");
            let expected_evidence = "{\"caught\":{\"count\":1,\"items\":[{\"file\":\
                \"alpha/src/lib.rs\",\"function\":\"double\",\"function_span\":{\
                \"end_exclusive\":{\"column\":2,\"line\":9},\"start\":{\"column\":1,\
                \"line\":1}},\"genre\":\"FnValue\",\"mutation_span\":{\"end_exclusive\":{\
                \"column\":6,\"line\":2},\"start\":{\"column\":5,\"line\":2}},\
                \"name\":\"caught\",\"package\":\"alpha\",\"replacement\":\"0\",\
                \"return_type\":\"-> u64\"}]},\"unviable\":{\"count\":1,\"items\":[{\
                \"file\":\"alpha/src/lib.rs\",\"function\":\"double\",\
                \"function_span\":{\"end_exclusive\":{\"column\":2,\"line\":9},\
                \"start\":{\"column\":1,\"line\":1}},\"genre\":\"FnValue\",\
                \"mutation_span\":{\"end_exclusive\":{\"column\":6,\"line\":3},\
                \"start\":{\"column\":5,\"line\":3}},\"name\":\"unviable\",\
                \"package\":\"alpha\",\"replacement\":\"0\",\"return_type\":\"-> u64\"}]}}";
            let expected_tasks = format!(
                "[{{\"mutation_evidence\":{expected_evidence},\"state\":\"passed\",\
                 \"task_id\":\"model::double#mutation-unit\",\
                 \"task_kind\":\"mutation-unit\"}}]"
            );

            assert_eq!(
                (evidence, tasks),
                (Some(expected_evidence.to_owned()), expected_tasks)
            );
        }

        #[test]
        fn mutation_candidate_counts_and_order_are_preserved() {
            let run = mutation_pass(
                vec![mutant("caught-second", 4), mutant("caught-first", 2)],
                vec![mutant("unviable-second", 5), mutant("unviable-first", 3)],
            );

            let events = run.events().expect("the mutation evidence must compose");
            let task = events.first().expect("the mutation task event must exist");
            let summary = events
                .last()
                .expect("the mutation summary event must exist");
            let task_evidence: serde_json::Value =
                serde_json::from_str(&field(task, "mutation_evidence"))
                    .expect("the task evidence must parse");
            let summary_tasks: serde_json::Value = serde_json::from_str(&field(summary, "tasks"))
                .expect("the summary tasks must parse");
            let summary_evidence = summary_tasks
                .pointer("/0/mutation_evidence")
                .expect("the summary evidence must exist");
            let expected_count: u64 = 2;
            let observed = (
                task_evidence
                    .pointer("/caught/count")
                    .and_then(serde_json::Value::as_u64),
                task_evidence
                    .pointer("/caught/items/0/name")
                    .and_then(serde_json::Value::as_str),
                task_evidence
                    .pointer("/caught/items/1/name")
                    .and_then(serde_json::Value::as_str),
                task_evidence
                    .pointer("/unviable/count")
                    .and_then(serde_json::Value::as_u64),
                task_evidence
                    .pointer("/unviable/items/0/name")
                    .and_then(serde_json::Value::as_str),
                task_evidence
                    .pointer("/unviable/items/1/name")
                    .and_then(serde_json::Value::as_str),
                summary_evidence == &task_evidence,
            );

            assert_eq!(
                observed,
                (
                    Some(expected_count),
                    Some("caught-second"),
                    Some("caught-first"),
                    Some(expected_count),
                    Some("unviable-second"),
                    Some("unviable-first"),
                    true,
                )
            );
        }

        #[test]
        fn explicit_empty_mutation_evidence_is_not_omitted() {
            let events = mutation_pass(Vec::new(), Vec::new())
                .events()
                .expect("the empty mutation evidence must compose");
            let task = events.first().expect("the mutation task event must exist");
            let summary = events
                .last()
                .expect("the mutation summary event must exist");

            let observed = (field(task, "mutation_evidence"), field(summary, "tasks"));

            assert_eq!(
                observed,
                (
                    "{\"caught\":{\"count\":0,\"items\":[]},\"unviable\":{\
                     \"count\":0,\"items\":[]}}"
                        .to_owned(),
                    "[{\"mutation_evidence\":{\"caught\":{\"count\":0,\"items\":[]},\
                     \"unviable\":{\"count\":0,\"items\":[]}},\"state\":\"passed\",\
                     \"task_id\":\"model::double#mutation-unit\",\
                     \"task_kind\":\"mutation-unit\"}]"
                        .to_owned(),
                )
            );
        }

        #[test]
        fn mutation_failure_retains_gating_and_non_gating_evidence() {
            let finding = MutationFailure {
                candidate: mutant("survivor", 4),
                kind: MutationFailureKind::Surviving,
            };
            let run = mutation_run_with(TerminalState::Failed {
                observation: Observation::blank().with_mutation_evidence(MutationEvidence::new(
                    vec![mutant("caught", 2)],
                    vec![mutant("unviable", 3)],
                )),
                failure: TaskFailure::MutationFailures {
                    findings: Box::new(MutationFailures::new(finding, Vec::new())),
                },
            });

            let events = run.events().expect("the mutation failure must compose");
            let task = events.first().expect("the mutation task event must exist");
            let summary = events
                .last()
                .expect("the mutation summary event must exist");
            let evidence = field(task, "mutation_evidence");
            let rendered_failure = field(task, "failure");
            let tasks = field(summary, "tasks");

            assert_eq!(
                (rendered_failure, tasks),
                (
                    "{\"class\":\"verification\",\"count\":1,\"items\":[{\
                     \"candidate\":{\"file\":\"alpha/src/lib.rs\",\"function\":\"double\",\
                     \"function_span\":{\"end_exclusive\":{\"column\":2,\"line\":9},\
                     \"start\":{\"column\":1,\"line\":1}},\"genre\":\"FnValue\",\
                     \"mutation_span\":{\"end_exclusive\":{\"column\":6,\"line\":4},\
                     \"start\":{\"column\":5,\"line\":4}},\"name\":\"survivor\",\
                     \"package\":\"alpha\",\"replacement\":\"0\",\
                     \"return_type\":\"-> u64\"},\"kind\":\"surviving\"}],\
                     \"kind\":\"mutation-failures\"}"
                        .to_owned(),
                    format!(
                        "[{{\"failure_class\":\"verification\",\"mutation_evidence\":\
                         {evidence},\"state\":\"failed\",\
                         \"task_id\":\"model::double#mutation-unit\",\
                         \"task_kind\":\"mutation-unit\"}}]"
                    ),
                )
            );
        }

        #[test]
        fn mutation_refusal_omits_evidence() {
            let run = mutation_run_with(TerminalState::Failed {
                observation: Observation::blank(),
                failure: TaskFailure::RunnerFailure {
                    class: FailureClass::Tooling,
                    detail: Diagnostic::bounded("cargo-mutants could not start"),
                },
            });

            let events = run.events().expect("the mutation refusal must compose");
            let task = events.first().expect("the mutation task event must exist");
            let summary = events
                .last()
                .expect("the mutation summary event must exist");
            let key = Key::parse("mutation_evidence").expect("the evidence key must parse");
            let observed = (task.object().get(&key), field(summary, "tasks"));

            assert_eq!(
                observed,
                (
                    None,
                    "[{\"failure_class\":\"tooling\",\"state\":\"failed\",\
                     \"task_id\":\"model::double#mutation-unit\",\
                     \"task_kind\":\"mutation-unit\"}]"
                        .to_owned(),
                )
            );
        }

        #[test]
        fn withheld_mutation_task_omits_evidence() {
            let run = mutation_run_with(TerminalState::Withheld {
                reason: Withheld::Unstarted,
            });

            let events = run.events().expect("the withheld mutation must compose");
            let task = events.first().expect("the mutation task event must exist");
            let summary = events
                .last()
                .expect("the mutation summary event must exist");
            let key = Key::parse("mutation_evidence").expect("the evidence key must parse");
            let observed = (task.object().get(&key), field(summary, "tasks"));

            assert_eq!(
                observed,
                (
                    None,
                    "[{\"state\":\"unstarted\",\"task_id\":\
                     \"model::double#mutation-unit\",\"task_kind\":\"mutation-unit\"}]"
                        .to_owned(),
                )
            );
        }

        #[test]
        fn nonmutation_events_omit_mutation_evidence() {
            let default_events = run("HEAD", 'a', &["double"])
                .events()
                .expect("the default evidence must compose");
            let coverage_events = coverage_pass()
                .events()
                .expect("the coverage evidence must compose");
            let key = Key::parse("mutation_evidence").expect("the evidence key must parse");

            let observed = [
                default_events.first().expect("the default task must exist"),
                default_events
                    .last()
                    .expect("the default summary must exist"),
                coverage_events
                    .first()
                    .expect("the coverage task must exist"),
                coverage_events
                    .last()
                    .expect("the coverage summary must exist"),
            ]
            .map(|event| event.object().get(&key));

            assert_eq!(observed, [None, None, None, None]);
        }

        #[test]
        fn a_coverage_failure_retains_each_item_and_its_task_provenance() {
            let events = coverage_failure()
                .events()
                .expect("the fixture evidence must compose");
            let event = events.first().expect("the task event must exist");

            let observed = [
                "target",
                "task_kind",
                "target_detail",
                "contracts",
                "tools",
                "coverage_claim",
                "failure",
            ]
            .map(|name| field(event, name));

            assert_eq!(
                observed,
                [
                    "\"model::double\"".to_owned(),
                    "\"coverage-unit\"".to_owned(),
                    "{\"cargo_target\":\"rust-test-isolator\",\"file\":\"src/lib.rs\",\
                     \"function_kind\":\"free-function\",\"module_path\":\"model\",\
                     \"package\":\"rust-test-isolator\",\"span_end\":32,\"span_start\":0,\
                     \"target_kind\":\"lib\",\"visibility\":\"public\"}"
                        .to_owned(),
                    "[{\"class\":\"unit\",\"prefix\":\"model::tests::double\",\
                     \"test_count\":1}]"
                        .to_owned(),
                    coverage_tools(),
                    CLAIM_JSON.to_owned(),
                    "{\"class\":\"verification\",\"count\":2,\"items\":[{\"dimension\":{\
                     \"kind\":\"function\"},\
                     \"execution_count\":0,\"location\":{\"end_exclusive\":{\"column\":4,\
                     \"line\":7},\"start\":{\"column\":2,\"line\":3}}},{\"dimension\":{\
                     \"kind\":\"branch\",\"side\":\"not-taken\"},\"execution_count\":0,\
                     \"location\":{\"end_exclusive\":{\"column\":9,\"line\":4},\"start\":{\
                     \"column\":1,\"line\":4}}}],\"kind\":\"uncovered-items\"}"
                        .to_owned(),
                ],
                "one self-contained event must bind exact findings to their function and class"
            );
        }

        #[test]
        fn mutation_failure_evidence_retains_all_exact_kinds_in_order() {
            let expected = [
                ("survivor", 2, MutationFailureKind::Surviving),
                ("timeout", 3, MutationFailureKind::TimedOut),
                ("missing", 4, MutationFailureKind::Unaccounted),
            ];
            let items = expected.map(|(name, line, kind)| MutationFailure {
                candidate: mutant(name, line),
                kind,
            });
            let [first, second, third] = items;
            let failure = TaskFailure::MutationFailures {
                findings: Box::new(MutationFailures::new(first, vec![second, third])),
            };

            let rendered = failed(&failure).render();
            let document: serde_json::Value =
                serde_json::from_str(&rendered).expect("the evidence must parse");

            assert_eq!(
                document
                    .pointer("/count")
                    .and_then(serde_json::Value::as_u64),
                Some(3)
            );
            for (index, (name, line, kind)) in expected.into_iter().enumerate() {
                let field = |suffix: &str| format!("/items/{index}/{suffix}");
                let text = |suffix: &str| {
                    document
                        .pointer(&field(suffix))
                        .and_then(serde_json::Value::as_str)
                };
                assert_eq!(text("kind"), Some(kind.name()));
                assert_eq!(text("candidate/name"), Some(name));
                assert_eq!(text("candidate/package"), Some("alpha"));
                assert_eq!(text("candidate/file"), Some("alpha/src/lib.rs"));
                assert_eq!(text("candidate/function"), Some("double"));
                assert_eq!(text("candidate/replacement"), Some("0"));
                assert_eq!(text("candidate/return_type"), Some("-> u64"));
                assert_eq!(
                    document
                        .pointer(&field("candidate/mutation_span/start/line"))
                        .and_then(serde_json::Value::as_u64),
                    Some(line)
                );
            }
        }

        #[test]
        fn a_passing_coverage_task_and_summary_retain_the_same_claim() {
            let events = coverage_pass()
                .events()
                .expect("the fixture evidence must compose");
            let task = events.first().expect("the task event must exist");
            let summary = events.last().expect("the summary event must exist");

            assert_eq!(field(task, "coverage_claim"), CLAIM_JSON);
            assert_eq!(
                field(summary, "tasks"),
                "[{\"coverage_claim\":{\"boundary\":\
                 \"task-target-owned-source-span\",\"generated_function_count\":2,\
                 \"kind\":\"source-level-union\"},\"state\":\"passed\",\
                 \"task_id\":\"model::double#coverage-unit\",\
                 \"task_kind\":\"coverage-unit\"}]"
            );
        }

        #[test]
        fn every_event_retains_the_exact_coverage_probe_identity() {
            let events = coverage_failure()
                .events()
                .expect("the fixture evidence must compose");
            let expected = coverage_tools();

            assert!(events.iter().all(|event| field(event, "tools") == expected));
        }

        #[test]
        fn the_summary_retains_each_actual_failure_class() {
            let events = coverage_failure()
                .events()
                .expect("the fixture evidence must compose");
            let summary = events.last().expect("the summary event must exist");

            assert_eq!(
                field(summary, "tasks"),
                "[{\"coverage_claim\":{\"boundary\":\"task-target-owned-source-span\",\
                 \"generated_function_count\":2,\"kind\":\"source-level-union\"},\
                 \"failure_class\":\"verification\",\"state\":\"failed\",\
                 \"task_id\":\"model::double#coverage-unit\",\
                 \"task_kind\":\"coverage-unit\"}]"
            );
        }
    }
}
