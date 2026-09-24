//! The canonical JSON value model the evidence renderer emits.
//!
//! The model is deliberately smaller than JSON. There is no floating
//! point number, so IDEA Section 5.5's ban on percentages is a
//! property of the value type rather than a rule a renderer could
//! forget; there is no null, so an absent fact is an absent key
//! instead of a value every consumer must special-case; and every
//! integer is unsigned, because no count, offset, line, or exit code
//! in this product is negative.
//!
//! Object keys live in an ordered map, so duplicate keys are
//! unrepresentable and key order is canonical by construction. Every
//! control character is escaped, so a rendered value can never carry
//! a newline: one event is one line without the renderer having to
//! promise it.

#![expect(
    clippy::implicit_return,
    reason = "the renderer uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from key to rendered document"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use core::error;
use core::fmt;
use core::fmt::Write as _;
use std::collections::BTreeMap;

/// The greatest accepted length of one object key, in bytes.
pub const MAX_KEY_BYTES: usize = 64;

/// One failure while composing a canonical JSON document.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the composition refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// An object key is empty.
    EmptyKey,
    /// An object key is longer than [`MAX_KEY_BYTES`].
    LongKey {
        /// The rejected length in bytes.
        length: usize,
    },
    /// An object key holds a character outside the grammar.
    MalformedKey {
        /// The refused character.
        character: char,
    },
    /// An object names one key twice.
    DuplicateKey {
        /// The repeated key.
        key: String,
    },
}

impl fmt::Display for Error {
    #[inline]
    #[expect(
        clippy::use_debug,
        reason = "a refused key character is untrusted input; Debug formatting escapes it"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyKey => write!(f, "an object key must not be empty"),
            Self::LongKey { length } => write!(
                f,
                "an object key of {length} bytes is above the {MAX_KEY_BYTES}-byte limit"
            ),
            Self::MalformedKey { character } => {
                write!(f, "character {character:?} is not allowed in an object key")
            }
            Self::DuplicateKey { key } => write!(f, "an object names the key {key} twice"),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// One object key.
///
/// The grammar is lowercase ASCII with underscores, which is the
/// spelling the compatibility surface publishes; anything else would
/// need escaping and would not be a stable field name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(String);

/// One fixed evidence key whose validity is closed by its variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KnownKey {
    /// Every exact source acquisition that jointly caused one refusal.
    Acquisitions,
    /// The total bytes retained across generated artifacts.
    AggregateUsedBytes,
    /// One child process argument list.
    Arguments,
    /// The stable cause of one pre-plan failure.
    Cause,
    /// One bounded child presentation.
    Child,
    /// Every completed child that jointly caused one refusal.
    Children,
    /// One child completion presentation.
    Completion,
    /// What one failure checked.
    Checked,
    /// One invocation cleanup phase result.
    Cleanup,
    /// Every exact Git call that contributed to one source acquisition.
    Calls,
    /// One child working directory.
    Directory,
    /// One child environment presentation.
    Environment,
    /// One invocation execution phase result.
    Execution,
    /// The exact external command associated with a failure.
    Command,
    /// One invocation-owned Git index path.
    IndexFile,
    /// One logical Git invocation.
    Invocation,
    /// One request-local artifact limit.
    LimitBytes,
    /// One mutation listing kind.
    Listing,
    /// One artifact output path.
    Output,
    /// One invocation lifecycle phase.
    Phase,
    /// One child program.
    Program,
    /// The source-owned projection that refused completed output.
    Projection,
    /// One bounded request presentation.
    Request,
    /// One pre-plan operation stage.
    Stage,
    /// One invocation postflight phase result.
    Postflight,
    /// One standard-output capture policy.
    StdoutCapture,
    /// One original target index.
    TargetIndex,
    /// One environment variable value.
    Value,
    /// Whether verbose presentation was requested.
    Verbose,
    /// The bytes written before cancellation.
    WrittenBytes,
    /// One exact tool build suffix.
    Build,
    /// The exact source-level coverage boundary.
    Boundary,
    /// The Cargo target name.
    CargoTarget,
    /// The non-secret identity of ignored, external, and ambient Cargo inputs.
    CargoExecutionInputs,
    /// Mutation candidates caught by this task's exact class.
    Caught,
    /// One structured mutation candidate.
    Candidate,
    /// The proven number of generated mutation candidates.
    CandidateCount,
    /// One contract class.
    Class,
    /// The current checkout tree.
    Checkout,
    /// The Cargo configuration graph fingerprint.
    ConfigurationGraph,
    /// One count.
    Count,
    /// One source-level coverage claim.
    CoverageClaim,
    /// The task contract sets.
    Contracts,
    /// One bounded failure detail.
    Detail,
    /// One coverage dimension.
    Dimension,
    /// The first excluded source position.
    EndExclusive,
    /// The event discriminator.
    Event,
    /// The known zero execution count of an uncovered item.
    ExecutionCount,
    /// One child exit status.
    Exit,
    /// Whether one tool identity came from an exact probe.
    Exact,
    /// Whether scheduling stops after one decisive failure.
    FailFast,
    /// One source file.
    File,
    /// The nested failure object.
    Failure,
    /// One broad task failure class.
    FailureClass,
    /// One function-query selection disposition.
    Disposition,
    /// One function name.
    Function,
    /// What one failure found.
    Found,
    /// One function kind.
    FunctionKind,
    /// One complete function source span.
    FunctionSpan,
    /// The number of generated functions unioned into a claim.
    GeneratedFunctionCount,
    /// One cargo-mutants operator genre.
    Genre,
    /// The recorded head commit.
    Head,
    /// The inherited child-environment fingerprint.
    InheritedEnvironment,
    /// The requested concurrency.
    Jobs,
    /// One failure or state kind.
    Kind,
    /// One one-based source line.
    Line,
    /// One exact source location.
    Location,
    /// The verification mode.
    Mode,
    /// The invocation workflow.
    Workflow,
    /// The deterministic workflow identity.
    WorkflowId,
    /// The ordered workflow phases.
    Phases,
    /// One module path.
    ModulePath,
    /// One normalized selector projection.
    Normalized,
    /// One exact mutated source span.
    MutationSpan,
    /// One mutation verdict's non-gating evidence.
    MutationEvidence,
    /// Why an exact mutation task required no mutation execution.
    MutationApplicability,
    /// One tool name.
    Name,
    /// One task observation.
    Observation,
    /// Every exact uncovered item.
    Items,
    /// One package name.
    Package,
    /// One function's canonical owner.
    Owner,
    /// One caller-authored selection spelling.
    Original,
    /// One contract prefix.
    Prefix,
    /// One retained stream prefix.
    Retained,
    /// The next useful corrective action for one failure.
    Remedy,
    /// Every cleanup-proven invocation-owned path that remains.
    RetainedArtifacts,
    /// One mutation replacement text.
    Replacement,
    /// One stable applicability reason.
    Reason,
    /// One exact tool's reported executable name.
    ReportedName,
    /// One function return type rendering.
    ReturnType,
    /// The deterministic run identity.
    RunId,
    /// The evidence schema version.
    SchemaVersion,
    /// The raw selector.
    Selector,
    /// The normalized selector kind.
    SelectorKind,
    /// The closed invocation target selection.
    Selection,
    /// Every exact function query and its resolution.
    Queries,
    /// Every tool-inventoried selected production function.
    Functions,
    /// Every tool-inventoried production definition outside the denominator.
    Exclusions,
    /// One exact configuration predicate.
    Predicate,
    /// One source span end.
    SpanEnd,
    /// One source span start.
    SpanStart,
    /// The caller workspace lock-state fingerprint.
    SourceLock,
    /// One branch side.
    Side,
    /// The first included source position.
    Start,
    /// The task state.
    State,
    /// One applicability status.
    Status,
    /// The retained standard error.
    Stderr,
    /// The retained standard output.
    Stdout,
    /// The target function.
    Target,
    /// The target's structured identity.
    TargetDetail,
    /// One target kind.
    TargetKind,
    /// One trait path in a trait-method owner.
    TraitPath,
    /// The number of planned tasks.
    TaskCount,
    /// The task identity.
    TaskId,
    /// The task discriminator.
    TaskKind,
    /// The summary task list.
    Tasks,
    /// How the invocation reached its terminal summary.
    Termination,
    /// One contract test count.
    TestCount,
    /// The total produced stream bytes.
    TotalBytes,
    /// Whether a stream was truncated.
    Truncated,
    /// The pinned tools.
    Tools,
    /// Mutation candidates cargo-mutants could not build.
    Unviable,
    /// The aggregate verdict.
    Verdict,
    /// One tool version.
    Version,
    /// One function visibility.
    Visibility,
    /// One type path in a method owner.
    TypePath,
    /// One one-based source column.
    Column,
}

impl From<KnownKey> for Key {
    #[inline]
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive projection keeps the closed wire-key vocabulary auditable"
    )]
    fn from(known: KnownKey) -> Self {
        let text = match known {
            KnownKey::Acquisitions => "acquisitions",
            KnownKey::AggregateUsedBytes => "aggregate_used_bytes",
            KnownKey::Arguments => "arguments",
            KnownKey::Cause => "cause",
            KnownKey::Child => "child",
            KnownKey::Children => "children",
            KnownKey::Checked => "checked",
            KnownKey::Completion => "completion",
            KnownKey::Cleanup => "cleanup",
            KnownKey::Calls => "calls",
            KnownKey::Directory => "directory",
            KnownKey::Command => "command",
            KnownKey::Environment => "environment",
            KnownKey::Execution => "execution",
            KnownKey::IndexFile => "index_file",
            KnownKey::Invocation => "invocation",
            KnownKey::LimitBytes => "limit_bytes",
            KnownKey::Listing => "listing",
            KnownKey::Output => "output",
            KnownKey::Phase => "phase",
            KnownKey::Program => "program",
            KnownKey::Projection => "projection",
            KnownKey::Request => "request",
            KnownKey::Stage => "stage",
            KnownKey::Postflight => "postflight",
            KnownKey::StdoutCapture => "stdout_capture",
            KnownKey::TargetIndex => "target_index",
            KnownKey::Value => "value",
            KnownKey::Verbose => "verbose",
            KnownKey::WrittenBytes => "written_bytes",
            KnownKey::Build => "build",
            KnownKey::Boundary => "boundary",
            KnownKey::CargoTarget => "cargo_target",
            KnownKey::CargoExecutionInputs => "cargo_execution_inputs",
            KnownKey::Caught => "caught",
            KnownKey::Candidate => "candidate",
            KnownKey::CandidateCount => "candidate_count",
            KnownKey::Class => "class",
            KnownKey::Checkout => "checkout",
            KnownKey::ConfigurationGraph => "configuration_graph",
            KnownKey::Count => "count",
            KnownKey::CoverageClaim => "coverage_claim",
            KnownKey::Contracts => "contracts",
            KnownKey::Detail => "detail",
            KnownKey::Dimension => "dimension",
            KnownKey::EndExclusive => "end_exclusive",
            KnownKey::Event => "event",
            KnownKey::ExecutionCount => "execution_count",
            KnownKey::Exit => "exit",
            KnownKey::Exact => "exact",
            KnownKey::FailFast => "fail_fast",
            KnownKey::File => "file",
            KnownKey::Failure => "failure",
            KnownKey::FailureClass => "failure_class",
            KnownKey::Disposition => "disposition",
            KnownKey::Function => "function",
            KnownKey::Found => "found",
            KnownKey::FunctionKind => "function_kind",
            KnownKey::FunctionSpan => "function_span",
            KnownKey::GeneratedFunctionCount => "generated_function_count",
            KnownKey::Genre => "genre",
            KnownKey::Head => "head",
            KnownKey::InheritedEnvironment => "inherited_environment",
            KnownKey::Jobs => "jobs",
            KnownKey::Kind => "kind",
            KnownKey::Line => "line",
            KnownKey::Location => "location",
            KnownKey::Mode => "mode",
            KnownKey::Workflow => "workflow",
            KnownKey::WorkflowId => "workflow_id",
            KnownKey::Phases => "phases",
            KnownKey::ModulePath => "module_path",
            KnownKey::Normalized => "normalized",
            KnownKey::MutationSpan => "mutation_span",
            KnownKey::MutationEvidence => "mutation_evidence",
            KnownKey::MutationApplicability => "mutation_applicability",
            KnownKey::Name => "name",
            KnownKey::Observation => "observation",
            KnownKey::Items => "items",
            KnownKey::Package => "package",
            KnownKey::Owner => "owner",
            KnownKey::Original => "original",
            KnownKey::Prefix => "prefix",
            KnownKey::Retained => "retained",
            KnownKey::Remedy => "remedy",
            KnownKey::RetainedArtifacts => "retained_artifacts",
            KnownKey::Replacement => "replacement",
            KnownKey::Reason => "reason",
            KnownKey::ReportedName => "reported_name",
            KnownKey::ReturnType => "return_type",
            KnownKey::RunId => "run_id",
            KnownKey::SchemaVersion => "schema_version",
            KnownKey::Selector => "selector",
            KnownKey::SelectorKind => "selector_kind",
            KnownKey::Selection => "selection",
            KnownKey::Queries => "queries",
            KnownKey::Functions => "functions",
            KnownKey::Exclusions => "exclusions",
            KnownKey::Predicate => "predicate",
            KnownKey::Side => "side",
            KnownKey::SpanEnd => "span_end",
            KnownKey::SpanStart => "span_start",
            KnownKey::SourceLock => "source_lock",
            KnownKey::Start => "start",
            KnownKey::State => "state",
            KnownKey::Status => "status",
            KnownKey::Stderr => "stderr",
            KnownKey::Stdout => "stdout",
            KnownKey::Target => "target",
            KnownKey::TargetDetail => "target_detail",
            KnownKey::TargetKind => "target_kind",
            KnownKey::TraitPath => "trait_path",
            KnownKey::TaskCount => "task_count",
            KnownKey::TaskId => "task_id",
            KnownKey::TaskKind => "task_kind",
            KnownKey::Tasks => "tasks",
            KnownKey::Termination => "termination",
            KnownKey::TestCount => "test_count",
            KnownKey::TotalBytes => "total_bytes",
            KnownKey::Truncated => "truncated",
            KnownKey::Tools => "tools",
            KnownKey::Unviable => "unviable",
            KnownKey::Verdict => "verdict",
            KnownKey::Version => "version",
            KnownKey::Visibility => "visibility",
            KnownKey::TypePath => "type_path",
            KnownKey::Column => "column",
        };
        Self(text.to_owned())
    }
}

impl Key {
    /// Parses one object key.
    ///
    /// # Errors
    ///
    /// Returns an error when the key is empty, longer than
    /// [`MAX_KEY_BYTES`], or holds a character outside the lowercase
    /// ASCII and underscore grammar.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Err(Error::EmptyKey);
        }
        if text.len() > MAX_KEY_BYTES {
            return Err(Error::LongKey { length: text.len() });
        }
        if let Some(character) = text
            .chars()
            .find(|found| !found.is_ascii_lowercase() && !found.is_ascii_digit() && *found != '_')
        {
            return Err(Error::MalformedKey { character });
        }
        Ok(Self(text.to_owned()))
    }

    /// The key text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Key {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One canonically ordered JSON object.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Object(BTreeMap<Key, Value>);

impl Object {
    /// Builds one object from a closed set of known evidence keys.
    ///
    /// Repeating a variant is a programmer error in a fixed schema,
    /// so it fails immediately instead of entering the evidence model.
    #[inline]
    pub(super) fn from_known(entries: Vec<(Key, Value)>) -> Self {
        let expected = entries.len();
        let keyed: BTreeMap<Key, Value> = entries.into_iter().collect();
        assert_eq!(
            keyed.len(),
            expected,
            "a fixed evidence object must not repeat a known key"
        );
        Self(keyed)
    }

    /// Builds one object from its entries.
    ///
    /// # Errors
    ///
    /// Returns an error when two entries name one key.
    #[inline]
    pub fn new(entries: Vec<(Key, Value)>) -> Result<Self, Error> {
        let mut keyed: BTreeMap<Key, Value> = BTreeMap::new();
        for (key, value) in entries {
            if keyed.insert(key.clone(), value).is_some() {
                return Err(Error::DuplicateKey {
                    key: key.to_string(),
                });
            }
        }
        Ok(Self(keyed))
    }

    /// Every entry in canonical key order.
    #[inline]
    pub fn entries(&self) -> impl Iterator<Item = (&Key, &Value)> {
        self.0.iter()
    }

    /// The value one key names.
    #[inline]
    #[must_use]
    pub fn get(&self, key: &Key) -> Option<&Value> {
        self.0.get(key)
    }

    /// The number of entries.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the object names no keys.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The canonical single-line rendering of this object.
    #[inline]
    #[must_use]
    pub fn render(&self) -> String {
        let mut rendered = String::new();
        write_object(self, &mut rendered);
        rendered
    }
}

/// One canonical JSON value.
///
/// There is no floating point variant and no null variant: a
/// percentage and an explicitly absent fact are both things this
/// product does not emit.
#[expect(
    clippy::exhaustive_enums,
    reason = "the emitted JSON value set is closed by ARCHITECTURE Section 11.1: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// A boolean.
    Bool(bool),
    /// An unsigned integer.
    Number(u64),
    /// A string.
    Text(String),
    /// An ordered array.
    Array(Vec<Self>),
    /// A canonically ordered object.
    Object(Object),
}

impl Value {
    /// The canonical single-line rendering of this value.
    #[inline]
    #[must_use]
    pub fn render(&self) -> String {
        let mut rendered = String::new();
        write_value(self, &mut rendered);
        rendered
    }
}

/// Appends one value's canonical rendering.
fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => {
            write!(out, "{number}").unwrap_or_default();
        }
        Value::Text(text) => write_text(text, out),
        Value::Array(items) => {
            out.push('[');
            for (position, item) in items.iter().enumerate() {
                if position != 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        Value::Object(object) => write_object(object, out),
    }
}

/// Appends one object's canonical rendering.
fn write_object(object: &Object, out: &mut String) {
    out.push('{');
    for (position, (key, value)) in object.entries().enumerate() {
        if position != 0 {
            out.push(',');
        }
        write_text(key.text(), out);
        out.push(':');
        write_value(value, out);
    }
    out.push('}');
}

/// Appends one string's canonical rendering.
///
/// Every control character is escaped, so no rendered document can
/// carry a newline and one event therefore occupies exactly one line.
fn write_text(text: &str, out: &mut String) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control.is_control() => {
                write!(out, "\\u{:04x}", u32::from(control)).unwrap_or_default();
            }
            plain => out.push(plain),
        }
    }
    out.push('"');
}

/// Canonical JSON tests grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use crate::evidence::json::{Key, KnownKey};

    pub(super) const KNOWN_KEYS: &[(KnownKey, &str)] = &[
        (KnownKey::Acquisitions, "acquisitions"),
        (KnownKey::AggregateUsedBytes, "aggregate_used_bytes"),
        (KnownKey::Arguments, "arguments"),
        (KnownKey::Cause, "cause"),
        (KnownKey::Child, "child"),
        (KnownKey::Children, "children"),
        (KnownKey::Checked, "checked"),
        (KnownKey::Completion, "completion"),
        (KnownKey::Cleanup, "cleanup"),
        (KnownKey::Calls, "calls"),
        (KnownKey::Directory, "directory"),
        (KnownKey::Command, "command"),
        (KnownKey::Environment, "environment"),
        (KnownKey::Execution, "execution"),
        (KnownKey::IndexFile, "index_file"),
        (KnownKey::Invocation, "invocation"),
        (KnownKey::LimitBytes, "limit_bytes"),
        (KnownKey::Listing, "listing"),
        (KnownKey::Output, "output"),
        (KnownKey::Phase, "phase"),
        (KnownKey::Program, "program"),
        (KnownKey::Projection, "projection"),
        (KnownKey::Request, "request"),
        (KnownKey::Stage, "stage"),
        (KnownKey::Postflight, "postflight"),
        (KnownKey::StdoutCapture, "stdout_capture"),
        (KnownKey::TargetIndex, "target_index"),
        (KnownKey::Value, "value"),
        (KnownKey::Verbose, "verbose"),
        (KnownKey::WrittenBytes, "written_bytes"),
        (KnownKey::Build, "build"),
        (KnownKey::Boundary, "boundary"),
        (KnownKey::CargoTarget, "cargo_target"),
        (KnownKey::CargoExecutionInputs, "cargo_execution_inputs"),
        (KnownKey::Caught, "caught"),
        (KnownKey::Candidate, "candidate"),
        (KnownKey::CandidateCount, "candidate_count"),
        (KnownKey::Class, "class"),
        (KnownKey::Checkout, "checkout"),
        (KnownKey::ConfigurationGraph, "configuration_graph"),
        (KnownKey::Count, "count"),
        (KnownKey::CoverageClaim, "coverage_claim"),
        (KnownKey::Contracts, "contracts"),
        (KnownKey::Detail, "detail"),
        (KnownKey::Dimension, "dimension"),
        (KnownKey::EndExclusive, "end_exclusive"),
        (KnownKey::Event, "event"),
        (KnownKey::ExecutionCount, "execution_count"),
        (KnownKey::Exit, "exit"),
        (KnownKey::Exact, "exact"),
        (KnownKey::FailFast, "fail_fast"),
        (KnownKey::File, "file"),
        (KnownKey::Failure, "failure"),
        (KnownKey::FailureClass, "failure_class"),
        (KnownKey::Disposition, "disposition"),
        (KnownKey::Function, "function"),
        (KnownKey::Found, "found"),
        (KnownKey::FunctionKind, "function_kind"),
        (KnownKey::FunctionSpan, "function_span"),
        (KnownKey::GeneratedFunctionCount, "generated_function_count"),
        (KnownKey::Genre, "genre"),
        (KnownKey::Head, "head"),
        (KnownKey::InheritedEnvironment, "inherited_environment"),
        (KnownKey::Jobs, "jobs"),
        (KnownKey::Kind, "kind"),
        (KnownKey::Line, "line"),
        (KnownKey::Location, "location"),
        (KnownKey::Mode, "mode"),
        (KnownKey::Workflow, "workflow"),
        (KnownKey::WorkflowId, "workflow_id"),
        (KnownKey::Phases, "phases"),
        (KnownKey::ModulePath, "module_path"),
        (KnownKey::Normalized, "normalized"),
        (KnownKey::MutationSpan, "mutation_span"),
        (KnownKey::MutationEvidence, "mutation_evidence"),
        (KnownKey::MutationApplicability, "mutation_applicability"),
        (KnownKey::Name, "name"),
        (KnownKey::Observation, "observation"),
        (KnownKey::Items, "items"),
        (KnownKey::Package, "package"),
        (KnownKey::Owner, "owner"),
        (KnownKey::Original, "original"),
        (KnownKey::Prefix, "prefix"),
        (KnownKey::Retained, "retained"),
        (KnownKey::Remedy, "remedy"),
        (KnownKey::RetainedArtifacts, "retained_artifacts"),
        (KnownKey::Replacement, "replacement"),
        (KnownKey::Reason, "reason"),
        (KnownKey::ReportedName, "reported_name"),
        (KnownKey::ReturnType, "return_type"),
        (KnownKey::RunId, "run_id"),
        (KnownKey::SchemaVersion, "schema_version"),
        (KnownKey::Selector, "selector"),
        (KnownKey::SelectorKind, "selector_kind"),
        (KnownKey::Selection, "selection"),
        (KnownKey::Queries, "queries"),
        (KnownKey::Functions, "functions"),
        (KnownKey::Exclusions, "exclusions"),
        (KnownKey::Predicate, "predicate"),
        (KnownKey::Side, "side"),
        (KnownKey::SpanEnd, "span_end"),
        (KnownKey::SpanStart, "span_start"),
        (KnownKey::SourceLock, "source_lock"),
        (KnownKey::Start, "start"),
        (KnownKey::State, "state"),
        (KnownKey::Status, "status"),
        (KnownKey::Stderr, "stderr"),
        (KnownKey::Stdout, "stdout"),
        (KnownKey::Target, "target"),
        (KnownKey::TargetDetail, "target_detail"),
        (KnownKey::TargetKind, "target_kind"),
        (KnownKey::TraitPath, "trait_path"),
        (KnownKey::TaskCount, "task_count"),
        (KnownKey::TaskId, "task_id"),
        (KnownKey::TaskKind, "task_kind"),
        (KnownKey::Tasks, "tasks"),
        (KnownKey::Termination, "termination"),
        (KnownKey::TestCount, "test_count"),
        (KnownKey::TotalBytes, "total_bytes"),
        (KnownKey::Truncated, "truncated"),
        (KnownKey::Tools, "tools"),
        (KnownKey::Unviable, "unviable"),
        (KnownKey::Verdict, "verdict"),
        (KnownKey::Version, "version"),
        (KnownKey::Visibility, "visibility"),
        (KnownKey::TypePath, "type_path"),
        (KnownKey::Column, "column"),
    ];

    /// Parses a key the fixtures require to be valid.
    fn key(text: &str) -> Key {
        Key::parse(text).expect("the fixture key must parse")
    }

    mod key {
        mod from {
            mod known_key {
                use crate::evidence::json::{Key, tests::KNOWN_KEYS};
                use std::collections::BTreeSet;

                #[test]
                fn projects_every_closed_wire_key_exactly_once() {
                    let found = KNOWN_KEYS
                        .iter()
                        .map(|(known, expected)| (Key::from(*known).text().to_owned(), *expected))
                        .collect::<Vec<_>>();
                    assert!(found.iter().all(|(actual, expected)| actual == expected));
                    assert_eq!(
                        found
                            .iter()
                            .map(|(actual, _expected)| actual)
                            .collect::<BTreeSet<_>>()
                            .len(),
                        KNOWN_KEYS.len()
                    );
                }
            }
        }
    }

    /// The `Error` rendering contract.
    mod error_display {
        use crate::evidence::json::{Error, MAX_KEY_BYTES};

        #[test]
        fn renders_every_refusal() {
            assert_eq!(
                Error::EmptyKey.to_string(),
                "an object key must not be empty"
            );
            assert_eq!(
                Error::LongKey {
                    length: MAX_KEY_BYTES + 1,
                }
                .to_string(),
                "an object key of 65 bytes is above the 64-byte limit"
            );
            assert_eq!(
                Error::MalformedKey { character: '-' }.to_string(),
                "character '-' is not allowed in an object key"
            );
            assert_eq!(
                Error::DuplicateKey {
                    key: "event".to_owned(),
                }
                .to_string(),
                "an object names the key event twice"
            );
        }
    }

    /// The `Key::parse` contract.
    mod key_parse {
        use crate::evidence::json::{Error, Key, MAX_KEY_BYTES};

        #[test]
        fn accepts_a_lowercase_key() {
            let parsed = Key::parse("schema_version").expect("a lowercase key parses");
            assert_eq!(parsed.text(), "schema_version");
        }

        #[test]
        fn accepts_a_digit_inside_a_key() {
            let parsed = Key::parse("tool_2").expect("an embedded digit parses");
            assert_eq!(parsed.text(), "tool_2");
        }

        #[test]
        fn rejects_an_empty_key() {
            assert_eq!(Key::parse(""), Err(Error::EmptyKey));
        }

        #[test]
        fn rejects_uppercase() {
            assert_eq!(
                Key::parse("schemaVersion"),
                Err(Error::MalformedKey { character: 'V' })
            );
        }

        #[test]
        fn rejects_a_dash() {
            assert_eq!(
                Key::parse("schema-version"),
                Err(Error::MalformedKey { character: '-' })
            );
        }

        #[test]
        fn accepts_the_longest_key() {
            let longest = "a".repeat(MAX_KEY_BYTES);
            assert_eq!(
                Key::parse(&longest).expect("the bound parses").text(),
                longest
            );
        }

        #[test]
        fn rejects_one_byte_past_the_longest_key() {
            let length = MAX_KEY_BYTES.wrapping_add(1);
            assert_eq!(
                Key::parse(&"a".repeat(length)),
                Err(Error::LongKey { length })
            );
        }
    }

    /// The `Object::new` contract.
    mod object_new {
        use super::key;
        use crate::evidence::json::{Error, KnownKey, Object, Value};

        #[test]
        fn accepts_an_empty_object() {
            let object = Object::new(Vec::new()).expect("an empty object builds");
            assert!(object.is_empty());
        }

        #[test]
        fn reports_its_entry_count_and_lookup() {
            let name = key("name");
            let object = Object::new(vec![(name.clone(), Value::Text("rustc".to_owned()))])
                .expect("one entry builds");
            assert_eq!(object.len(), 1);
            assert_eq!(object.get(&name), Some(&Value::Text("rustc".to_owned())));
        }

        #[test]
        #[should_panic(expected = "a fixed evidence object must not repeat a known key")]
        fn refuses_a_repeated_known_key() {
            let _object = Object::from_known(vec![
                (KnownKey::Event.into(), Value::Text("first".to_owned())),
                (KnownKey::Event.into(), Value::Text("second".to_owned())),
            ]);
        }

        #[test]
        fn orders_keys_canonically_regardless_of_input_order() {
            let forward = Object::new(vec![
                (key("alpha"), Value::Number(1)),
                (key("beta"), Value::Number(2)),
            ])
            .expect("two entries build");
            let reversed = Object::new(vec![
                (key("beta"), Value::Number(2)),
                (key("alpha"), Value::Number(1)),
            ])
            .expect("two entries build");
            assert_eq!(forward.render(), reversed.render());
        }

        #[test]
        fn rejects_a_repeated_key() {
            assert_eq!(
                Object::new(vec![
                    (key("alpha"), Value::Number(1)),
                    (key("alpha"), Value::Number(2)),
                ]),
                Err(Error::DuplicateKey {
                    key: "alpha".to_owned()
                })
            );
        }
    }

    /// The `Value::render` contract.
    mod value_render {
        use super::key;
        use crate::evidence::json::{Object, Value};

        #[test]
        fn renders_a_true_boolean() {
            assert_eq!(Value::Bool(true).render(), "true");
        }

        #[test]
        fn renders_a_false_boolean() {
            assert_eq!(Value::Bool(false).render(), "false");
        }

        #[test]
        fn renders_the_greatest_number() {
            assert_eq!(Value::Number(u64::MAX).render(), "18446744073709551615");
        }

        #[test]
        fn renders_a_plain_string() {
            assert_eq!(Value::Text("passed".to_owned()).render(), "\"passed\"");
        }

        #[test]
        fn escapes_a_quotation_mark() {
            assert_eq!(Value::Text("a\"b".to_owned()).render(), "\"a\\\"b\"");
        }

        #[test]
        fn escapes_a_backslash() {
            assert_eq!(Value::Text("a\\b".to_owned()).render(), "\"a\\\\b\"");
        }

        #[test]
        fn escapes_a_newline_so_one_event_stays_one_line() {
            assert_eq!(Value::Text("a\nb".to_owned()).render(), "\"a\\nb\"");
        }

        #[test]
        fn escapes_the_named_control_characters() {
            assert_eq!(
                Value::Text("\u{8}\u{c}\r\t".to_owned()).render(),
                "\"\\b\\f\\r\\t\""
            );
        }

        #[test]
        fn escapes_a_null_byte_as_a_unicode_sequence() {
            assert_eq!(Value::Text("a\u{0}b".to_owned()).render(), "\"a\\u0000b\"");
        }

        #[test]
        fn escapes_the_delete_control_character() {
            assert_eq!(Value::Text("a\u{7f}".to_owned()).render(), "\"a\\u007f\"");
        }

        #[test]
        fn keeps_non_control_unicode_unescaped() {
            assert_eq!(
                Value::Text("caf\u{e9}".to_owned()).render(),
                "\"caf\u{e9}\""
            );
        }

        #[test]
        fn renders_an_empty_array() {
            assert_eq!(Value::Array(Vec::new()).render(), "[]");
        }

        #[test]
        fn renders_a_nested_array() {
            let value = Value::Array(vec![
                Value::Number(1),
                Value::Array(vec![Value::Bool(false)]),
            ]);
            assert_eq!(value.render(), "[1,[false]]");
        }

        #[test]
        fn renders_an_empty_object() {
            let object = Object::new(Vec::new()).expect("an empty object builds");
            assert_eq!(Value::Object(object).render(), "{}");
        }

        #[test]
        fn renders_an_object_in_canonical_key_order() {
            let object = Object::new(vec![
                (key("event"), Value::Text("run_summary".to_owned())),
                (key("schema_version"), Value::Number(1)),
            ])
            .expect("two entries build");
            assert_eq!(
                Value::Object(object).render(),
                "{\"event\":\"run_summary\",\"schema_version\":1}"
            );
        }
    }
}

/// Property tests for canonical JSON, grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "property tests fail by panicking; the harness reports the message"
)]
mod proptests {
    mod key {
        mod from {
            mod known_key {
                use crate::evidence::json::{Key, tests::KNOWN_KEYS};
                use proptest::prelude::*;

                proptest! {
                    #[test]
                    fn preserves_every_closed_wire_key_in_every_generated_order(
                        rotate in 0..KNOWN_KEYS.len()
                    ) {
                        let mut cases = KNOWN_KEYS.to_vec();
                        cases.rotate_left(rotate);
                        for (known, expected) in cases {
                            let found = Key::from(known);
                            prop_assert_eq!(found.text(), expected);
                        }
                    }
                }
            }
        }
    }

    /// The `Value::render` contract.
    mod value_render {
        use crate::evidence::json::Value;
        use proptest::prelude::{any, prop_assert, proptest};

        proptest! {
            #[test]
            fn a_rendered_string_never_carries_a_line_break(text in any::<String>()) {
                let rendered = Value::Text(text).render();
                prop_assert!(!rendered.contains('\n'));
                prop_assert!(!rendered.contains('\r'));
            }

            #[test]
            fn a_rendered_string_is_balanced_by_its_quotation_marks(text in any::<String>()) {
                let rendered = Value::Text(text).render();
                prop_assert!(rendered.starts_with('"'));
                prop_assert!(rendered.ends_with('"'));
            }
        }
    }

    /// The `Object::new` contract.
    mod object_new {
        use crate::evidence::json::{Key, Object, Value};
        use proptest::collection::vec;
        use proptest::prelude::{prop_assert_eq, proptest};
        use proptest::string::string_regex;

        proptest! {
            #[test]
            fn reversing_the_entries_never_changes_the_rendering(
                names in vec(
                    string_regex("[a-z]{1,6}").expect("the pattern must compile"),
                    0..6,
                ),
            ) {
                let mut unique: Vec<String> = names;
                unique.sort();
                unique.dedup();
                let build = |order: &[String]| -> String {
                    let entries: Vec<(Key, Value)> = order
                        .iter()
                        .map(|name| {
                            (
                                Key::parse(name).expect("a generated key must parse"),
                                Value::Text(name.clone()),
                            )
                        })
                        .collect();
                    Object::new(entries)
                        .expect("distinct keys must build")
                        .render()
                };
                let forward = build(&unique);
                let mut backward = unique.clone();
                backward.reverse();
                prop_assert_eq!(forward, build(&backward));
            }
        }
    }
}
