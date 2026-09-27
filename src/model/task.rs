//! Verification tasks, terminal states, and the aggregate verdict
//! (ARCHITECTURE Section 4.4).
//!
//! The mode-to-scope rules of IDEA Sections 5.4 through 5.6 are
//! carried by the shape of [`crate::model::task::TaskScope`]. Default mode runs both
//! classes in one task, coverage mode runs exactly one class per
//! task, and mutation mode is gated by unit contracts alone; each is
//! its own variant holding exactly the class-tagged contract sets its
//! rule permits. A coverage task that mixes classes, a mutation task
//! gated by property tests, and a default task missing a class are
//! therefore compile errors rather than runtime checks, and the mode
//! is read off the scope instead of stored beside it.
//!
//! Task identity is the structured pair of the target's identity and
//! the scope's discriminator. It contains no selector, no inventory,
//! and no timing, so it is stable under equivalent selector spellings
//! and inventory permutations by construction rather than by
//! canonicalization.
//!
//! A terminal state that passed carries no exit status at all, so a
//! passing task whose child failed cannot be spelled; a terminal
//! state that failed carries a typed reason whose counted evidence is
//! non-zero or whose coverage evidence is structurally non-empty, so
//! a failure that proves nothing cannot be spelled either. A run
//! summary holds terminal states only, keyed by task
//! identity, so a summary containing a still-running task, a planned
//! task with no outcome, or an outcome with no planned task are all
//! unrepresentable — total accounting is the carrier, not a check.
//! The aggregate verdict is computed from those states rather than
//! stored, so the summary cannot disagree with its own verdict.

#![expect(
    clippy::implicit_return,
    reason = "the model uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible construction is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from job limit to run summary"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 4.4 names these types; the model keeps the documented spelling"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for one import adds no value"
)]

use crate::cli::Mode;
use crate::failure::FailureClass;
use crate::model::contract::{ContractSet, Property, TestClass, Unit};
use crate::model::function::{FunctionKey, TargetFunction};
use crate::model::mutation::MutationCandidate;
use crate::model::repository::RepositorySnapshot;
use core::error;
use core::fmt;
use core::iter::once;
use core::num::{NonZeroU8, NonZeroU16, NonZeroU32, NonZeroUsize};
use std::collections::BTreeMap;

/// The greatest accepted job limit. Estimated: a limit above this
/// bounds nothing on any machine the tool supports, and an unbounded
/// limit would let one invocation exhaust the process table.
pub const MAX_JOBS: u16 = 1024;

/// The greatest number of bytes one capture retains. Estimated: IDEA
/// Section 7 requires bounded child output, and this holds a full
/// runner failure report without letting a runaway child fill memory.
pub const MAX_CAPTURE_BYTES: usize = 0x0001_0000;

/// The greatest number of bytes retained for a complete structured
/// child document. Machine-readable inventories can be materially
/// larger than diagnostics, but remain bounded before parsing.
pub const MAX_STRUCTURED_CAPTURE_BYTES: usize = 0x0100_0000;

/// The greatest accepted length of one diagnostic rendering, in
/// bytes.
pub const MAX_DIAGNOSTIC_BYTES: usize = 1024;

/// Why a task outcome cannot carry truthful coverage evidence.
#[expect(
    clippy::exhaustive_enums,
    reason = "the coverage-claim mismatch set is closed by the task-state matrix: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageClaimMismatch {
    /// A task outside coverage mode carried a coverage claim.
    NonCoverageTask {
        /// The mode that cannot own the claim.
        mode: Mode,
    },
    /// A passing coverage verdict omitted its claim.
    MissingFromPassed,
    /// An uncovered-items verdict omitted its claim.
    MissingFromUncoveredItems,
    /// A coverage refusal carried a claim despite reaching no verdict.
    UnexpectedForRefusal,
}

/// Why a task outcome cannot carry truthful mutation evidence.
#[expect(
    clippy::exhaustive_enums,
    reason = "the mutation-evidence mismatch set is closed by the task-state matrix: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationEvidenceMismatch {
    /// A task outside mutation mode carried mutation evidence.
    NonMutationTask {
        /// The mode that cannot own the evidence.
        mode: Mode,
    },
    /// A mutation verdict omitted its evidence.
    MissingFromVerdict,
    /// A mutation refusal carried evidence despite reaching no verdict.
    UnexpectedForRefusal,
}

/// One failure while composing a task, a terminal state, or a run
/// summary.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the task-composition refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A job limit lies outside one through [`MAX_JOBS`].
    JobLimit {
        /// The refused limit.
        limit: usize,
    },
    /// A value exceeded its recorded upper bound.
    TooLong {
        /// The domain that carries the bound.
        domain: &'static str,
        /// The bound.
        limit: usize,
        /// The rejected size.
        length: usize,
    },
    /// A value was empty where the domain requires content.
    Empty {
        /// The domain that requires content.
        domain: &'static str,
    },
    /// A source position lies outside the one-based `u32` carrier.
    InvalidSourcePosition {
        /// The refused line.
        line: u64,
        /// The refused column.
        column: u64,
    },
    /// A half-open source location is empty or reversed.
    InvalidSourceLocation {
        /// The refused first position.
        start: SourcePosition,
        /// The refused exclusive end position.
        end: SourcePosition,
    },
    /// A capture claims to have seen fewer bytes than it retained.
    CaptureShrank {
        /// The number of bytes retained.
        retained: usize,
        /// The claimed total.
        total: u64,
    },
    /// A contract set in a task's scope names a function other than
    /// the task's target.
    ForeignContract {
        /// The task's target, rendered.
        target: String,
        /// The contract set's target, rendered.
        contract: String,
        /// The class whose contract set disagrees.
        class: TestClass,
    },
    /// A run summary holds two outcomes for one task identity.
    DuplicateTask {
        /// The repeated task identity, rendered.
        task: String,
    },
    /// A run summary holds a task planned under another mode.
    ForeignMode {
        /// The summary's mode.
        summary: Mode,
        /// The task's mode.
        task: Mode,
    },
    /// A task outcome's coverage claim disagrees with its mode or
    /// terminal meaning.
    CoverageClaim {
        /// The task whose claim disagrees.
        task: String,
        /// The precise mismatch.
        mismatch: CoverageClaimMismatch,
    },
    /// A task outcome's mutation evidence disagrees with its mode or
    /// terminal meaning.
    MutationEvidence {
        /// The task whose evidence disagrees.
        task: String,
        /// The precise mismatch.
        mismatch: MutationEvidenceMismatch,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::JobLimit { limit } => {
                write!(f, "job limit {limit} is outside 1 through {MAX_JOBS}")
            }
            Self::TooLong {
                domain,
                limit,
                length,
            } => write!(f, "{domain} is {length}, above the limit of {limit}"),
            Self::Empty { domain } => write!(f, "{domain} must not be empty"),
            Self::InvalidSourcePosition { line, column } => write!(
                f,
                "source position {line}:{column} is outside one through {}",
                u32::MAX
            ),
            Self::InvalidSourceLocation { start, end } => write!(
                f,
                "source location {start}-{end} must have its start before its end"
            ),
            Self::CaptureShrank { retained, total } => write!(
                f,
                "a capture retained {retained} bytes but claims a total of {total}"
            ),
            Self::ForeignContract {
                target,
                contract,
                class,
            } => write!(
                f,
                "the {class} contract set for {contract} cannot scope a task targeting {target}"
            ),
            Self::DuplicateTask { task } => {
                write!(f, "two outcomes claim the task {task}")
            }
            Self::ForeignMode { summary, task } => write!(
                f,
                "a {} task cannot appear in a {} run summary",
                task.name(),
                summary.name()
            ),
            Self::CoverageClaim { task, mismatch } => match mismatch {
                CoverageClaimMismatch::NonCoverageTask { mode } => write!(
                    f,
                    "the {} task {task} cannot carry a coverage claim",
                    mode.name()
                ),
                CoverageClaimMismatch::MissingFromPassed => {
                    write!(f, "the passing coverage task {task} has no coverage claim")
                }
                CoverageClaimMismatch::MissingFromUncoveredItems => write!(
                    f,
                    "the uncovered coverage task {task} has no coverage claim"
                ),
                CoverageClaimMismatch::UnexpectedForRefusal => write!(
                    f,
                    "the coverage task {task} carried a claim without a coverage verdict"
                ),
            },
            Self::MutationEvidence { task, mismatch } => match mismatch {
                MutationEvidenceMismatch::NonMutationTask { mode } => write!(
                    f,
                    "the {} task {task} cannot carry mutation evidence",
                    mode.name()
                ),
                MutationEvidenceMismatch::MissingFromVerdict => {
                    write!(f, "the mutation verdict for task {task} has no evidence")
                }
                MutationEvidenceMismatch::UnexpectedForRefusal => write!(
                    f,
                    "the mutation task {task} carried evidence without a mutation verdict"
                ),
            },
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// The maximum number of outer tasks in flight (IDEA Section 5.7).
///
/// The carrier already excludes zero, so the constructor only refuses
/// limits above the operational ceiling. A limit of one is serial
/// execution, which is a valid inhabitant rather than a special case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobLimit(NonZeroU16);

impl JobLimit {
    /// Builds one job limit from a validated non-zero count.
    ///
    /// # Errors
    ///
    /// Returns an error when the count is above [`MAX_JOBS`].
    #[inline]
    pub fn new(jobs: NonZeroUsize) -> Result<Self, Error> {
        let refused = Error::JobLimit { limit: jobs.get() };
        let narrowed = u16::try_from(jobs.get()).map_err(|_ignored| refused.clone())?;
        if narrowed > MAX_JOBS {
            return Err(refused);
        }
        NonZeroU16::new(narrowed).map(Self).ok_or(refused)
    }

    /// The limit value.
    #[inline]
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0.get()
    }

    /// Whether this limit makes execution serial.
    #[inline]
    #[must_use]
    pub const fn is_serial(self) -> bool {
        self.0.get() == 1
    }
}

impl fmt::Display for JobLimit {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The contract scope one task runs, which determines its mode.
///
/// Each variant holds exactly the class-tagged contract sets its mode
/// permits, so no combination outside IDEA Sections 5.4 through 5.6
/// can be spelled.
#[expect(
    clippy::exhaustive_enums,
    reason = "the mode-to-scope rules of IDEA Sections 5.4 through 5.6 are closed: adding a scope must break every match"
)]
#[expect(
    clippy::large_enum_variant,
    reason = "the default-mode variant holds both classes by design; boxing would add indirection without removing any state"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskScope {
    /// Default mode when only the unit class applies.
    TestUnit {
        /// The target's unit contracts.
        unit: ContractSet<Unit>,
    },
    /// Default mode when both classes apply and run together, because
    /// the task makes no coverage or mutation claim.
    TestUnitAndProperty {
        /// The target's unit contracts.
        unit: ContractSet<Unit>,
        /// The target's property contracts.
        property: ContractSet<Property>,
    },
    /// Coverage mode, unit class: no property test can supply
    /// incidental coverage.
    CoverageUnit {
        /// The target's unit contracts.
        unit: ContractSet<Unit>,
    },
    /// Coverage mode, property class: no unit test can supply
    /// incidental coverage.
    CoverageProperty {
        /// The target's property contracts.
        property: ContractSet<Property>,
    },
    /// Mutation mode, unit class: property kills cannot contribute.
    MutationUnit {
        /// The target's unit contracts.
        unit: ContractSet<Unit>,
    },
    /// Mutation mode, property class: unit kills cannot contribute.
    MutationProperty {
        /// The target's property contracts.
        property: ContractSet<Property>,
    },
}

impl TaskScope {
    /// The verification mode this scope belongs to.
    #[inline]
    #[must_use]
    pub const fn mode(&self) -> Mode {
        match *self {
            Self::TestUnit { .. } | Self::TestUnitAndProperty { .. } => Mode::Test,
            Self::CoverageUnit { .. } | Self::CoverageProperty { .. } => Mode::Coverage,
            Self::MutationUnit { .. } | Self::MutationProperty { .. } => Mode::Mutation,
        }
    }

    /// The discriminator that distinguishes this scope's task from
    /// the other tasks of one target.
    #[inline]
    #[must_use]
    pub const fn discriminator(&self) -> TaskDiscriminator {
        match *self {
            Self::TestUnit { .. } | Self::TestUnitAndProperty { .. } => TaskDiscriminator::Test,
            Self::CoverageUnit { .. } => TaskDiscriminator::CoverageUnit,
            Self::CoverageProperty { .. } => TaskDiscriminator::CoverageProperty,
            Self::MutationUnit { .. } => TaskDiscriminator::MutationUnit,
            Self::MutationProperty { .. } => TaskDiscriminator::MutationProperty,
        }
    }

    /// The target every contract set in this scope must name.
    fn contract_targets(&self) -> Vec<(TestClass, &FunctionKey)> {
        match self {
            Self::TestUnit { unit } => vec![(TestClass::Unit, unit.target())],
            Self::TestUnitAndProperty { unit, property } => vec![
                (TestClass::Unit, unit.target()),
                (TestClass::Property, property.target()),
            ],
            Self::CoverageUnit { unit } | Self::MutationUnit { unit } => {
                vec![(TestClass::Unit, unit.target())]
            }
            Self::CoverageProperty { property } | Self::MutationProperty { property } => {
                vec![(TestClass::Property, property.target())]
            }
        }
    }
}

/// What distinguishes the tasks of one target from each other.
///
/// Coverage mode's two tasks are separate discriminators rather than
/// one discriminator carrying a class, so the exactly-two rule of
/// IDEA Section 5.5 is a property of the identity type.
#[expect(
    clippy::exhaustive_enums,
    reason = "the discriminator set follows the scope set: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TaskDiscriminator {
    /// The single default-mode task.
    Test,
    /// The unit-class coverage task.
    CoverageUnit,
    /// The property-class coverage task.
    CoverageProperty,
    /// The unit-class mutation task.
    MutationUnit,
    /// The property-class mutation task.
    MutationProperty,
}

impl TaskDiscriminator {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::CoverageUnit => "coverage-unit",
            Self::CoverageProperty => "coverage-property",
            Self::MutationUnit => "mutation-unit",
            Self::MutationProperty => "mutation-property",
        }
    }
}

/// One task's stable identity (ARCHITECTURE Section 4.4).
///
/// The identity is the target's structured key plus the scope's
/// discriminator and nothing else. Selector spelling, inventory
/// order, file spans, and timing are all absent, so equivalent
/// invocations produce equal identities without any canonicalization
/// step that could be forgotten.
#[expect(
    clippy::exhaustive_structs,
    reason = "a task identity is exactly its target and discriminator: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId {
    /// The target function's canonical identity.
    pub target: FunctionKey,
    /// What distinguishes this task from the target's other tasks.
    pub discriminator: TaskDiscriminator,
}

impl fmt::Display for TaskId {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            target,
            discriminator,
        } = self;
        write!(f, "{}#{}", target.qualified(), discriminator.name())
    }
}

/// One fully validated execution request (ARCHITECTURE Section 4.4).
///
/// Nothing about a task remains to be discovered: the target is
/// already proven active, the contract sets are already non-empty and
/// prefix-checked, and the identity is derived at construction so it
/// cannot disagree with the target or the scope it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    /// The task's stable identity.
    id: TaskId,
    /// The target function.
    target: TargetFunction,
    /// The contract scope, which determines the mode.
    scope: TaskScope,
}

impl Task {
    /// Builds one fully validated execution request.
    ///
    /// # Errors
    ///
    /// Returns an error when a contract set in the scope names a
    /// function other than the target.
    #[inline]
    pub fn new(target: TargetFunction, scope: TaskScope) -> Result<Self, Error> {
        for (class, contract) in scope.contract_targets() {
            if contract != target.key() {
                return Err(Error::ForeignContract {
                    target: target.key().qualified(),
                    contract: contract.qualified(),
                    class,
                });
            }
        }
        let id = TaskId {
            target: target.key().clone(),
            discriminator: scope.discriminator(),
        };
        Ok(Self { id, target, scope })
    }

    /// The task's stable identity.
    #[inline]
    #[must_use]
    pub const fn id(&self) -> &TaskId {
        &self.id
    }

    /// The target function.
    #[inline]
    #[must_use]
    pub const fn target(&self) -> &TargetFunction {
        &self.target
    }

    /// The contract scope.
    #[inline]
    #[must_use]
    pub const fn scope(&self) -> &TaskScope {
        &self.scope
    }

    /// The verification mode this task belongs to.
    #[inline]
    #[must_use]
    pub const fn mode(&self) -> Mode {
        self.scope.mode()
    }
}

/// One bounded capture of a child stream (IDEA Section 7).
///
/// The retained bytes and the total the child produced are one fact
/// each; truncation is derived from their difference rather than
/// stored, so a capture that claims to be complete while retaining
/// less than it saw cannot exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    /// The retained prefix of the stream.
    retained: String,
    /// The total number of bytes the child produced.
    total_bytes: u64,
}

impl Capture {
    /// Records one bounded capture.
    ///
    /// # Errors
    ///
    /// Returns an error when the retained text is longer than
    /// [`MAX_CAPTURE_BYTES`] or the claimed total is below what was
    /// retained.
    #[inline]
    pub fn new(retained: &str, total_bytes: u64) -> Result<Self, Error> {
        Self::with_limit(retained, total_bytes, MAX_CAPTURE_BYTES)
    }

    /// Records one bounded structured-document capture.
    ///
    /// # Errors
    ///
    /// Returns an error when the retained text is longer than
    /// [`MAX_STRUCTURED_CAPTURE_BYTES`] or the claimed total is below
    /// what was retained.
    #[inline]
    pub fn structured(retained: &str, total_bytes: u64) -> Result<Self, Error> {
        Self::with_limit(retained, total_bytes, MAX_STRUCTURED_CAPTURE_BYTES)
    }

    /// Records one capture under the named process-owned bound.
    fn with_limit(retained: &str, total_bytes: u64, limit: usize) -> Result<Self, Error> {
        if retained.len() > limit {
            return Err(Error::TooLong {
                domain: "capture length",
                limit,
                length: retained.len(),
            });
        }
        if u64::try_from(retained.len()).is_ok_and(|length| length > total_bytes) {
            return Err(Error::CaptureShrank {
                retained: retained.len(),
                total: total_bytes,
            });
        }
        Ok(Self {
            retained: retained.to_owned(),
            total_bytes,
        })
    }

    /// The capture of a stream that produced nothing.
    ///
    /// An empty capture is always valid, so this constructor is
    /// infallible: it is the one shape the checked constructor could
    /// never reject.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            retained: String::new(),
            total_bytes: 0,
        }
    }

    /// The retained prefix of the stream.
    #[inline]
    #[must_use]
    pub fn retained(&self) -> &str {
        &self.retained
    }

    /// The total number of bytes the child produced.
    #[inline]
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Whether the capture dropped bytes the child produced.
    #[inline]
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        u64::try_from(self.retained.len()).is_ok_and(|length| length < self.total_bytes)
    }
}

/// A coverage verdict's exact source-level claim.
///
/// The owning task supplies the exact function, file, owned source
/// span, and test class. This carrier records only that LLVM's
/// generated functions were unioned over that boundary; it exposes no
/// per-generated-function or per-monomorphization claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverageClaim {
    /// The non-zero number of generated functions in the union.
    generated_function_count: NonZeroUsize,
}

impl CoverageClaim {
    /// Records one source-level union proven by coverage judgment.
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "coverage judgment is the sole source-level claim producer"
        )
    )]
    #[inline]
    #[must_use]
    pub(crate) const fn source_level_union(generated_function_count: NonZeroUsize) -> Self {
        Self {
            generated_function_count,
        }
    }

    /// The stable claim kind used in evidence.
    #[inline]
    #[must_use]
    pub const fn kind(self) -> &'static str {
        "source-level-union"
    }

    /// The exact task-owned boundary used in evidence.
    #[inline]
    #[must_use]
    pub const fn boundary(self) -> &'static str {
        "task-target-owned-source-span"
    }

    /// The number of generated functions unioned into the claim.
    #[inline]
    #[must_use]
    pub const fn generated_function_count(self) -> NonZeroUsize {
        self.generated_function_count
    }
}

/// One bounded structured child result (ARCHITECTURE Section 4.4).
///
/// The observation carries no exit status: a child that exited
/// unsuccessfully is recorded by the terminal state's typed failure,
/// so a passing task cannot carry a failing exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// The exact external command that produced this observation, when the
    /// process boundary retained it.
    command: Option<Box<ExternalCommand>>,
    /// The bounded capture of the child's standard output.
    stdout: Capture,
    /// The bounded capture of the child's standard error.
    stderr: Capture,
    /// The derived claim, hidden so crate coverage-judgment policy
    /// controls durable evidence attachment.
    coverage_claim: Option<CoverageClaim>,
    /// Accounted non-gating mutation outcomes, hidden so crate
    /// mutation policy controls durable evidence attachment.
    mutation_evidence: Option<Box<MutationEvidence>>,
}

impl Observation {
    /// Records bounded captures without a coverage verdict.
    #[inline]
    #[must_use]
    pub const fn captured(stdout: Capture, stderr: Capture) -> Self {
        Self {
            command: None,
            stdout,
            stderr,
            coverage_claim: None,
            mutation_evidence: None,
        }
    }

    /// The observation of a task whose child never produced output,
    /// which is what a failure before execution records.
    #[inline]
    #[must_use]
    pub const fn blank() -> Self {
        Self::captured(Capture::empty(), Capture::empty())
    }

    /// Attaches the exact external command admitted at the process boundary.
    #[inline]
    #[must_use]
    pub(crate) fn with_command(mut self, command: ExternalCommand) -> Self {
        self.command = Some(Box::new(command));
        self
    }

    /// The exact external command that produced this observation, when one
    /// reached the process boundary.
    #[inline]
    #[must_use]
    pub fn command(&self) -> Option<&ExternalCommand> {
        self.command.as_deref()
    }

    /// The bounded capture of the child's standard output.
    #[inline]
    #[must_use]
    pub const fn stdout(&self) -> &Capture {
        &self.stdout
    }

    /// The bounded capture of the child's standard error.
    #[inline]
    #[must_use]
    pub const fn stderr(&self) -> &Capture {
        &self.stderr
    }

    /// Attaches a source-level claim accepted by coverage judgment.
    #[inline]
    #[must_use]
    pub(crate) const fn with_coverage_claim(mut self, claim: CoverageClaim) -> Self {
        self.coverage_claim = Some(claim);
        self
    }

    /// The source-level coverage claim, when this child produced one.
    #[inline]
    #[must_use]
    pub const fn coverage_claim(&self) -> Option<&CoverageClaim> {
        self.coverage_claim.as_ref()
    }

    /// Attaches the accounted non-gating outcomes accepted by mutation
    /// judgment.
    #[inline]
    #[must_use]
    pub(crate) fn with_mutation_evidence(mut self, evidence: MutationEvidence) -> Self {
        self.mutation_evidence = Some(Box::new(evidence));
        self
    }

    /// The accounted non-gating mutation outcomes, when judgment reached a
    /// verdict.
    #[inline]
    #[must_use]
    pub fn mutation_evidence(&self) -> Option<&MutationEvidence> {
        self.mutation_evidence.as_deref()
    }
}

/// One exact external command admitted for a task observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCommand {
    /// The executable name or path passed to the process boundary.
    program: String,
    /// The exact ordered argument vector, without lossy shell re-parsing.
    arguments: Vec<String>,
}

impl ExternalCommand {
    /// Retains one already-admitted executable and argument vector.
    #[inline]
    #[must_use]
    pub const fn new(program: String, arguments: Vec<String>) -> Self {
        Self { program, arguments }
    }

    /// The admitted executable name or path.
    #[inline]
    #[must_use]
    pub fn program(&self) -> &str {
        &self.program
    }

    /// The exact ordered argument vector.
    #[inline]
    #[must_use]
    pub fn arguments(&self) -> &[String] {
        &self.arguments
    }
}

/// One child exit that is not success.
///
/// Both carriers exclude zero, so a "failed" exit that actually
/// succeeded is unrepresentable.
#[expect(
    clippy::exhaustive_enums,
    reason = "a child either exits with a code or dies on a signal: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FailedExit {
    /// The child exited with a non-zero status code.
    Code {
        /// The status code.
        code: NonZeroU8,
    },
    /// The child died on a signal.
    Signal {
        /// The signal number.
        signal: NonZeroU8,
    },
}

impl fmt::Display for FailedExit {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Code { code } => write!(f, "exit code {code}"),
            Self::Signal { signal } => write!(f, "signal {signal}"),
        }
    }
}

/// One bounded diagnostic rendering kept as failure evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic(String);

impl Diagnostic {
    /// Records one diagnostic.
    ///
    /// # Errors
    ///
    /// Returns an error when the rendering is empty or longer than
    /// [`MAX_DIAGNOSTIC_BYTES`].
    #[inline]
    pub fn new(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Err(Error::Empty {
                domain: "diagnostic",
            });
        }
        if text.len() > MAX_DIAGNOSTIC_BYTES {
            return Err(Error::TooLong {
                domain: "diagnostic length",
                limit: MAX_DIAGNOSTIC_BYTES,
                length: text.len(),
            });
        }
        Ok(Self(text.to_owned()))
    }

    /// Records a non-empty bounded prefix of one diagnostic.
    ///
    /// An empty rendering is replaced with a stable explanation. An
    /// oversized rendering is cut at a UTF-8 character boundary, so
    /// a runner failure can always enter bounded terminal evidence.
    #[inline]
    #[must_use]
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "retained is bounded below MAX_DIAGNOSTIC_BYTES and one UTF-8 character adds at most four bytes"
    )]
    pub fn bounded(text: &str) -> Self {
        let content = if text.is_empty() {
            "the runner returned no diagnostic"
        } else {
            text
        };
        let mut retained = String::with_capacity(content.len().min(MAX_DIAGNOSTIC_BYTES));
        for character in content.chars() {
            let length = retained.len() + character.len_utf8();
            if length > MAX_DIAGNOSTIC_BYTES {
                break;
            }
            retained.push(character);
        }
        Self(retained)
    }

    /// The diagnostic text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Diagnostic {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One exact one-based position in a source file.
///
/// LLVM coverage positions are one-based. The two non-zero carriers
/// make line zero and column zero unrepresentable, while `u32`
/// bounds each coordinate explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourcePosition {
    /// The one-based line.
    line: NonZeroU32,
    /// The one-based column.
    column: NonZeroU32,
}

impl SourcePosition {
    /// Builds the first position on an already validated source line.
    #[inline]
    #[must_use]
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the coverage line walker needs an infallible constructor for its validated bounds"
        )
    )]
    pub(crate) const fn line_start(line: NonZeroU32) -> Self {
        Self {
            line,
            column: NonZeroU32::MIN,
        }
    }

    /// Builds one source position.
    ///
    /// # Errors
    ///
    /// Returns an error when either coordinate is zero or greater
    /// than `u32::MAX`.
    #[inline]
    pub fn new(line: u64, column: u64) -> Result<Self, Error> {
        let refused = Error::InvalidSourcePosition { line, column };
        let Ok(line_u32) = u32::try_from(line) else {
            return Err(refused);
        };
        let Ok(column_u32) = u32::try_from(column) else {
            return Err(refused);
        };
        let Some(line_nonzero) = NonZeroU32::new(line_u32) else {
            return Err(refused);
        };
        let Some(column_nonzero) = NonZeroU32::new(column_u32) else {
            return Err(refused);
        };
        Ok(Self {
            line: line_nonzero,
            column: column_nonzero,
        })
    }

    /// The one-based line.
    #[inline]
    #[must_use]
    pub const fn line(self) -> NonZeroU32 {
        self.line
    }

    /// The one-based column.
    #[inline]
    #[must_use]
    pub const fn column(self) -> NonZeroU32 {
        self.column
    }
}

impl fmt::Display for SourcePosition {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

/// One exact non-empty half-open source location.
///
/// The target file remains on [`Task`] through its [`TaskId`]; a
/// coverage item carries only the location inside that target so the
/// identity cannot disagree with a duplicated file or function name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceLocation {
    /// The first included position.
    start: SourcePosition,
    /// The first excluded position.
    end: SourcePosition,
}

impl SourceLocation {
    /// Builds one non-empty half-open location.
    ///
    /// # Errors
    ///
    /// Returns an error when the start does not precede the end.
    #[inline]
    pub fn new(start: SourcePosition, end: SourcePosition) -> Result<Self, Error> {
        if start >= end {
            return Err(Error::InvalidSourceLocation { start, end });
        }
        Ok(Self { start, end })
    }

    /// Clips this location to the requested half-open bounds.
    #[inline]
    #[must_use]
    pub(crate) fn clipped(self, start: SourcePosition, end: SourcePosition) -> Option<Self> {
        let clipped_start = if self.start > start {
            self.start
        } else {
            start
        };
        let clipped_end = if self.end < end { self.end } else { end };
        if clipped_start >= clipped_end {
            None
        } else {
            Some(Self {
                start: clipped_start,
                end: clipped_end,
            })
        }
    }

    /// Returns the smallest location containing both valid locations.
    #[inline]
    #[must_use]
    pub(crate) fn spanning(self, other: Self) -> Self {
        let start = if self.start < other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end > other.end {
            self.end
        } else {
            other.end
        };
        Self { start, end }
    }

    /// The first included position.
    #[inline]
    #[must_use]
    pub const fn start(self) -> SourcePosition {
        self.start
    }

    /// The first excluded position.
    #[inline]
    #[must_use]
    pub const fn end(self) -> SourcePosition {
        self.end
    }
}

impl fmt::Display for SourceLocation {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.start, self.end)
    }
}

/// One side of a branch condition.
#[expect(
    clippy::exhaustive_enums,
    reason = "a branch has exactly a taken and a not-taken side: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BranchSide {
    /// The condition evaluated true and the branch was taken.
    Taken,
    /// The condition evaluated false and the branch was not taken.
    NotTaken,
}

impl BranchSide {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    const fn name(self) -> &'static str {
        match self {
            Self::Taken => "taken",
            Self::NotTaken => "not-taken",
        }
    }
}

impl fmt::Display for BranchSide {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One coverage dimension a verdict enforces (IDEA Section 5.5).
///
/// Only the branch variant carries a side, so a function, line, or
/// region finding paired with a branch side is unrepresentable.
#[expect(
    clippy::exhaustive_enums,
    reason = "the enforced dimensions are closed by IDEA Section 5.5: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CoverageDimension {
    /// A source function that never executed.
    Function,
    /// A source line no executed region covers.
    Line,
    /// A source region that never executed.
    Region,
    /// One side of a branch condition that never executed.
    Branch {
        /// The uncovered side.
        side: BranchSide,
    },
}

impl fmt::Display for CoverageDimension {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Function => f.write_str("function"),
            Self::Line => f.write_str("line"),
            Self::Region => f.write_str("region"),
            Self::Branch { side } => write!(f, "branch {side}"),
        }
    }
}

/// One exact source item that did not execute.
///
/// Being an inhabitant of this type is the zero-execution claim. No
/// numeric count is stored because every non-zero count would be an
/// invalid state for an uncovered item. Target identity and test
/// class remain on the owning [`Task`] and [`TaskId`].
#[expect(
    clippy::exhaustive_structs,
    reason = "an uncovered item is exactly its dimension and source location: adding one must break every constructor"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UncoveredItem {
    /// The dimension the finding belongs to.
    pub dimension: CoverageDimension,
    /// The exact source location that did not execute.
    pub location: SourceLocation,
}

impl fmt::Display for UncoveredItem {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} uncovered {} count=0", self.location, self.dimension)
    }
}

/// A constructively non-empty collection of uncovered items.
///
/// A required head plus a possibly-empty tail has no empty
/// inhabitant, so [`TaskFailure::UncoveredItems`] cannot claim a
/// coverage failure without identifying at least one exact finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncoveredItems {
    /// The required first item.
    first: UncoveredItem,
    /// Any remaining items.
    rest: Vec<UncoveredItem>,
}

impl UncoveredItems {
    /// Builds one non-empty collection from a required first item and
    /// any remaining items.
    #[inline]
    #[must_use]
    pub const fn new(first: UncoveredItem, rest: Vec<UncoveredItem>) -> Self {
        Self { first, rest }
    }

    /// Every item, beginning with the required first item.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &UncoveredItem> {
        once(&self.first).chain(&self.rest)
    }
}

/// Why one exact planned mutant fails its test class.
#[expect(
    clippy::exhaustive_enums,
    reason = "the ratified policy closes the three gating mutation states"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MutationFailureKind {
    /// The selected contracts did not catch the mutant.
    Surviving,
    /// The explicit per-mutant budget expired.
    TimedOut,
    /// The structurally valid report omitted the planned mutant.
    Unaccounted,
}

impl MutationFailureKind {
    /// The stable evidence name for this failure kind.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Surviving => "surviving",
            Self::TimedOut => "timed-out",
            Self::Unaccounted => "unaccounted",
        }
    }
}

/// One exact planned mutant and its gating state.
#[expect(
    clippy::exhaustive_structs,
    reason = "a finding is exactly one structured candidate and one closed kind"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationFailure {
    /// The complete structured candidate identity.
    pub candidate: MutationCandidate,
    /// Why this candidate fails the class.
    pub kind: MutationFailureKind,
}

/// A constructively non-empty collection of mutation failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationFailures {
    /// The required first exact finding.
    first: MutationFailure,
    /// Any remaining surviving, timed-out, or unaccounted findings.
    rest: Vec<MutationFailure>,
}

/// Accounted mutation outcomes that do not fail their exact class.
///
/// Gating outcomes remain in [`MutationFailures`]. Keeping the two
/// non-gating sets here means unviable candidates cannot disappear when an
/// adapter projects its class judgment into task evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationEvidence {
    /// Candidates caught by this class's isolated tests.
    caught: Vec<MutationCandidate>,
    /// Non-gating candidates that cargo-mutants could not build.
    unviable: Vec<MutationCandidate>,
}

impl MutationEvidence {
    /// Records every caught and unviable candidate for one class.
    #[inline]
    #[must_use]
    pub const fn new(caught: Vec<MutationCandidate>, unviable: Vec<MutationCandidate>) -> Self {
        Self { caught, unviable }
    }

    /// Candidates caught by this class's isolated tests.
    #[inline]
    #[must_use]
    pub fn caught(&self) -> &[MutationCandidate] {
        &self.caught
    }

    /// Non-gating candidates that cargo-mutants could not build.
    #[inline]
    #[must_use]
    pub fn unviable(&self) -> &[MutationCandidate] {
        &self.unviable
    }
}

impl MutationFailures {
    /// Builds one non-empty collection from a required finding.
    #[inline]
    #[must_use]
    pub const fn new(first: MutationFailure, rest: Vec<MutationFailure>) -> Self {
        Self { first, rest }
    }

    /// Every exact finding, beginning with the required first item.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &MutationFailure> {
        once(&self.first).chain(&self.rest)
    }
}

/// Why one task failed (IDEA Sections 5.4 through 5.6).
///
/// Every counted reason carries a non-zero count, and coverage holds
/// a constructively non-empty collection, so a failure that proves
/// nothing cannot be spelled.
#[expect(
    clippy::exhaustive_enums,
    reason = "the per-task failure set is closed by IDEA Sections 5.4 through 5.6: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskFailure {
    /// The child exited unsuccessfully.
    ChildExit {
        /// The child's unsuccessful exit.
        exit: FailedExit,
    },
    /// The task selected no tests, so it proved nothing.
    ZeroTestsSelected,
    /// Required tests were skipped rather than run.
    SkippedRequiredTests {
        /// The number of skipped tests.
        count: NonZeroU32,
    },
    /// The runner refused before producing an observation.
    RunnerFailure {
        /// The broad class retained from the refusing boundary.
        class: FailureClass,
        /// The runner's rendered reason.
        detail: Diagnostic,
    },
    /// Coverage items in the target's span were left uncovered.
    UncoveredItems {
        /// Every exact item that did not execute.
        findings: UncoveredItems,
    },
    /// Exact planned mutants violated the class policy.
    MutationFailures {
        /// Every surviving, timed-out, or unaccounted candidate.
        findings: Box<MutationFailures>,
    },
}

impl TaskFailure {
    /// The broad class this failure belongs to.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> FailureClass {
        match *self {
            Self::RunnerFailure { class, .. } => class,
            Self::ChildExit { .. }
            | Self::ZeroTestsSelected
            | Self::SkippedRequiredTests { .. }
            | Self::UncoveredItems { .. }
            | Self::MutationFailures { .. } => FailureClass::Verification,
        }
    }

    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match *self {
            Self::ChildExit { .. } => "child-exit",
            Self::ZeroTestsSelected => "zero-tests-selected",
            Self::SkippedRequiredTests { .. } => "skipped-required-tests",
            Self::RunnerFailure { .. } => "runner-failure",
            Self::UncoveredItems { .. } => "uncovered-items",
            Self::MutationFailures { .. } => "mutation-failures",
        }
    }
}

/// Why one task never reached an observation (IDEA Section 5.7).
#[expect(
    clippy::exhaustive_enums,
    reason = "fail-fast distinguishes cancelled from unstarted work: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Withheld {
    /// The task was in flight and was cancelled after the first
    /// decisive failure.
    Cancelled,
    /// The task was never admitted after the first decisive failure.
    Unstarted,
}

impl Withheld {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Unstarted => "unstarted",
        }
    }
}

/// Why an exactly selected mutation task required no mutation execution.
#[expect(
    clippy::exhaustive_enums,
    reason = "the applicability reason set is closed by the pinned mutation adapter contract"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MutationApplicability {
    /// The complete attributed cargo-mutants listing generated no candidate.
    NoGeneratedMutants,
}

/// One task's terminal state (ARCHITECTURE Section 4.4).
#[expect(
    clippy::exhaustive_enums,
    reason = "the terminal state set is closed by ARCHITECTURE Section 4.4: adding one must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalState {
    /// Every selected test passed.
    Passed {
        /// The bounded child result.
        observation: Observation,
    },
    /// The task failed for a typed reason.
    Failed {
        /// The bounded child result.
        observation: Observation,
        /// Why the task failed.
        failure: TaskFailure,
    },
    /// The task reached no child observation because its runner refused.
    Refused {
        /// The broad refusal class.
        class: FailureClass,
        /// The bounded refusal diagnostic.
        detail: Diagnostic,
    },
    /// Exact mutation projection proved that no mutation execution applies.
    NotApplicable {
        /// Why the selected task required no mutation child.
        reason: MutationApplicability,
    },
    /// The task reached no observation because fail-fast stopped it.
    Withheld {
        /// Whether the task was cancelled or never started.
        reason: Withheld,
    },
}

impl TerminalState {
    /// Whether this state satisfies the task's requirement.
    #[inline]
    #[must_use]
    pub const fn is_passed(&self) -> bool {
        matches!(*self, Self::Passed { .. })
    }

    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn state_name(&self) -> &'static str {
        match *self {
            Self::Passed { .. } => "passed",
            Self::Failed { .. } => "failed",
            Self::Refused { .. } => "refused",
            Self::NotApplicable { .. } => "not_applicable",
            Self::Withheld { reason } => reason.name(),
        }
    }

    /// The coverage claim carried by an observed terminal state.
    #[inline]
    #[must_use]
    pub const fn terminal_coverage_claim(&self) -> Option<&CoverageClaim> {
        match self {
            Self::Passed { observation } | Self::Failed { observation, .. } => {
                observation.coverage_claim()
            }
            Self::Refused { .. } | Self::NotApplicable { .. } | Self::Withheld { .. } => None,
        }
    }

    /// The non-gating mutation evidence carried by an observed terminal
    /// state.
    #[inline]
    #[must_use]
    pub fn terminal_mutation_evidence(&self) -> Option<&MutationEvidence> {
        match self {
            Self::Passed { observation } | Self::Failed { observation, .. } => {
                observation.mutation_evidence()
            }
            Self::Refused { .. } | Self::NotApplicable { .. } | Self::Withheld { .. } => None,
        }
    }
}

/// One task's state before it terminates.
#[expect(
    clippy::exhaustive_enums,
    reason = "a task is planned or running before it terminates: a third case must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PendingState {
    /// The task is planned but not admitted.
    Planned,
    /// The task is admitted and in flight.
    Running,
}

impl PendingState {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Running => "running",
        }
    }
}

/// One task's state (ARCHITECTURE Section 4.4).
///
/// Terminal states are their own type, so a run summary can accept
/// them and nothing else.
#[expect(
    clippy::exhaustive_enums,
    reason = "a task is either pending or terminal: a third case must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    /// The task has not terminated.
    Pending(PendingState),
    /// The task has terminated.
    Terminal(TerminalState),
}

impl TaskState {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn task_state_name(&self) -> &'static str {
        match self {
            Self::Pending(pending) => pending.name(),
            Self::Terminal(terminal) => terminal.state_name(),
        }
    }
}

/// One planned task together with the state it reached.
#[expect(
    clippy::exhaustive_structs,
    reason = "an outcome is exactly a task and its terminal state: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOutcome {
    /// The planned task.
    pub task: Task,
    /// The state the task reached.
    pub state: TerminalState,
}

/// The aggregate verdict of one invocation (ARCHITECTURE
/// Section 4.4).
#[expect(
    clippy::exhaustive_enums,
    reason = "the aggregate verdicts are closed by IDEA Sections 5.4 and 5.8: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AggregateVerdict {
    /// No production function was targeted, so no function
    /// verification was performed (IDEA Section 5.4).
    EmptySelection,
    /// Every selected mutation task proved that no mutant was generated.
    NotApplicable,
    /// Every planned task passed.
    Passed,
    /// At least one planned task did not pass.
    Failed,
}

impl AggregateVerdict {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn verdict_name(self) -> &'static str {
        match self {
            Self::EmptySelection => "empty_selection",
            Self::NotApplicable => "not_applicable",
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }
}

/// The canonical record of one invocation (ARCHITECTURE
/// Section 4.4).
///
/// The plan and the observations are one keyed collection rather than
/// two, so every planned task has exactly one terminal state by
/// construction: there is no way to record an outcome for a task that
/// was not planned, and no way to plan a task without recording its
/// outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    /// The repository state the invocation read and verified.
    snapshot: RepositorySnapshot,
    /// The verification mode every task belongs to.
    mode: Mode,
    /// Every planned task and its terminal state, in canonical order.
    outcomes: BTreeMap<TaskId, TaskOutcome>,
}

impl RunSummary {
    /// Records one invocation.
    ///
    /// # Errors
    ///
    /// Returns an error when two outcomes claim one task identity, a
    /// task was planned under another mode, or a coverage claim or mutation
    /// evidence disagrees with its task or terminal meaning.
    #[inline]
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive constructor keeps the closed mode and evidence invariants together"
    )]
    pub fn from_outcomes(
        snapshot: RepositorySnapshot,
        mode: Mode,
        outcomes: Vec<TaskOutcome>,
    ) -> Result<Self, Error> {
        let mut keyed: BTreeMap<TaskId, TaskOutcome> = BTreeMap::new();
        for outcome in outcomes {
            if outcome.task.mode() != mode {
                return Err(Error::ForeignMode {
                    summary: mode,
                    task: outcome.task.mode(),
                });
            }
            let key = outcome.task.id().clone();
            if matches!(outcome.state, TerminalState::NotApplicable { .. })
                && outcome.task.mode() != Mode::Mutation
            {
                return Err(Error::ForeignMode {
                    summary: outcome.task.mode(),
                    task: Mode::Mutation,
                });
            }
            let claim_mismatch = if outcome.task.mode() == Mode::Coverage {
                match &outcome.state {
                    TerminalState::Passed { observation } => observation
                        .coverage_claim()
                        .is_none()
                        .then_some(CoverageClaimMismatch::MissingFromPassed),
                    TerminalState::Failed {
                        observation,
                        failure: TaskFailure::UncoveredItems { .. },
                    } => observation
                        .coverage_claim()
                        .is_none()
                        .then_some(CoverageClaimMismatch::MissingFromUncoveredItems),
                    TerminalState::Failed { observation, .. } => observation
                        .coverage_claim()
                        .map(|_claim| CoverageClaimMismatch::UnexpectedForRefusal),
                    TerminalState::Refused { .. }
                    | TerminalState::NotApplicable { .. }
                    | TerminalState::Withheld { .. } => None,
                }
            } else {
                outcome.state.terminal_coverage_claim().map(|_claim| {
                    CoverageClaimMismatch::NonCoverageTask {
                        mode: outcome.task.mode(),
                    }
                })
            };
            if let Some(found) = claim_mismatch {
                return Err(Error::CoverageClaim {
                    task: key.to_string(),
                    mismatch: found,
                });
            }
            let evidence_mismatch = if outcome.task.mode() == Mode::Mutation {
                match &outcome.state {
                    TerminalState::Passed { observation } => {
                        match observation.mutation_evidence() {
                            None => Some(MutationEvidenceMismatch::MissingFromVerdict),
                            Some(evidence)
                                if evidence.caught().is_empty()
                                    && evidence.unviable().is_empty() =>
                            {
                                Some(MutationEvidenceMismatch::MissingFromVerdict)
                            }
                            Some(_evidence) => None,
                        }
                    }
                    TerminalState::Failed {
                        observation,
                        failure: TaskFailure::MutationFailures { .. },
                    } => observation
                        .mutation_evidence()
                        .is_none()
                        .then_some(MutationEvidenceMismatch::MissingFromVerdict),
                    TerminalState::Failed { observation, .. } => observation
                        .mutation_evidence()
                        .map(|_evidence| MutationEvidenceMismatch::UnexpectedForRefusal),
                    TerminalState::Refused { .. }
                    | TerminalState::NotApplicable { .. }
                    | TerminalState::Withheld { .. } => None,
                }
            } else {
                outcome.state.terminal_mutation_evidence().map(|_evidence| {
                    MutationEvidenceMismatch::NonMutationTask {
                        mode: outcome.task.mode(),
                    }
                })
            };
            if let Some(found) = evidence_mismatch {
                return Err(Error::MutationEvidence {
                    task: key.to_string(),
                    mismatch: found,
                });
            }
            if keyed.insert(key.clone(), outcome).is_some() {
                return Err(Error::DuplicateTask {
                    task: key.to_string(),
                });
            }
        }
        Ok(Self {
            snapshot,
            mode,
            outcomes: keyed,
        })
    }

    /// The repository state the invocation read and verified.
    #[inline]
    #[must_use]
    pub const fn snapshot(&self) -> &RepositorySnapshot {
        &self.snapshot
    }

    /// The verification mode every task belongs to.
    #[inline]
    #[must_use]
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// Every planned task and its terminal state, in canonical order.
    #[inline]
    pub fn outcomes(&self) -> impl Iterator<Item = &TaskOutcome> {
        self.outcomes.values()
    }

    /// The number of planned tasks.
    #[inline]
    #[must_use]
    pub fn count(&self) -> usize {
        self.outcomes.len()
    }

    /// The class of the first actual failure in canonical plan order.
    ///
    /// Withheld tasks produced no observation and therefore carry no
    /// class. A caller that finds no actual failure can fall back to
    /// the aggregate verdict's compatibility class.
    #[inline]
    #[must_use]
    pub fn first_failure_class(&self) -> Option<FailureClass> {
        self.outcomes
            .values()
            .find_map(|outcome| match &outcome.state {
                TerminalState::Failed { failure, .. } => Some(failure.class()),
                TerminalState::Refused { class, .. } => Some(*class),
                TerminalState::Passed { .. }
                | TerminalState::NotApplicable { .. }
                | TerminalState::Withheld { .. } => None,
            })
    }

    /// The aggregate verdict, computed from the terminal states.
    ///
    /// The verdict is derived rather than stored, so the summary
    /// cannot disagree with itself and the summary alone determines
    /// the verdict, as IDEA Section 5.8 requires.
    #[inline]
    #[must_use]
    pub fn verdict(&self) -> AggregateVerdict {
        if self.outcomes.is_empty() {
            return AggregateVerdict::EmptySelection;
        }
        if self
            .outcomes
            .values()
            .all(|outcome| matches!(outcome.state, TerminalState::NotApplicable { .. }))
        {
            return AggregateVerdict::NotApplicable;
        }
        if self.outcomes.values().all(|outcome| {
            matches!(
                outcome.state,
                TerminalState::Passed { .. } | TerminalState::NotApplicable { .. }
            )
        }) {
            AggregateVerdict::Passed
        } else {
            AggregateVerdict::Failed
        }
    }
}

/// Task and terminal-state tests grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::single_call_fn,
    reason = "each fixture helper names one plan component so the group bodies read as their contract"
)]
mod tests {
    use crate::model::contract::{
        BinaryKind, ClassTag, ContractPrefix, ContractSet, Property, RunnerBinaryId, TestBinaryId,
        TestId, TestName, Unit,
    };
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier, ModulePath,
        Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::mutation::MutationCandidate;
    use crate::model::repository::{
        AbsolutePath, BuildConfiguration, FeatureSelection, ObjectId, Profile, RepositoryPath,
        RepositorySnapshot, Subdirectory, TargetTriple, ToolName, ToolVersions, Version,
        fixture_cargo_execution_inputs,
    };
    use crate::model::task::{
        Capture, CoverageClaim, Observation, SourceLocation, SourcePosition, Task, TaskScope,
        TerminalState,
    };
    use core::num::NonZeroUsize;
    use std::collections::BTreeSet;

    mod withheld {
        /// The `Withheld::name` contract.
        mod name {
            use crate::model::task::Withheld;

            #[test]
            fn names_every_withholding_reason() {
                assert_eq!(
                    [Withheld::Cancelled, Withheld::Unstarted].map(Withheld::name),
                    ["cancelled", "unstarted"]
                );
            }
        }
    }

    mod uncovered_items {
        /// The `UncoveredItems::new` contract.
        mod new {
            use crate::model::task::{
                CoverageDimension, SourceLocation, SourcePosition, UncoveredItem, UncoveredItems,
            };

            /// One uncovered line fixture.
            fn item(line: u64) -> UncoveredItem {
                let start = SourcePosition::new(line, 1).expect("the fixture start must build");
                let end = SourcePosition::new(line, 2).expect("the fixture end must build");
                UncoveredItem {
                    dimension: CoverageDimension::Line,
                    location: SourceLocation::new(start, end)
                        .expect("the fixture location must build"),
                }
            }

            #[test]
            fn retains_the_required_first_item_and_every_remaining_item() {
                let first = item(7);
                let rest = vec![item(8), item(9)];

                let findings = UncoveredItems::new(first, rest.clone());

                assert_eq!(
                    (
                        findings.iter().count(),
                        findings.iter().copied().collect::<Vec<_>>()
                    ),
                    (3, [vec![first], rest].concat()),
                    "the collection must retain every exact finding"
                );
            }
        }

        mod iter {
            use crate::model::task::{
                CoverageDimension, SourceLocation, SourcePosition, UncoveredItem, UncoveredItems,
            };

            fn item(line: u32, dimension: CoverageDimension) -> UncoveredItem {
                UncoveredItem {
                    dimension,
                    location: SourceLocation::new(
                        SourcePosition::new(u64::from(line), 1).expect("the start builds"),
                        SourcePosition::new(u64::from(line), 2).expect("the end builds"),
                    )
                    .expect("the location builds"),
                }
            }

            #[test]
            fn retains_the_first_item_order_and_duplicates() {
                let first = item(2, CoverageDimension::Function);
                let second = item(1, CoverageDimension::Region);
                let singleton = UncoveredItems::new(first, Vec::new());
                assert_eq!(singleton.iter().copied().collect::<Vec<_>>(), vec![first]);
                let rest = vec![second, first, second];
                let mut expected = vec![first];
                expected.extend(rest.clone());
                let findings = UncoveredItems::new(first, rest);
                assert_eq!(findings.iter().copied().collect::<Vec<_>>(), expected);
            }
        }
    }

    mod task_scope {
        mod mode {
            use super::super::{contracts, key};
            use crate::cli::Mode;
            use crate::model::contract::{Property, Unit};
            use crate::model::task::TaskScope;

            #[test]
            fn maps_every_scope_to_its_exact_mode() {
                let function = key("scope_mapping");
                let unit = contracts::<Unit>(&function);
                let property = contracts::<Property>(&function);
                for (scope, expected) in [
                    (TaskScope::TestUnit { unit: unit.clone() }, Mode::Test),
                    (
                        TaskScope::TestUnitAndProperty {
                            unit: unit.clone(),
                            property: property.clone(),
                        },
                        Mode::Test,
                    ),
                    (
                        TaskScope::CoverageUnit { unit: unit.clone() },
                        Mode::Coverage,
                    ),
                    (
                        TaskScope::CoverageProperty {
                            property: property.clone(),
                        },
                        Mode::Coverage,
                    ),
                    (TaskScope::MutationUnit { unit }, Mode::Mutation),
                    (TaskScope::MutationProperty { property }, Mode::Mutation),
                ] {
                    assert_eq!(scope.mode(), expected);
                }
            }
        }

        mod discriminator {
            use super::super::{contracts, key};
            use crate::model::contract::{Property, Unit};
            use crate::model::task::{TaskDiscriminator, TaskScope};

            #[test]
            fn maps_every_scope_to_its_exact_discriminator() {
                let function = key("scope_mapping");
                let unit = contracts::<Unit>(&function);
                let property = contracts::<Property>(&function);
                for (scope, expected) in [
                    (
                        TaskScope::TestUnit { unit: unit.clone() },
                        TaskDiscriminator::Test,
                    ),
                    (
                        TaskScope::TestUnitAndProperty {
                            unit: unit.clone(),
                            property: property.clone(),
                        },
                        TaskDiscriminator::Test,
                    ),
                    (
                        TaskScope::CoverageUnit { unit: unit.clone() },
                        TaskDiscriminator::CoverageUnit,
                    ),
                    (
                        TaskScope::CoverageProperty {
                            property: property.clone(),
                        },
                        TaskDiscriminator::CoverageProperty,
                    ),
                    (
                        TaskScope::MutationUnit { unit },
                        TaskDiscriminator::MutationUnit,
                    ),
                    (
                        TaskScope::MutationProperty { property },
                        TaskDiscriminator::MutationProperty,
                    ),
                ] {
                    assert_eq!(scope.discriminator(), expected);
                }
            }
        }
    }

    mod task_failure {
        /// The `TaskFailure::name` contract.
        mod name {
            use crate::failure::FailureClass;
            use crate::model::task::{
                CoverageDimension, Diagnostic, FailedExit, SourceLocation, SourcePosition,
                TaskFailure, UncoveredItem, UncoveredItems,
            };
            use core::num::{NonZeroU8, NonZeroU32};

            /// A positive count the fixtures require to be valid.
            fn count() -> NonZeroU32 {
                NonZeroU32::new(3).expect("three is positive")
            }

            #[test]
            fn names_every_task_failure() {
                let child_exit = TaskFailure::ChildExit {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(101).expect("one hundred one is positive"),
                    },
                };
                let runner = TaskFailure::RunnerFailure {
                    class: FailureClass::Tooling,
                    detail: Diagnostic::new("unexpected end of JSON")
                        .expect("the fixture diagnostic records"),
                };
                let start = SourcePosition::new(3, 1).expect("the fixture start must build");
                let end = SourcePosition::new(4, 1).expect("the fixture end must build");
                let location =
                    SourceLocation::new(start, end).expect("the fixture location must build");
                let findings = UncoveredItems::new(
                    UncoveredItem {
                        dimension: CoverageDimension::Function,
                        location,
                    },
                    Vec::new(),
                );
                assert_eq!(
                    [
                        child_exit.name(),
                        TaskFailure::ZeroTestsSelected.name(),
                        TaskFailure::SkippedRequiredTests { count: count() }.name(),
                        runner.name(),
                        TaskFailure::UncoveredItems { findings }.name(),
                    ],
                    [
                        "child-exit",
                        "zero-tests-selected",
                        "skipped-required-tests",
                        "runner-failure",
                        "uncovered-items",
                    ]
                );
                assert_eq!(runner.class(), FailureClass::Tooling);
                assert_eq!(child_exit.class(), FailureClass::Verification);
            }
            #[test]
            fn names_mutation_failures_exactly() {
                use super::super::mutation_candidate;
                use crate::model::task::{MutationFailure, MutationFailureKind, MutationFailures};
                let failure = TaskFailure::MutationFailures {
                    findings: Box::new(MutationFailures::new(
                        MutationFailure {
                            candidate: mutation_candidate("surviving", 2),
                            kind: MutationFailureKind::Surviving,
                        },
                        Vec::new(),
                    )),
                };
                assert_eq!(failure.name(), "mutation-failures");
            }
        }

        mod class {
            use super::super::mutation_candidate;
            use crate::failure::FailureClass;
            use crate::model::task::{
                CoverageDimension, Diagnostic, FailedExit, MutationFailure, MutationFailureKind,
                MutationFailures, SourceLocation, SourcePosition, TaskFailure, UncoveredItem,
                UncoveredItems,
            };
            use core::num::{NonZeroU8, NonZeroU32};

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture enumerates verification failures"
            )]
            fn verification_failures(count: NonZeroU32) -> [TaskFailure; 5] {
                let location = SourceLocation::new(
                    SourcePosition::new(1, 1).expect("the start builds"),
                    SourcePosition::new(2, 1).expect("the end builds"),
                )
                .expect("the location builds");
                [
                    TaskFailure::ChildExit {
                        exit: FailedExit::Code {
                            code: NonZeroU8::MIN,
                        },
                    },
                    TaskFailure::ZeroTestsSelected,
                    TaskFailure::SkippedRequiredTests { count },
                    TaskFailure::UncoveredItems {
                        findings: UncoveredItems::new(
                            UncoveredItem {
                                dimension: CoverageDimension::Function,
                                location,
                            },
                            Vec::new(),
                        ),
                    },
                    TaskFailure::MutationFailures {
                        findings: Box::new(MutationFailures::new(
                            MutationFailure {
                                candidate: mutation_candidate("surviving", 2),
                                kind: MutationFailureKind::Surviving,
                            },
                            Vec::new(),
                        )),
                    },
                ]
            }

            #[test]
            fn preserves_every_runner_class_and_classifies_all_other_variants() {
                for failure in verification_failures(NonZeroU32::MIN) {
                    assert_eq!(failure.class(), FailureClass::Verification);
                }
                for class in FailureClass::every() {
                    let failure = TaskFailure::RunnerFailure {
                        class,
                        detail: Diagnostic::new("runner refusal").expect("the diagnostic builds"),
                    };
                    assert_eq!(failure.class(), class);
                }
            }
        }
    }

    mod task_discriminator {
        mod name {
            use crate::model::task::TaskDiscriminator;

            #[test]
            fn names_every_discriminator_exactly() {
                for (discriminator, expected) in [
                    (TaskDiscriminator::Test, "test"),
                    (TaskDiscriminator::CoverageUnit, "coverage-unit"),
                    (TaskDiscriminator::CoverageProperty, "coverage-property"),
                    (TaskDiscriminator::MutationUnit, "mutation-unit"),
                    (TaskDiscriminator::MutationProperty, "mutation-property"),
                ] {
                    assert_eq!(discriminator.name(), expected);
                }
            }
        }
    }

    mod task {
        mod target {
            use super::super::{key, target as fixture_target, test_scope};
            use crate::model::task::Task;

            #[test]
            fn retains_the_complete_target_for_distinct_functions() {
                for name in ["first", "second"] {
                    let function = key(name);
                    let expected = fixture_target(function.clone());
                    let request = Task::new(expected.clone(), test_scope(&function))
                        .expect("the scope names its target");
                    assert_eq!(request.target(), &expected);
                }
            }
        }

        mod scope {
            use super::super::{contracts, key, target};
            use crate::model::contract::{Property, Unit};
            use crate::model::task::{Task, TaskScope};

            #[test]
            fn retains_every_complete_scope_variant() {
                let function = key("verify_scope");
                let unit = contracts::<Unit>(&function);
                let property = contracts::<Property>(&function);
                for scope in [
                    TaskScope::TestUnit { unit: unit.clone() },
                    TaskScope::TestUnitAndProperty {
                        unit: unit.clone(),
                        property: property.clone(),
                    },
                    TaskScope::CoverageUnit { unit: unit.clone() },
                    TaskScope::CoverageProperty {
                        property: property.clone(),
                    },
                    TaskScope::MutationUnit { unit },
                    TaskScope::MutationProperty { property },
                ] {
                    let request = Task::new(target(function.clone()), scope.clone())
                        .expect("the scope names its target");
                    assert_eq!(request.scope(), &scope);
                }
            }
        }

        /// The `Task::new` contract.
        mod new {
            use super::super::{contracts, key, target, test_scope};
            use crate::cli::Mode;
            use crate::model::contract::{Property, TestClass, Unit};
            use crate::model::task::{Error, Task, TaskDiscriminator, TaskScope};

            #[test]
            fn derives_the_identity_from_the_target_and_the_scope() {
                let function = key("double");
                let built = Task::new(target(function.clone()), test_scope(&function))
                    .expect("a scope naming its own target builds a task");
                assert_eq!(built.id().target, function);
                assert_eq!(built.id().discriminator, TaskDiscriminator::Test);
                assert_eq!(built.target().key(), &function);
                assert_eq!(built.scope().discriminator(), TaskDiscriminator::Test);
            }

            #[test]
            fn accepts_a_unit_only_default_contract_for_its_target() {
                let function = key("version");
                let scope = TaskScope::TestUnit {
                    unit: contracts::<Unit>(&function),
                };

                let built = Task::new(target(function), scope)
                    .expect("a unit-only contract naming its target must build");

                assert_eq!(built.mode(), Mode::Test);
                assert_eq!(built.id().discriminator, TaskDiscriminator::Test);
            }

            #[test]
            fn accepts_a_unit_coverage_contract_for_its_target() {
                let function = key("double");
                let scope = TaskScope::CoverageUnit {
                    unit: contracts::<Unit>(&function),
                };

                let built = Task::new(target(function), scope)
                    .expect("a unit coverage contract naming its target must build");
                assert_eq!(built.id().discriminator, TaskDiscriminator::CoverageUnit);
            }

            #[test]
            fn accepts_a_property_coverage_contract_for_its_target() {
                let function = key("double");
                let scope = TaskScope::CoverageProperty {
                    property: contracts::<Property>(&function),
                };

                let built = Task::new(target(function), scope)
                    .expect("a property coverage contract naming its target must build");
                assert_eq!(
                    built.id().discriminator,
                    TaskDiscriminator::CoverageProperty
                );
            }

            #[test]
            fn renders_the_identity_with_its_discriminator() {
                let function = key("double");
                let built = Task::new(target(function.clone()), test_scope(&function))
                    .expect("a scope naming its own target builds a task");
                assert_eq!(built.id().to_string(), "model::double#test");
            }

            #[test]
            fn rejects_a_unit_contract_naming_another_function() {
                let function = key("double");
                let scope = TaskScope::TestUnitAndProperty {
                    unit: contracts::<Unit>(&key("triple")),
                    property: contracts::<Property>(&function),
                };
                assert_eq!(
                    Task::new(target(function), scope),
                    Err(Error::ForeignContract {
                        target: "model::double".to_owned(),
                        contract: "model::triple".to_owned(),
                        class: TestClass::Unit,
                    })
                );
            }

            #[test]
            fn rejects_a_property_contract_naming_another_function() {
                let function = key("double");
                let scope = TaskScope::TestUnitAndProperty {
                    unit: contracts::<Unit>(&function),
                    property: contracts::<Property>(&key("triple")),
                };
                assert_eq!(
                    Task::new(target(function), scope),
                    Err(Error::ForeignContract {
                        target: "model::double".to_owned(),
                        contract: "model::triple".to_owned(),
                        class: TestClass::Property,
                    })
                );
            }

            #[test]
            fn rejects_a_mutation_contract_naming_another_function() {
                let function = key("double");
                let scope = TaskScope::MutationUnit {
                    unit: contracts::<Unit>(&key("triple")),
                };
                assert_eq!(
                    Task::new(target(function), scope),
                    Err(Error::ForeignContract {
                        target: "model::double".to_owned(),
                        contract: "model::triple".to_owned(),
                        class: TestClass::Unit,
                    })
                );
            }
        }

        mod mode {
            use super::super::{contracts, key, target};
            use crate::cli::Mode;
            use crate::model::contract::{Property, Unit};
            use crate::model::task::{Task, TaskScope};

            #[test]
            fn returns_the_mode_for_every_scope_variant() {
                let function = key("verify_mode");
                let unit = contracts::<Unit>(&function);
                let property = contracts::<Property>(&function);
                for (scope, expected) in [
                    (TaskScope::TestUnit { unit: unit.clone() }, Mode::Test),
                    (
                        TaskScope::TestUnitAndProperty {
                            unit: unit.clone(),
                            property: property.clone(),
                        },
                        Mode::Test,
                    ),
                    (
                        TaskScope::CoverageUnit { unit: unit.clone() },
                        Mode::Coverage,
                    ),
                    (
                        TaskScope::CoverageProperty {
                            property: property.clone(),
                        },
                        Mode::Coverage,
                    ),
                    (TaskScope::MutationUnit { unit }, Mode::Mutation),
                    (TaskScope::MutationProperty { property }, Mode::Mutation),
                ] {
                    let request = Task::new(target(function.clone()), scope)
                        .expect("the scope names its target");
                    assert_eq!(request.mode(), expected);
                }
            }
        }

        mod id {
            use super::super::{key, task as fixture_task};
            use crate::model::task::{TaskDiscriminator, TaskId};

            #[test]
            fn returns_the_complete_identity_for_distinct_targets() {
                for name in ["first", "second"] {
                    let task = fixture_task(name);
                    assert_eq!(
                        task.id(),
                        &TaskId {
                            target: key(name),
                            discriminator: TaskDiscriminator::Test,
                        }
                    );
                }
            }
        }
    }

    mod external_command {
        mod program {
            use crate::model::task::ExternalCommand;

            #[test]
            fn returns_plain_spaced_and_unicode_executable_spellings_unchanged() {
                for program in ["cargo", "./tools/Command name", "./tools/\u{39b}"] {
                    let command = ExternalCommand::new(
                        program.to_owned(),
                        vec!["unrelated argument".to_owned()],
                    );

                    assert_eq!(command.program(), program);
                }
            }
        }

        mod new {
            use crate::model::task::ExternalCommand;

            #[test]
            fn retains_the_executable_and_exact_ordered_arguments() {
                for (program, arguments) in [
                    ("cargo", Vec::new()),
                    (
                        "./tools/command name",
                        vec![
                            "-x".to_owned(),
                            "-x".to_owned(),
                            String::new(),
                            "two words".to_owned(),
                            "\u{3bb}".to_owned(),
                        ],
                    ),
                ] {
                    let command = ExternalCommand::new(program.to_owned(), arguments.clone());

                    assert_eq!(command.program(), program);
                    assert_eq!(command.arguments(), arguments.as_slice());
                }
            }
        }

        mod arguments {
            use crate::model::task::ExternalCommand;

            #[test]
            fn returns_empty_and_ordered_argument_vectors_without_changes() {
                for arguments in [
                    Vec::new(),
                    vec![
                        "second".to_owned(),
                        "first".to_owned(),
                        "first".to_owned(),
                        String::new(),
                        "two words".to_owned(),
                        "\u{3bb}".to_owned(),
                    ],
                ] {
                    let command = ExternalCommand::new("cargo".to_owned(), arguments.clone());

                    assert_eq!(command.arguments(), arguments.as_slice());
                }
            }
        }
    }

    mod coverage_claim {
        mod source_level_union {
            use crate::model::task::CoverageClaim;
            use core::num::NonZeroUsize;

            #[test]
            fn retains_each_nonzero_count_bound() {
                for count in [NonZeroUsize::MIN, NonZeroUsize::MAX] {
                    let claim = CoverageClaim::source_level_union(count);

                    assert_eq!(claim.generated_function_count(), count);
                }
            }
        }

        mod kind {
            use crate::model::task::CoverageClaim;
            use core::num::NonZeroUsize;

            #[test]
            fn names_the_source_level_union_at_both_count_bounds() {
                for count in [NonZeroUsize::MIN, NonZeroUsize::MAX] {
                    let claim = CoverageClaim::source_level_union(count);

                    assert_eq!(claim.kind(), "source-level-union");
                }
            }
        }

        mod generated_function_count {
            use crate::model::task::CoverageClaim;
            use core::num::NonZeroUsize;

            #[test]
            fn returns_the_supplied_count_at_both_bounds() {
                for count in [NonZeroUsize::MIN, NonZeroUsize::MAX] {
                    let claim = CoverageClaim::source_level_union(count);

                    assert_eq!(claim.generated_function_count(), count);
                }
            }
        }

        mod boundary {
            use crate::model::task::CoverageClaim;
            use core::num::NonZeroUsize;

            #[test]
            fn names_the_task_owned_span_for_both_count_bounds() {
                for count in [NonZeroUsize::MIN, NonZeroUsize::MAX] {
                    let claim = CoverageClaim::source_level_union(count);

                    assert_eq!(claim.boundary(), "task-target-owned-source-span");
                }
            }
        }
    }

    mod capture {
        mod total_bytes {
            use crate::model::task::Capture;

            #[test]
            fn returns_zero_and_the_greatest_produced_byte_count() {
                let greatest =
                    Capture::new("out", u64::MAX).expect("the truncated fixture must build");

                assert_eq!(Capture::empty().total_bytes(), 0);
                assert_eq!(greatest.total_bytes(), u64::MAX);
            }
        }

        mod structured {
            use crate::model::task::{
                Capture, Error, MAX_CAPTURE_BYTES, MAX_STRUCTURED_CAPTURE_BYTES,
            };

            #[test]
            fn admits_documents_larger_than_the_ordinary_capture_bound() {
                let length = MAX_CAPTURE_BYTES.wrapping_add(1);
                let document = "a".repeat(length);
                let total = u64::try_from(length).expect("the length must convert");
                let capture = Capture::structured(&document, total)
                    .expect("the document fits the structured bound");

                assert_eq!(capture.retained(), document);
                assert_eq!(capture.total_bytes(), total);
            }

            #[test]
            fn admits_the_structured_bound_and_refuses_one_byte_beyond_it() {
                let longest = "a".repeat(MAX_STRUCTURED_CAPTURE_BYTES);
                let capture = Capture::structured(&longest, u64::MAX)
                    .expect("the structured bound must be admitted");
                assert_eq!(capture.retained().len(), MAX_STRUCTURED_CAPTURE_BYTES);

                let length = MAX_STRUCTURED_CAPTURE_BYTES.wrapping_add(1);
                assert_eq!(
                    Capture::structured(&"a".repeat(length), u64::MAX),
                    Err(Error::TooLong {
                        domain: "capture length",
                        limit: MAX_STRUCTURED_CAPTURE_BYTES,
                        length,
                    })
                );
            }

            #[test]
            fn refuses_a_total_below_the_retained_document() {
                assert_eq!(
                    Capture::structured("document", 3),
                    Err(Error::CaptureShrank {
                        retained: 8,
                        total: 3
                    })
                );
            }
        }

        mod retained {
            use crate::model::task::Capture;

            #[test]
            fn returns_retained_text_for_complete_truncated_and_empty_captures() {
                let complete = Capture::new("output", 6).expect("the complete fixture must build");
                let truncated =
                    Capture::new("out", 4096).expect("the truncated fixture must build");

                assert_eq!(complete.retained(), "output");
                assert_eq!(truncated.retained(), "out");
                assert_eq!(Capture::empty().retained(), "");
            }
        }

        mod new {
            use crate::model::task::{Capture, Error, MAX_CAPTURE_BYTES};

            #[test]
            fn records_complete_truncated_and_empty_streams() {
                let complete = Capture::new("output", 6).expect("a complete capture records");
                let truncated = Capture::new("out", 4096).expect("a truncated capture records");
                let empty = Capture::new("", 0).expect("an empty capture records");

                assert_eq!(
                    (complete.retained(), complete.is_truncated()),
                    ("output", false)
                );
                assert_eq!(
                    (truncated.total_bytes(), truncated.is_truncated()),
                    (4096, true)
                );
                assert_eq!((empty.retained(), empty.is_truncated()), ("", false));
            }

            #[test]
            fn refuses_claimed_totals_smaller_than_retained_text() {
                assert_eq!(
                    Capture::new("output", 3),
                    Err(Error::CaptureShrank {
                        retained: 6,
                        total: 3,
                    })
                );
            }

            #[test]
            fn refuses_text_past_the_retention_bound() {
                let length = MAX_CAPTURE_BYTES.wrapping_add(1);
                assert_eq!(
                    Capture::new(&"a".repeat(length), u64::MAX),
                    Err(Error::TooLong {
                        domain: "capture length",
                        limit: MAX_CAPTURE_BYTES,
                        length,
                    })
                );
            }
        }

        mod is_truncated {
            use crate::model::task::Capture;

            #[test]
            fn distinguishes_complete_empty_and_dropped_tail_captures() {
                let complete = Capture::new("output", 6).expect("the complete fixture must build");
                let empty = Capture::empty();
                let truncated =
                    Capture::new("out", 4096).expect("the truncated fixture must build");

                assert!(!complete.is_truncated());
                assert!(!empty.is_truncated());
                assert!(truncated.is_truncated());
            }
        }

        mod empty {
            use crate::model::task::Capture;

            #[test]
            fn records_no_retained_or_produced_bytes() {
                let empty = Capture::empty();

                assert_eq!(empty.retained(), "");
                assert_eq!(empty.total_bytes(), 0);
                assert!(!empty.is_truncated());
                assert_eq!(
                    empty,
                    Capture::new("", 0).expect("zero bytes must be valid")
                );
            }
        }
    }

    mod uncovered_item {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::{
                        CoverageDimension, SourceLocation, SourcePosition, UncoveredItem,
                    };

                    #[test]
                    fn renders_the_exact_location_and_dimension() {
                        let start =
                            SourcePosition::new(7, 2).expect("the fixture start must build");
                        let end = SourcePosition::new(7, 3).expect("the fixture end must build");
                        let location = SourceLocation::new(start, end)
                            .expect("the fixture location must build");
                        let item = UncoveredItem {
                            dimension: CoverageDimension::Line,
                            location,
                        };

                        assert_eq!(item.to_string(), "7:2-7:3 uncovered line count=0");
                    }
                }
            }
        }
    }

    mod task_id {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::tests::key;
                    use crate::model::task::{TaskDiscriminator, TaskId};

                    #[test]
                    fn renders_the_target_and_every_discriminator() {
                        let target = key("double");
                        let cases = [
                            (TaskDiscriminator::Test, "model::double#test"),
                            (
                                TaskDiscriminator::CoverageUnit,
                                "model::double#coverage-unit",
                            ),
                            (
                                TaskDiscriminator::CoverageProperty,
                                "model::double#coverage-property",
                            ),
                            (
                                TaskDiscriminator::MutationUnit,
                                "model::double#mutation-unit",
                            ),
                            (
                                TaskDiscriminator::MutationProperty,
                                "model::double#mutation-property",
                            ),
                        ];

                        for (discriminator, expected) in cases {
                            let id = TaskId {
                                target: target.clone(),
                                discriminator,
                            };
                            assert_eq!(id.to_string(), expected);
                        }
                    }
                }
            }
        }
    }

    mod branch_side {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::BranchSide;

                    #[test]
                    fn renders_both_branch_sides() {
                        assert_eq!(BranchSide::Taken.to_string(), "taken");
                        assert_eq!(BranchSide::NotTaken.to_string(), "not-taken");
                    }
                }
            }
        }
    }

    mod diagnostic {
        mod text {
            use crate::model::task::{Diagnostic, MAX_DIAGNOSTIC_BYTES};

            #[test]
            fn returns_short_unicode_and_maximum_length_text_unchanged() {
                for text in [
                    "a".to_owned(),
                    "\u{3bb}\0".to_owned(),
                    "a".repeat(MAX_DIAGNOSTIC_BYTES),
                ] {
                    let diagnostic = Diagnostic::new(&text)
                        .expect("the fixture text is nonempty and within the byte limit");

                    assert_eq!(diagnostic.text(), text);
                }
            }
        }

        mod new {
            use crate::model::task::{Diagnostic, Error, MAX_DIAGNOSTIC_BYTES};

            #[test]
            fn records_a_rendered_diagnostic() {
                let diagnostic =
                    Diagnostic::new("unexpected end of JSON").expect("a diagnostic records");
                assert_eq!(diagnostic.text(), "unexpected end of JSON");
            }

            #[test]
            fn renders_back_to_the_recorded_text() {
                let diagnostic =
                    Diagnostic::new("unexpected end of JSON").expect("a diagnostic records");
                assert_eq!(diagnostic.to_string(), "unexpected end of JSON");
            }

            #[test]
            fn records_the_longest_diagnostic() {
                let longest = "a".repeat(MAX_DIAGNOSTIC_BYTES);
                let diagnostic = Diagnostic::new(&longest).expect("the longest records");
                assert_eq!(diagnostic.text(), longest);
            }

            #[test]
            fn rejects_one_byte_past_the_longest_diagnostic() {
                let length = MAX_DIAGNOSTIC_BYTES.wrapping_add(1);
                assert_eq!(
                    Diagnostic::new(&"a".repeat(length)),
                    Err(Error::TooLong {
                        domain: "diagnostic length",
                        limit: MAX_DIAGNOSTIC_BYTES,
                        length,
                    })
                );
            }

            #[test]
            fn rejects_an_empty_diagnostic() {
                assert_eq!(
                    Diagnostic::new(""),
                    Err(Error::Empty {
                        domain: "diagnostic"
                    })
                );
            }

            #[test]
            fn measures_unicode_text_in_bytes_instead_of_characters() {
                let text = "\u{3bb}".repeat(MAX_DIAGNOSTIC_BYTES);

                assert_eq!(
                    Diagnostic::new(&text),
                    Err(Error::TooLong {
                        domain: "diagnostic length",
                        limit: MAX_DIAGNOSTIC_BYTES,
                        length: MAX_DIAGNOSTIC_BYTES.wrapping_mul(2),
                    })
                );
                assert_eq!(
                    Diagnostic::new("\u{3bb}")
                        .expect("a single Unicode character fits")
                        .text(),
                    "\u{3bb}"
                );
            }
        }

        mod bounded {
            use crate::model::task::{Diagnostic, MAX_DIAGNOSTIC_BYTES};

            #[test]
            fn normalizes_empty_text_and_truncates_at_a_character_boundary() {
                let empty = Diagnostic::bounded("");
                let oversized = "\u{20ac}".repeat(MAX_DIAGNOSTIC_BYTES);
                let bounded = Diagnostic::bounded(&oversized);

                assert_eq!(
                    (
                        empty.text(),
                        bounded.text().len(),
                        bounded.text().chars().count()
                    ),
                    ("the runner returned no diagnostic", 1023, 341),
                    "every runner diagnosis must become non-empty bounded UTF-8"
                );
            }

            #[test]
            fn retains_nonempty_text_through_the_byte_limit() {
                for text in [
                    "a".to_owned(),
                    "\u{3bb}".to_owned(),
                    "a".repeat(MAX_DIAGNOSTIC_BYTES),
                ] {
                    let diagnostic = Diagnostic::bounded(&text);

                    assert_eq!(diagnostic.text(), text);
                }
            }

            #[test]
            fn stops_before_the_first_character_that_exceeds_the_byte_limit() {
                let prefix = "a".repeat(MAX_DIAGNOSTIC_BYTES.wrapping_sub(1));
                let text = format!("{prefix}\u{20ac}tail");
                let diagnostic = Diagnostic::bounded(&text);

                assert_eq!(diagnostic.text(), prefix);
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::Diagnostic;

                    #[test]
                    fn renders_the_recorded_text_without_changes() {
                        let diagnostic = Diagnostic::new("unexpected end of JSON: \u{3bb}")
                            .expect("the fixture diagnostic must build");

                        assert_eq!(diagnostic.to_string(), "unexpected end of JSON: \u{3bb}");
                    }
                }
            }
        }
    }

    /// The fixture Cargo target.
    fn cargo_target() -> CargoTarget {
        CargoTarget {
            package: PackageName::parse("rust-test-isolator")
                .expect("the fixture package must parse"),
            name: TargetName::parse("rust-test-isolator").expect("the fixture target parses"),
            kind: TargetKind::Library,
        }
    }

    /// A function key in the `model` module with the given name.
    fn key(name: &str) -> FunctionKey {
        FunctionKey {
            target: cargo_target(),
            module_path: ModulePath::parse("model").expect("the fixture module must parse"),
            owner: Owner::Free,
            name: Identifier::parse(name).expect("the fixture name must parse"),
        }
    }

    /// An active public target for the given key.
    fn target(function: FunctionKey) -> TargetFunction {
        TargetFunction::new(
            FunctionId {
                key: function,
                file: RepositoryPath::parse("src/lib.rs").expect("the fixture path must parse"),
                span: SourceRange::new(0, 32).expect("the fixture span must build"),
            },
            Visibility::PublicContract,
            ExplicitInputs::Present,
            &CfgActivity::Active,
        )
        .expect("an active function is a valid target")
    }

    /// A contract set of one covered test for the given key.
    fn contracts<Class>(function: &FunctionKey) -> ContractSet<Class>
    where
        Class: ClassTag,
    {
        let contract = Identifier::parse(function.name.text()).expect("the fixture name parses");
        let name = format!(
            "model::{}::{}::covers_the_contract",
            Class::CLASS.module_name(),
            function.name
        );
        ContractSet::new(
            function.clone(),
            ContractPrefix::<Class>::new(
                ModulePath::parse("model").expect("the fixture module must parse"),
                contract,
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

    /// A default-mode scope for the given key.
    fn test_scope(function: &FunctionKey) -> TaskScope {
        TaskScope::TestUnitAndProperty {
            unit: contracts::<Unit>(function),
            property: contracts::<Property>(function),
        }
    }

    /// A default-mode task for the given name.
    fn task(name: &str) -> Task {
        let function = key(name);
        Task::new(target(function.clone()), test_scope(&function))
            .expect("a scope naming its own target builds a task")
    }

    /// An empty bounded observation.
    fn observation() -> Observation {
        Observation::captured(
            Capture::new("", 0).expect("an empty capture records"),
            Capture::new("", 0).expect("an empty capture records"),
        )
    }

    /// One two-generated-function source-level union.
    fn claim() -> CoverageClaim {
        CoverageClaim::source_level_union(
            NonZeroUsize::new(2).expect("two generated functions is positive"),
        )
    }

    /// One exact structured mutation candidate with the given checked name.
    pub(super) fn mutation_candidate(name: &str, line: u64) -> MutationCandidate {
        let function_start = SourcePosition::new(1, 1).expect("the function start must build");
        let function_end = SourcePosition::new(8, 1).expect("the function end must build");
        let mutation_start = SourcePosition::new(line, 5).expect("the mutation start must build");
        let mutation_end = SourcePosition::new(line, 6).expect("the mutation end must build");
        MutationCandidate::new(
            RepositoryPath::parse("src/lib.rs").expect("the candidate path must parse"),
            Identifier::parse("double").expect("the candidate function must parse"),
            SourceLocation::new(function_start, function_end)
                .expect("the function location must build"),
            "FnValue".to_owned(),
            SourceLocation::new(mutation_start, mutation_end)
                .expect("the mutation location must build"),
            name.to_owned(),
            PackageName::parse("rust-test-isolator").expect("the candidate package must parse"),
            "0".to_owned(),
            "-> u64".to_owned(),
        )
    }

    /// A passing terminal state.
    fn passed() -> TerminalState {
        TerminalState::Passed {
            observation: observation(),
        }
    }

    #[test]
    fn a_coverage_claim_retains_its_exact_source_level_boundary() {
        let claim = claim();
        let state = TerminalState::Passed {
            observation: observation().with_coverage_claim(claim),
        };

        assert_eq!(state.terminal_coverage_claim(), Some(&claim));
        assert_eq!(claim.kind(), "source-level-union");
        assert_eq!(claim.boundary(), "task-target-owned-source-span");
        assert_eq!(claim.generated_function_count().get(), 2);
    }

    mod pending_state {
        mod name {
            use crate::model::task::PendingState;

            #[test]
            fn reports_each_stable_pending_state_name() {
                assert_eq!(PendingState::Planned.name(), "planned");
                assert_eq!(PendingState::Running.name(), "running");
            }
        }
    }

    mod observation {
        mod with_mutation_evidence {
            use super::super::{claim, mutation_candidate};
            use crate::model::task::{Capture, ExternalCommand, MutationEvidence, Observation};

            #[test]
            fn attaches_and_replaces_outcomes_without_changing_other_evidence() {
                let populated = Observation::captured(
                    Capture::new("output", 12).expect("the output fixture is valid"),
                    Capture::new("error", 5).expect("the error fixture is valid"),
                )
                .with_command(ExternalCommand::new("cargo".to_owned(), Vec::new()))
                .with_coverage_claim(claim());
                let first = MutationEvidence::new(
                    vec![mutation_candidate("caught", 2)],
                    vec![mutation_candidate("unviable", 3)],
                );
                let empty = MutationEvidence::new(Vec::new(), Vec::new());
                for original in [Observation::blank(), populated] {
                    let attached = original.clone().with_mutation_evidence(first.clone());
                    assert_eq!(attached.mutation_evidence(), Some(&first));
                    let replaced = attached.with_mutation_evidence(empty.clone());
                    assert_eq!(replaced.mutation_evidence(), Some(&empty));
                    assert_eq!(replaced.command(), original.command());
                    assert_eq!(replaced.stdout(), original.stdout());
                    assert_eq!(replaced.stderr(), original.stderr());
                    assert_eq!(replaced.coverage_claim(), original.coverage_claim());
                }
            }
        }

        mod with_coverage_claim {
            use super::super::{claim, mutation_candidate};
            use crate::model::task::{
                Capture, CoverageClaim, ExternalCommand, MutationEvidence, Observation,
            };
            use core::num::NonZeroUsize;

            #[test]
            fn attaches_and_replaces_claims_without_changing_other_evidence() {
                let populated = Observation::captured(
                    Capture::new("output", 12).expect("the output fixture is valid"),
                    Capture::new("error", 5).expect("the error fixture is valid"),
                )
                .with_command(ExternalCommand::new("cargo".to_owned(), Vec::new()))
                .with_mutation_evidence(MutationEvidence::new(
                    vec![mutation_candidate("caught", 2)],
                    Vec::new(),
                ));
                let replacement = CoverageClaim::source_level_union(
                    NonZeroUsize::new(usize::MAX).expect("the count is positive"),
                );
                for original in [Observation::blank(), populated] {
                    let attached = original.clone().with_coverage_claim(claim());
                    assert_eq!(attached.coverage_claim(), Some(&claim()));
                    let replaced = attached.with_coverage_claim(replacement);
                    assert_eq!(replaced.coverage_claim(), Some(&replacement));
                    assert_eq!(replaced.command(), original.command());
                    assert_eq!(replaced.stdout(), original.stdout());
                    assert_eq!(replaced.stderr(), original.stderr());
                    assert_eq!(replaced.mutation_evidence(), original.mutation_evidence());
                }
            }
        }

        mod with_command {
            use super::super::{claim, mutation_candidate};
            use crate::model::task::{Capture, ExternalCommand, MutationEvidence, Observation};

            #[test]
            fn attaches_and_replaces_commands_without_changing_other_evidence() {
                let populated = Observation::captured(
                    Capture::new("output", 12).expect("the output fixture is valid"),
                    Capture::new("error", 5).expect("the error fixture is valid"),
                )
                .with_coverage_claim(claim())
                .with_mutation_evidence(MutationEvidence::new(
                    vec![mutation_candidate("caught", 2)],
                    vec![mutation_candidate("unviable", 3)],
                ));
                for original in [Observation::blank(), populated] {
                    let first = ExternalCommand::new("first".to_owned(), Vec::new());
                    let second = ExternalCommand::new("second".to_owned(), vec!["arg".to_owned()]);
                    let attached = original.clone().with_command(first.clone());
                    assert_eq!(attached.command(), Some(&first));
                    let replaced = attached.with_command(second.clone());
                    assert_eq!(replaced.command(), Some(&second));
                    assert_eq!(replaced.stdout(), original.stdout());
                    assert_eq!(replaced.stderr(), original.stderr());
                    assert_eq!(replaced.coverage_claim(), original.coverage_claim());
                    assert_eq!(replaced.mutation_evidence(), original.mutation_evidence());
                }
            }
        }

        mod stdout {
            use crate::model::task::{Capture, Observation};

            #[test]
            fn returns_exact_empty_complete_and_truncated_output_captures() {
                let stderr = Capture::new("error", 5).expect("the stderr fixture is valid");
                for stdout in [
                    Capture::empty(),
                    Capture::new("output", 6).expect("the complete stdout fixture is valid"),
                    Capture::new("output", 12).expect("the truncated stdout fixture is valid"),
                ] {
                    let observed = Observation::captured(stdout.clone(), stderr.clone());
                    assert_eq!(observed.stdout(), &stdout);
                }
            }
        }

        mod stderr {
            use crate::model::task::{Capture, Observation};

            #[test]
            fn returns_exact_empty_complete_and_truncated_error_captures() {
                let stdout = Capture::new("output", 6).expect("the stdout fixture is valid");
                for stderr in [
                    Capture::empty(),
                    Capture::new("error", 5).expect("the complete stderr fixture is valid"),
                    Capture::new("error", 12).expect("the truncated stderr fixture is valid"),
                ] {
                    let observed = Observation::captured(stdout.clone(), stderr.clone());
                    assert_eq!(observed.stderr(), &stderr);
                }
            }
        }

        mod mutation_evidence {
            use super::super::mutation_candidate;
            use crate::model::task::{MutationEvidence, Observation};

            #[test]
            fn distinguishes_absence_empty_evidence_and_populated_evidence() {
                assert_eq!(Observation::blank().mutation_evidence(), None);
                for evidence in [
                    MutationEvidence::new(Vec::new(), Vec::new()),
                    MutationEvidence::new(
                        vec![mutation_candidate("caught", 2)],
                        vec![mutation_candidate("unviable", 3)],
                    ),
                ] {
                    let observed = Observation::blank().with_mutation_evidence(evidence.clone());
                    assert_eq!(observed.mutation_evidence(), Some(&evidence));
                }
            }
        }

        mod coverage_claim {
            use crate::model::task::{CoverageClaim, Observation};
            use core::num::NonZeroUsize;

            #[test]
            fn distinguishes_absence_from_both_claim_count_bounds() {
                assert_eq!(Observation::blank().coverage_claim(), None);
                for count in [1, usize::MAX] {
                    let nonzero = NonZeroUsize::new(count).expect("the fixture count is positive");
                    let claim = CoverageClaim::source_level_union(nonzero);
                    let observed = Observation::blank().with_coverage_claim(claim);
                    assert_eq!(observed.coverage_claim(), Some(&claim));
                }
            }
        }

        mod command {
            use crate::model::task::{ExternalCommand, Observation};

            #[test]
            fn distinguishes_absence_from_the_exact_attached_command() {
                let blank = Observation::blank();
                assert_eq!(blank.command(), None);
                let command = ExternalCommand::new(
                    "cargo".to_owned(),
                    vec!["test".to_owned(), "--exact".to_owned()],
                );
                let observed = blank.with_command(command.clone());
                assert_eq!(observed.command(), Some(&command));
            }
        }

        mod blank {
            use crate::model::task::{Capture, Observation};

            #[test]
            fn creates_empty_captures_without_optional_evidence() {
                let observed = Observation::blank();
                assert_eq!(observed.stdout(), &Capture::empty());
                assert_eq!(observed.stderr(), &Capture::empty());
                assert!(observed.command().is_none());
                assert!(observed.coverage_claim().is_none());
                assert!(observed.mutation_evidence().is_none());
            }
        }

        mod captured {
            use crate::model::task::{Capture, Observation};

            #[test]
            fn retains_distinct_captures_without_attaching_metadata() {
                for (stdout, stderr) in [
                    (Capture::empty(), Capture::empty()),
                    (
                        Capture::new("output", 12).expect("the stdout capture is valid"),
                        Capture::new("error", 5).expect("the stderr capture is valid"),
                    ),
                ] {
                    let observed = Observation::captured(stdout.clone(), stderr.clone());
                    assert_eq!(observed.stdout(), &stdout);
                    assert_eq!(observed.stderr(), &stderr);
                    assert!(observed.command().is_none());
                    assert!(observed.coverage_claim().is_none());
                    assert!(observed.mutation_evidence().is_none());
                }
            }
        }
    }

    mod mutation_failures {
        mod new {
            use super::super::mutation_candidate;
            use crate::model::task::{MutationFailure, MutationFailureKind, MutationFailures};
            use core::iter::once;

            #[test]
            fn retains_the_required_finding_and_every_tail_identity() {
                let first = MutationFailure {
                    candidate: mutation_candidate("required", 2),
                    kind: MutationFailureKind::Unaccounted,
                };
                let surviving = MutationFailure {
                    candidate: mutation_candidate("surviving", 3),
                    kind: MutationFailureKind::Surviving,
                };
                let timed_out = MutationFailure {
                    candidate: mutation_candidate("timed-out", 4),
                    kind: MutationFailureKind::TimedOut,
                };
                for rest in [Vec::new(), vec![timed_out, surviving, first.clone()]] {
                    let expected = once(first.clone()).chain(rest.clone()).collect::<Vec<_>>();
                    let failures = MutationFailures::new(first.clone(), rest);
                    assert_eq!(failures.iter().cloned().collect::<Vec<_>>(), expected);
                }
            }
        }

        mod iter {
            use super::super::mutation_candidate;
            use crate::model::task::{MutationFailure, MutationFailureKind, MutationFailures};
            use core::iter::once;

            #[test]
            fn yields_the_required_first_item_before_the_ordered_tail() {
                let first = MutationFailure {
                    candidate: mutation_candidate("first", 2),
                    kind: MutationFailureKind::Surviving,
                };
                let second = MutationFailure {
                    candidate: mutation_candidate("second", 3),
                    kind: MutationFailureKind::TimedOut,
                };
                for rest in [Vec::new(), vec![second, first.clone()]] {
                    let expected = once(first.clone()).chain(rest.clone()).collect::<Vec<_>>();
                    let failures = MutationFailures::new(first.clone(), rest);
                    assert_eq!(
                        failures.iter().collect::<Vec<_>>(),
                        expected.iter().collect::<Vec<_>>()
                    );
                    assert_eq!(
                        failures.iter().collect::<Vec<_>>(),
                        expected.iter().collect::<Vec<_>>()
                    );
                }
            }
        }
    }

    mod mutation_failure_kind {
        mod name {
            use crate::model::task::MutationFailureKind;

            #[test]
            fn reports_each_stable_failure_name() {
                for (kind, expected) in [
                    (MutationFailureKind::Surviving, "surviving"),
                    (MutationFailureKind::TimedOut, "timed-out"),
                    (MutationFailureKind::Unaccounted, "unaccounted"),
                ] {
                    assert_eq!(kind.name(), expected);
                }
            }
        }
    }

    mod mutation_evidence {
        mod unviable {
            use super::super::mutation_candidate;
            use crate::model::task::MutationEvidence;

            #[test]
            fn preserves_order_duplicates_and_empty_unviable_sets() {
                let first = mutation_candidate("first", 2);
                let second = mutation_candidate("second", 3);
                let unviable = vec![second, first.clone(), first];
                let evidence =
                    MutationEvidence::new(vec![mutation_candidate("caught", 4)], unviable.clone());
                assert_eq!(evidence.unviable(), unviable);
                let empty =
                    MutationEvidence::new(vec![mutation_candidate("caught", 4)], Vec::new());
                assert!(empty.unviable().is_empty());
            }
        }

        mod new {
            use super::super::mutation_candidate;
            use crate::model::task::MutationEvidence;

            #[test]
            fn retains_both_collections_without_reordering_or_deduplication() {
                let caught_candidate = mutation_candidate("caught", 2);
                let unviable_candidate = mutation_candidate("unviable", 4);
                for (caught, unviable) in [
                    (Vec::new(), Vec::new()),
                    (vec![caught_candidate.clone()], Vec::new()),
                    (Vec::new(), vec![unviable_candidate.clone()]),
                    (
                        vec![
                            mutation_candidate("caught-second", 3),
                            caught_candidate.clone(),
                            caught_candidate,
                        ],
                        vec![
                            mutation_candidate("unviable-second", 5),
                            unviable_candidate.clone(),
                            unviable_candidate,
                        ],
                    ),
                ] {
                    let evidence = MutationEvidence::new(caught.clone(), unviable.clone());
                    assert_eq!(evidence.caught(), caught);
                    assert_eq!(evidence.unviable(), unviable);
                }
            }
        }

        mod caught {
            use super::super::mutation_candidate;
            use crate::model::task::MutationEvidence;

            #[test]
            fn preserves_order_duplicates_and_empty_caught_sets() {
                let first = mutation_candidate("first", 2);
                let second = mutation_candidate("second", 3);
                let caught = vec![second, first.clone(), first];
                let evidence =
                    MutationEvidence::new(caught.clone(), vec![mutation_candidate("unviable", 4)]);
                assert_eq!(evidence.caught(), caught);
                let empty =
                    MutationEvidence::new(Vec::new(), vec![mutation_candidate("unviable", 4)]);
                assert!(empty.caught().is_empty());
            }
        }
    }

    /// The fixture repository snapshot.
    fn snapshot() -> RepositorySnapshot {
        let object_id = ObjectId::parse("0123456789abcdef0123456789abcdef01234567")
            .expect("the fixture ID must parse");
        RepositorySnapshot::new(
            AbsolutePath::parse("/home/user/repo").expect("the fixture path must parse"),
            object_id,
            object_id,
            Subdirectory::Root,
            BuildConfiguration {
                target: TargetTriple::parse("aarch64-apple-darwin")
                    .expect("the fixture triple must parse"),
                profile: Profile::Test,
                features: FeatureSelection::Default,
            },
            fixture_cargo_execution_inputs(),
            BTreeSet::new(),
            ToolVersions::new(vec![(
                ToolName::Rustc,
                Version::parse("1.97.0").expect("the fixture version must parse"),
            )])
            .expect("the fixture pins must build"),
        )
        .expect("the fixture snapshot must record")
    }

    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::cli::Mode;
                    use crate::model::contract::TestClass;
                    use crate::model::task::{
                        CoverageClaimMismatch, Error, MutationEvidenceMismatch, SourceLocation,
                        SourcePosition,
                    };

                    #[test]
                    fn renders_a_job_limit_outside_the_ceiling() {
                        assert_eq!(
                            Error::JobLimit { limit: 2048 }.to_string(),
                            "job limit 2048 is outside 1 through 1024"
                        );
                    }

                    #[test]
                    fn renders_a_value_above_its_bound() {
                        assert_eq!(
                            Error::TooLong {
                                domain: "diagnostic length",
                                limit: 1024,
                                length: 1025,
                            }
                            .to_string(),
                            "diagnostic length is 1025, above the limit of 1024"
                        );
                    }

                    #[test]
                    fn renders_an_empty_value() {
                        assert_eq!(
                            Error::Empty {
                                domain: "diagnostic",
                            }
                            .to_string(),
                            "diagnostic must not be empty"
                        );
                    }

                    #[test]
                    fn renders_invalid_source_coordinates() {
                        let start = SourcePosition::new(2, 1).expect("the start must build");
                        let end = SourcePosition::new(1, 1).expect("the end must build");

                        assert_eq!(
                            Error::InvalidSourcePosition { line: 0, column: 1 }.to_string(),
                            "source position 0:1 is outside one through 4294967295"
                        );
                        assert_eq!(
                            SourceLocation::new(start, end)
                                .expect_err("a reversed location must fail")
                                .to_string(),
                            "source location 2:1-1:1 must have its start before its end"
                        );
                    }

                    #[test]
                    fn renders_each_coverage_claim_mismatch() {
                        let cases = [
                            (
                                CoverageClaimMismatch::NonCoverageTask { mode: Mode::Test },
                                "the test task model::double#test cannot carry a coverage claim",
                            ),
                            (
                                CoverageClaimMismatch::MissingFromPassed,
                                "the passing coverage task model::double#test has no coverage claim",
                            ),
                            (
                                CoverageClaimMismatch::MissingFromUncoveredItems,
                                "the uncovered coverage task model::double#test has no coverage claim",
                            ),
                            (
                                CoverageClaimMismatch::UnexpectedForRefusal,
                                "the coverage task model::double#test carried a claim without a coverage verdict",
                            ),
                        ];

                        for (mismatch, expected) in cases {
                            assert_eq!(
                                Error::CoverageClaim {
                                    task: "model::double#test".to_owned(),
                                    mismatch,
                                }
                                .to_string(),
                                expected
                            );
                        }
                    }

                    #[test]
                    fn renders_a_capture_that_claims_fewer_bytes_than_it_kept() {
                        assert_eq!(
                            Error::CaptureShrank {
                                retained: 64,
                                total: 32,
                            }
                            .to_string(),
                            "a capture retained 64 bytes but claims a total of 32"
                        );
                    }

                    #[test]
                    fn renders_a_contract_set_that_names_another_target() {
                        assert_eq!(
                            Error::ForeignContract {
                                target: "model::double".to_owned(),
                                contract: "model::triple".to_owned(),
                                class: TestClass::Unit,
                            }
                            .to_string(),
                            "the unit contract set for model::triple cannot scope a task \
                 targeting model::double"
                        );
                    }

                    #[test]
                    fn renders_a_repeated_task_identity() {
                        assert_eq!(
                            Error::DuplicateTask {
                                task: "model::double#test".to_owned(),
                            }
                            .to_string(),
                            "two outcomes claim the task model::double#test"
                        );
                    }

                    #[test]
                    fn renders_a_task_planned_under_another_mode() {
                        assert_eq!(
                            Error::ForeignMode {
                                summary: Mode::Coverage,
                                task: Mode::Mutation,
                            }
                            .to_string(),
                            "a mutation task cannot appear in a coverage run summary"
                        );
                    }

                    #[test]
                    fn renders_each_mutation_evidence_mismatch() {
                        let cases = [
                            (
                                MutationEvidenceMismatch::NonMutationTask { mode: Mode::Test },
                                "the test task model::double#test cannot carry mutation evidence",
                            ),
                            (
                                MutationEvidenceMismatch::MissingFromVerdict,
                                "the mutation verdict for task model::double#test has no evidence",
                            ),
                            (
                                MutationEvidenceMismatch::UnexpectedForRefusal,
                                "the mutation task model::double#test carried evidence without a mutation verdict",
                            ),
                        ];

                        for (mismatch, expected) in cases {
                            assert_eq!(
                                Error::MutationEvidence {
                                    task: "model::double#test".to_owned(),
                                    mismatch,
                                }
                                .to_string(),
                                expected
                            );
                        }
                    }
                }
            }
        }
    }

    /// The source-coordinate construction contract.
    mod source_coordinates {
        use crate::model::task::{Error, SourceLocation, SourcePosition};

        #[test]
        fn accepts_and_exposes_each_valid_coordinate() {
            let position = SourcePosition::new(7, 9).expect("the position must build");

            assert_eq!((position.line().get(), position.column().get()), (7, 9));
        }

        #[test]
        fn refuses_each_invalid_coordinate_boundary() {
            let maximum = u64::from(u32::MAX);
            let cases = [
                (maximum.wrapping_add(1), 1),
                (1, maximum.wrapping_add(1)),
                (0, 1),
                (1, 0),
            ];

            for (line, column) in cases {
                assert_eq!(
                    SourcePosition::new(line, column),
                    Err(Error::InvalidSourcePosition { line, column })
                );
            }
        }

        #[test]
        fn refuses_equal_and_reversed_locations() {
            let first = SourcePosition::new(1, 1).expect("the first must build");
            let second = SourcePosition::new(1, 2).expect("the second must build");

            for (start, end) in [(first, first), (second, first)] {
                assert_eq!(
                    SourceLocation::new(start, end),
                    Err(Error::InvalidSourceLocation { start, end })
                );
            }
        }
    }

    mod job_limit {
        mod new {
            use crate::model::task::{Error, JobLimit, MAX_JOBS};
            use core::num::NonZeroUsize;

            #[test]
            fn admits_serial_parallel_and_ceiling_counts() {
                for jobs in [1, 8, MAX_JOBS] {
                    let count = NonZeroUsize::new(usize::from(jobs))
                        .expect("the fixture count is positive");
                    let limit = JobLimit::new(count).expect("the fixture limit is admitted");
                    assert_eq!(limit.get(), jobs);
                    assert_eq!(limit.is_serial(), jobs == 1);
                }
            }

            #[test]
            fn preserves_refused_counts_across_both_overflow_boundaries() {
                for jobs in [
                    usize::from(MAX_JOBS).wrapping_add(1),
                    usize::from(u16::MAX),
                    usize::from(u16::MAX).wrapping_add(1),
                    usize::MAX,
                ] {
                    let count = NonZeroUsize::new(jobs).expect("the fixture count is positive");
                    assert_eq!(JobLimit::new(count), Err(Error::JobLimit { limit: jobs }));
                }
            }
        }

        mod is_serial {
            use crate::model::task::{JobLimit, MAX_JOBS};
            use core::num::NonZeroUsize;

            #[test]
            fn distinguishes_one_job_from_both_parallel_bounds() {
                for (jobs, expected) in [(1, true), (2, false), (MAX_JOBS, false)] {
                    let count = NonZeroUsize::new(usize::from(jobs))
                        .expect("the fixture count is positive");
                    let limit = JobLimit::new(count).expect("the fixture limit is admitted");

                    assert_eq!(limit.is_serial(), expected);
                }
            }
        }

        mod get {
            use crate::model::task::{JobLimit, MAX_JOBS};
            use core::num::NonZeroUsize;

            #[test]
            fn returns_both_admitted_count_bounds() {
                for jobs in [1, MAX_JOBS] {
                    let count = NonZeroUsize::new(usize::from(jobs))
                        .expect("the fixture count is positive");
                    let limit = JobLimit::new(count).expect("the fixture limit is admitted");

                    assert_eq!(limit.get(), jobs);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::JobLimit;
                    use core::num::NonZeroUsize;

                    #[test]
                    fn renders_the_limit_as_its_number() {
                        let limit = JobLimit::new(NonZeroUsize::new(8).expect("eight is positive"))
                            .expect("a parallel limit builds");
                        assert_eq!(limit.to_string(), "8");
                    }
                }
            }
        }
    }

    /// The `TaskDiscriminator::name` contract.
    mod task_discriminator_name {
        use crate::model::task::TaskDiscriminator;

        #[test]
        fn names_every_discriminator() {
            assert_eq!(
                [
                    TaskDiscriminator::Test,
                    TaskDiscriminator::CoverageUnit,
                    TaskDiscriminator::CoverageProperty,
                    TaskDiscriminator::MutationUnit,
                    TaskDiscriminator::MutationProperty,
                ]
                .map(TaskDiscriminator::name),
                [
                    "test",
                    "coverage-unit",
                    "coverage-property",
                    "mutation-unit",
                    "mutation-property",
                ]
            );
        }
    }

    mod failed_exit {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::FailedExit;
                    use core::num::NonZeroU8;

                    #[test]
                    fn renders_a_non_zero_status_code() {
                        let exit = FailedExit::Code {
                            code: NonZeroU8::new(101).expect("one hundred one is positive"),
                        };
                        assert_eq!(exit.to_string(), "exit code 101");
                    }

                    #[test]
                    fn renders_a_terminating_signal() {
                        let exit = FailedExit::Signal {
                            signal: NonZeroU8::new(9).expect("nine is positive"),
                        };
                        assert_eq!(exit.to_string(), "signal 9");
                    }
                }
            }
        }
    }

    pub(super) mod terminal_state {
        mod is_passed {
            use crate::failure::FailureClass;
            use crate::model::task::{
                Diagnostic, MutationApplicability, Observation, TaskFailure, TerminalState,
                Withheld,
            };

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture enumerates terminal outcomes"
            )]
            fn cases(observation: Observation) -> [(TerminalState, bool); 6] {
                [
                    (
                        TerminalState::Passed {
                            observation: observation.clone(),
                        },
                        true,
                    ),
                    (
                        TerminalState::Failed {
                            observation,
                            failure: TaskFailure::ZeroTestsSelected,
                        },
                        false,
                    ),
                    (
                        TerminalState::Refused {
                            class: FailureClass::Tooling,
                            detail: Diagnostic::new("runner refusal")
                                .expect("the diagnostic builds"),
                        },
                        false,
                    ),
                    (
                        TerminalState::NotApplicable {
                            reason: MutationApplicability::NoGeneratedMutants,
                        },
                        false,
                    ),
                    (
                        TerminalState::Withheld {
                            reason: Withheld::Cancelled,
                        },
                        false,
                    ),
                    (
                        TerminalState::Withheld {
                            reason: Withheld::Unstarted,
                        },
                        false,
                    ),
                ]
            }

            #[test]
            fn only_the_passed_variant_satisfies_the_requirement() {
                for (state, expected) in cases(Observation::blank()) {
                    assert_eq!(state.is_passed(), expected);
                }
            }
        }

        /// The `TerminalState::name` contract.
        pub(in crate::model::task) mod state_name {
            use super::super::{observation, passed};
            use crate::failure::FailureClass;
            use crate::model::task::{
                Diagnostic, MutationApplicability, TaskFailure, TerminalState, Withheld,
            };

            pub(in crate::model::task) fn exercise() {
                let failed = TerminalState::Failed {
                    observation: observation(),
                    failure: TaskFailure::ZeroTestsSelected,
                };
                let withheld = TerminalState::Withheld {
                    reason: Withheld::Cancelled,
                };
                let not_applicable = TerminalState::NotApplicable {
                    reason: MutationApplicability::NoGeneratedMutants,
                };
                let refused = TerminalState::Refused {
                    class: FailureClass::Tooling,
                    detail: Diagnostic::bounded("fixture refusal"),
                };
                assert_eq!(
                    [
                        passed().state_name(),
                        failed.state_name(),
                        refused.state_name(),
                        not_applicable.state_name(),
                        withheld.state_name(),
                    ],
                    ["passed", "failed", "refused", "not_applicable", "cancelled"]
                );
            }

            #[test]
            fn names_every_terminal_state() {
                exercise();
            }
        }

        /// The `TerminalState::terminal_coverage_claim` contract.
        pub(in crate::model::task) mod terminal_coverage_claim {
            use super::super::{claim, observation};
            use crate::failure::FailureClass;
            use crate::model::task::{
                Diagnostic, MutationApplicability, TaskFailure, TerminalState, Withheld,
            };

            pub(in crate::model::task) fn exercise() {
                let claimed = observation().with_coverage_claim(claim());
                let passed = TerminalState::Passed {
                    observation: claimed.clone(),
                };
                let failed = TerminalState::Failed {
                    observation: claimed,
                    failure: TaskFailure::ZeroTestsSelected,
                };
                let absent = [
                    TerminalState::Refused {
                        class: FailureClass::Tooling,
                        detail: Diagnostic::bounded("fixture refusal"),
                    },
                    TerminalState::NotApplicable {
                        reason: MutationApplicability::NoGeneratedMutants,
                    },
                    TerminalState::Withheld {
                        reason: Withheld::Unstarted,
                    },
                ];

                assert!(passed.terminal_coverage_claim().is_some());
                assert!(failed.terminal_coverage_claim().is_some());
                assert!(
                    absent
                        .iter()
                        .all(|state| state.terminal_coverage_claim().is_none())
                );
            }

            #[test]
            fn projects_claims_only_from_observed_states() {
                exercise();
            }
        }

        /// The `TerminalState::terminal_mutation_evidence` contract.
        pub(in crate::model::task) mod terminal_mutation_evidence {
            use super::super::{mutation_candidate, observation};
            use crate::failure::FailureClass;
            use crate::model::task::{
                Diagnostic, MutationApplicability, MutationEvidence, TaskFailure, TerminalState,
                Withheld,
            };

            pub(in crate::model::task) fn exercise() {
                let observed = observation().with_mutation_evidence(MutationEvidence::new(
                    vec![mutation_candidate("caught", 2)],
                    Vec::new(),
                ));
                let passed = TerminalState::Passed {
                    observation: observed.clone(),
                };
                let failed = TerminalState::Failed {
                    observation: observed,
                    failure: TaskFailure::ZeroTestsSelected,
                };
                let absent = [
                    TerminalState::Refused {
                        class: FailureClass::Tooling,
                        detail: Diagnostic::bounded("fixture refusal"),
                    },
                    TerminalState::NotApplicable {
                        reason: MutationApplicability::NoGeneratedMutants,
                    },
                    TerminalState::Withheld {
                        reason: Withheld::Unstarted,
                    },
                ];

                assert!(passed.terminal_mutation_evidence().is_some());
                assert!(failed.terminal_mutation_evidence().is_some());
                assert!(
                    absent
                        .iter()
                        .all(|state| state.terminal_mutation_evidence().is_none())
                );
            }

            #[test]
            fn projects_evidence_only_from_observed_states() {
                exercise();
            }
        }
    }

    /// The `PendingState::name` contract.
    mod pending_state_name {
        use crate::model::task::PendingState;

        #[test]
        fn names_every_pending_state() {
            assert_eq!(
                [PendingState::Planned, PendingState::Running].map(PendingState::name),
                ["planned", "running"]
            );
        }
    }

    pub(super) mod task_state {
        /// The `TaskState::name` contract.
        pub(in crate::model::task) mod task_state_name {
            use super::super::passed;
            use crate::model::task::{PendingState, TaskState};

            pub(in crate::model::task) fn exercise() {
                assert_eq!(
                    TaskState::Pending(PendingState::Running).task_state_name(),
                    "running"
                );
                assert_eq!(TaskState::Terminal(passed()).task_state_name(), "passed");
            }

            #[test]
            fn names_pending_and_terminal_states() {
                exercise();
            }
        }
    }

    pub(super) mod aggregate_verdict {
        /// The `AggregateVerdict::name` contract.
        pub(in crate::model::task) mod verdict_name {
            use crate::model::task::AggregateVerdict;

            pub(in crate::model::task) fn exercise() {
                assert_eq!(
                    [
                        AggregateVerdict::EmptySelection,
                        AggregateVerdict::NotApplicable,
                        AggregateVerdict::Passed,
                        AggregateVerdict::Failed,
                    ]
                    .map(AggregateVerdict::verdict_name),
                    ["empty_selection", "not_applicable", "passed", "failed"]
                );
            }

            #[test]
            fn names_every_aggregate_verdict() {
                exercise();
            }
        }
    }

    /// The `JobLimit::new` contract.
    /// The `TaskScope::mode` and `TaskScope::discriminator` contracts.
    mod task_scope_mode {
        use super::{contracts, key, test_scope};
        use crate::cli::Mode;
        use crate::model::contract::{Property, Unit};
        use crate::model::task::{TaskDiscriminator, TaskScope};

        #[test]
        fn a_default_scope_is_the_test_mode() {
            let scope = test_scope(&key("double"));
            assert_eq!(scope.mode(), Mode::Test);
            assert_eq!(scope.discriminator(), TaskDiscriminator::Test);
        }

        #[test]
        fn a_unit_coverage_scope_is_the_coverage_mode() {
            let scope = TaskScope::CoverageUnit {
                unit: contracts::<Unit>(&key("double")),
            };
            assert_eq!(scope.mode(), Mode::Coverage);
            assert_eq!(scope.discriminator(), TaskDiscriminator::CoverageUnit);
        }

        #[test]
        fn a_property_coverage_scope_is_the_coverage_mode() {
            let scope = TaskScope::CoverageProperty {
                property: contracts::<Property>(&key("double")),
            };
            assert_eq!(scope.mode(), Mode::Coverage);
            assert_eq!(scope.discriminator(), TaskDiscriminator::CoverageProperty);
        }

        #[test]
        fn the_two_coverage_scopes_of_one_target_have_distinct_discriminators() {
            let function = key("double");
            let unit = TaskScope::CoverageUnit {
                unit: contracts::<Unit>(&function),
            };
            let property = TaskScope::CoverageProperty {
                property: contracts::<Property>(&function),
            };
            assert_ne!(unit.discriminator(), property.discriminator());
        }

        #[test]
        fn a_unit_mutation_scope_is_the_mutation_mode() {
            let scope = TaskScope::MutationUnit {
                unit: contracts::<Unit>(&key("double")),
            };
            assert_eq!(scope.mode(), Mode::Mutation);
            assert_eq!(scope.discriminator(), TaskDiscriminator::MutationUnit);
        }

        #[test]
        fn a_property_mutation_scope_is_the_mutation_mode() {
            let scope = TaskScope::MutationProperty {
                property: contracts::<Property>(&key("double")),
            };
            assert_eq!(scope.mode(), Mode::Mutation);
            assert_eq!(scope.discriminator(), TaskDiscriminator::MutationProperty);
        }

        #[test]
        fn the_two_mutation_classes_have_distinct_discriminators() {
            let function = key("double");
            let unit = TaskScope::MutationUnit {
                unit: contracts::<Unit>(&function),
            };
            let property = TaskScope::MutationProperty {
                property: contracts::<Property>(&function),
            };
            assert_ne!(unit.discriminator(), property.discriminator());
        }
    }

    mod source_position {
        /// The `SourcePosition::new` contract.
        mod new {
            use crate::model::task::{Error, SourcePosition};

            #[test]
            fn accepts_and_retains_both_coordinate_bounds() {
                let greatest = u64::from(u32::MAX);
                let inputs = [(1, 1), (greatest, greatest)];

                let observed = inputs.map(|(line, column)| {
                    SourcePosition::new(line, column)
                        .map(|position| (position.line().get(), position.column().get()))
                });

                assert_eq!(
                    observed,
                    [Ok((1, 1)), Ok((u32::MAX, u32::MAX))],
                    "the position must retain both accepted boundary coordinates"
                );
            }

            #[test]
            fn rejects_and_retains_every_coordinate_boundary_violation() {
                let over = u64::from(u32::MAX).wrapping_add(1);
                let inputs = [(0, 1), (1, 0), (over, 1), (1, over)];

                let observed = inputs.map(|(line, column)| SourcePosition::new(line, column));

                assert_eq!(
                    observed,
                    [
                        Err(Error::InvalidSourcePosition { line: 0, column: 1 }),
                        Err(Error::InvalidSourcePosition { line: 1, column: 0 }),
                        Err(Error::InvalidSourcePosition {
                            line: over,
                            column: 1,
                        }),
                        Err(Error::InvalidSourcePosition {
                            line: 1,
                            column: over,
                        }),
                    ],
                    "each refusal must retain its exact invalid coordinates"
                );
            }
        }

        mod column {
            use crate::model::task::SourcePosition;

            #[test]
            fn returns_minimum_and_maximum_columns_exactly() {
                for column in [1, u32::MAX] {
                    let position =
                        SourcePosition::new(7, u64::from(column)).expect("the position builds");
                    assert_eq!(position.column().get(), column);
                }
            }
        }

        mod line {
            use crate::model::task::SourcePosition;

            #[test]
            fn returns_minimum_and_maximum_lines_exactly() {
                for line in [1, u32::MAX] {
                    let position =
                        SourcePosition::new(u64::from(line), 7).expect("the position builds");
                    assert_eq!(position.line().get(), line);
                }
            }
        }

        mod line_start {
            use crate::model::task::SourcePosition;
            use core::num::NonZeroU32;

            #[test]
            fn retains_line_bounds_at_the_first_column() {
                for line in [NonZeroU32::MIN, NonZeroU32::MAX] {
                    let position = SourcePosition::line_start(line);
                    assert_eq!(position.line(), line);
                    assert_eq!(position.column(), NonZeroU32::MIN);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::SourcePosition;

                    #[test]
                    fn renders_both_one_based_coordinates() {
                        let first =
                            SourcePosition::new(1, 1).expect("the first position must build");
                        let largest = SourcePosition::new(u64::from(u32::MAX), u64::from(u32::MAX))
                            .expect("the largest position must build");

                        assert_eq!(first.to_string(), "1:1");
                        assert_eq!(largest.to_string(), "4294967295:4294967295");
                    }
                }
            }
        }
    }

    mod source_location {
        mod start {
            use crate::model::task::{SourceLocation, SourcePosition};

            #[test]
            fn returns_the_exact_included_endpoint() {
                for (line, column, end_line, end_column) in [
                    (1, 1, 1, 2),
                    (2, 9, 3, 1),
                    (
                        u64::from(u32::MAX),
                        u64::from(u32::MAX) - 1,
                        u64::from(u32::MAX),
                        u64::from(u32::MAX),
                    ),
                ] {
                    let start = SourcePosition::new(line, column).expect("the start builds");
                    let end = SourcePosition::new(end_line, end_column).expect("the end builds");
                    let location = SourceLocation::new(start, end).expect("the location builds");
                    assert_eq!(location.start(), start);
                }
            }
        }

        /// The `SourceLocation::spanning` contract.
        mod spanning {
            use crate::model::task::{SourceLocation, SourcePosition};

            fn location(start: (u64, u64), end: (u64, u64)) -> SourceLocation {
                SourceLocation::new(
                    SourcePosition::new(start.0, start.1).expect("the start must build"),
                    SourcePosition::new(end.0, end.1).expect("the end must build"),
                )
                .expect("the fixture location must build")
            }

            #[test]
            fn covers_both_locations() {
                let first = location((3, 1), (4, 1));
                let second = location((2, 1), (5, 1));

                let spanning = first.spanning(second);

                assert_eq!(spanning, location((2, 1), (5, 1)));
            }

            #[test]
            fn retains_an_outer_first_location() {
                let first = location((2, 1), (5, 1));
                let second = location((3, 1), (4, 1));

                let spanning = first.spanning(second);

                assert_eq!(spanning, first);
            }
        }

        /// The `SourceLocation::new` contract.
        mod new {
            use crate::model::task::{Error, SourceLocation, SourcePosition};

            /// One valid fixture position.
            fn position(line: u64, column: u64) -> SourcePosition {
                SourcePosition::new(line, column).expect("the fixture position must build")
            }

            #[test]
            fn accepts_and_retains_same_line_and_multiple_line_locations() {
                let same_line = (position(7, 3), position(7, 9));
                let multiple_line = (position(7, 9), position(8, 1));
                let inputs = [same_line, multiple_line];

                let observed = inputs.map(|(start, end)| {
                    SourceLocation::new(start, end)
                        .map(|location| (location.start(), location.end()))
                });

                assert_eq!(
                    observed,
                    [Ok(same_line), Ok(multiple_line)],
                    "each location must retain both exact positions"
                );
            }

            #[test]
            fn rejects_and_retains_empty_and_reversed_locations() {
                let point = position(7, 3);
                let empty = (point, point);
                let reversed = (position(8, 1), position(7, 9));
                let inputs = [empty, reversed];

                let observed = inputs.map(|(start, end)| SourceLocation::new(start, end));

                assert_eq!(
                    observed,
                    [
                        Err(Error::InvalidSourceLocation {
                            start: empty.0,
                            end: empty.1,
                        }),
                        Err(Error::InvalidSourceLocation {
                            start: reversed.0,
                            end: reversed.1,
                        }),
                    ],
                    "each refusal must retain its exact invalid bounds"
                );
            }
        }

        mod clipped {
            use crate::model::task::{SourceLocation, SourcePosition};

            fn position(line: u64, column: u64) -> SourcePosition {
                SourcePosition::new(line, column).expect("the fixture position must build")
            }

            fn location(start: (u64, u64), end: (u64, u64)) -> SourceLocation {
                SourceLocation::new(position(start.0, start.1), position(end.0, end.1))
                    .expect("the fixture location must build")
            }

            #[test]
            fn retains_the_exact_overlap() {
                let source = location((2, 1), (5, 1));
                let clipped = source.clipped(position(3, 1), position(6, 1));
                assert_eq!(clipped, Some(location((3, 1), (5, 1))));
            }

            #[test]
            fn retains_the_source_start_inside_wider_bounds() {
                let source = location((2, 1), (5, 1));
                let clipped = source.clipped(position(1, 1), position(4, 1));
                assert_eq!(clipped, Some(location((2, 1), (4, 1))));
            }

            #[test]
            fn rejects_disjoint_bounds() {
                let source = location((2, 1), (3, 1));
                let clipped = source.clipped(position(3, 1), position(4, 1));
                assert_eq!(clipped, None);
            }
        }

        mod end {
            use crate::model::task::{SourceLocation, SourcePosition};

            #[test]
            fn returns_the_exact_excluded_endpoint() {
                for (start_line, start_column, end_line, end_column) in [
                    (1, 1, 1, 2),
                    (2, 9, 3, 1),
                    (1, 1, u64::from(u32::MAX), u64::from(u32::MAX)),
                ] {
                    let start = SourcePosition::new(start_line, start_column)
                        .expect("the start position builds");
                    let end =
                        SourcePosition::new(end_line, end_column).expect("the end position builds");
                    let location = SourceLocation::new(start, end).expect("the location builds");
                    assert_eq!(location.end(), end);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::{SourceLocation, SourcePosition};

                    #[test]
                    fn renders_both_half_open_endpoints() {
                        let start =
                            SourcePosition::new(2, 3).expect("the fixture start must build");
                        let end = SourcePosition::new(4, 5).expect("the fixture end must build");
                        let location = SourceLocation::new(start, end)
                            .expect("the forward location must build");

                        assert_eq!(location.to_string(), "2:3-4:5");
                    }
                }
            }
        }
    }

    mod coverage_dimension {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::{BranchSide, CoverageDimension};

                    #[test]
                    fn renders_each_dimension_and_branch_side() {
                        let dimensions = [
                            (CoverageDimension::Function, "function"),
                            (CoverageDimension::Line, "line"),
                            (CoverageDimension::Region, "region"),
                            (
                                CoverageDimension::Branch {
                                    side: BranchSide::Taken,
                                },
                                "branch taken",
                            ),
                            (
                                CoverageDimension::Branch {
                                    side: BranchSide::NotTaken,
                                },
                                "branch not-taken",
                            ),
                        ];

                        for (dimension, expected) in dimensions {
                            assert_eq!(dimension.to_string(), expected);
                        }
                    }
                }
            }
        }
    }

    pub(super) mod run_summary {
        mod snapshot {
            use super::super::snapshot as repository_snapshot;
            use crate::cli::Mode;
            use crate::model::task::RunSummary;

            #[test]
            fn retains_the_complete_repository_snapshot() {
                let expected = repository_snapshot();
                let summary = RunSummary::from_outcomes(expected.clone(), Mode::Test, Vec::new())
                    .expect("the empty summary is valid");
                assert_eq!(summary.snapshot(), &expected);
            }
        }

        mod outcomes {
            use super::super::{passed, snapshot, task};
            use crate::cli::Mode;
            use crate::model::task::{
                Observation, RunSummary, TaskFailure, TaskOutcome, TerminalState,
            };

            #[test]
            fn returns_exact_outcomes_in_canonical_task_order() {
                let empty = RunSummary::from_outcomes(snapshot(), Mode::Test, Vec::new())
                    .expect("the empty summary is valid");
                assert_eq!(empty.outcomes().count(), 0);
                let first = TaskOutcome {
                    task: task("alpha"),
                    state: passed(),
                };
                let second = TaskOutcome {
                    task: task("zeta"),
                    state: TerminalState::Failed {
                        observation: Observation::blank(),
                        failure: TaskFailure::ZeroTestsSelected,
                    },
                };
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Test,
                    vec![second.clone(), first.clone()],
                )
                .expect("the reversed input is valid");
                assert_eq!(
                    summary.outcomes().cloned().collect::<Vec<_>>(),
                    vec![first, second]
                );
            }
        }

        mod mode {
            use super::super::snapshot;
            use crate::cli::Mode;
            use crate::model::task::RunSummary;

            #[test]
            fn retains_each_verification_mode() {
                for mode in [Mode::Test, Mode::Coverage, Mode::Mutation] {
                    let summary = RunSummary::from_outcomes(snapshot(), mode, Vec::new())
                        .expect("an empty summary admits each mode");
                    assert_eq!(summary.mode(), mode);
                }
            }
        }

        mod count {
            use super::super::{passed, snapshot, task};
            use crate::cli::Mode;
            use crate::model::task::{
                Observation, RunSummary, TaskFailure, TaskOutcome, TerminalState,
            };

            #[test]
            fn counts_every_task_including_failed_outcomes() {
                let empty = RunSummary::from_outcomes(snapshot(), Mode::Test, Vec::new())
                    .expect("the empty summary is valid");
                assert_eq!(empty.count(), 0);
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Test,
                    vec![
                        TaskOutcome {
                            task: task("first"),
                            state: passed(),
                        },
                        TaskOutcome {
                            task: task("second"),
                            state: TerminalState::Failed {
                                observation: Observation::blank(),
                                failure: TaskFailure::ZeroTestsSelected,
                            },
                        },
                    ],
                )
                .expect("the mixed summary is valid");
                assert_eq!(summary.count(), 2);
            }
        }

        /// The `RunSummary::new` and `RunSummary::verdict` contracts.
        pub(in crate::model::task) mod from_outcomes {
            use super::super::{
                claim, contracts, key, mutation_candidate, observation, passed, snapshot, target,
                task,
            };
            use crate::cli::Mode;
            use crate::failure::{ExitStatus, FailureClass, InputStability};
            use crate::model::contract::Unit;
            use crate::model::task::{
                AggregateVerdict, CoverageClaimMismatch, CoverageDimension, Diagnostic, Error,
                FailedExit, MutationApplicability, MutationEvidence, MutationEvidenceMismatch,
                MutationFailure, MutationFailureKind, MutationFailures, Observation, RunSummary,
                SourceLocation, SourcePosition, Task, TaskFailure, TaskOutcome, TaskScope,
                TerminalState, UncoveredItem, UncoveredItems, Withheld,
            };
            use core::num::NonZeroU8;

            /// A failing terminal state carrying a non-zero count.
            fn failed() -> TerminalState {
                TerminalState::Failed {
                    observation: observation(),
                    failure: TaskFailure::ZeroTestsSelected,
                }
            }

            /// One pre-observation failure in the given broad class.
            fn runner_failed(class: FailureClass) -> TerminalState {
                TerminalState::Failed {
                    observation: observation(),
                    failure: TaskFailure::RunnerFailure {
                        class,
                        detail: Diagnostic::bounded("the fixture runner refused"),
                    },
                }
            }

            /// One pre-observation refusal in the given broad class.
            fn refused(class: FailureClass) -> TerminalState {
                TerminalState::Refused {
                    class,
                    detail: Diagnostic::bounded("the fixture runner refused"),
                }
            }

            /// A unit-class coverage task for the given name.
            fn coverage_task(name: &str) -> Task {
                let function = key(name);
                Task::new(
                    target(function.clone()),
                    TaskScope::CoverageUnit {
                        unit: contracts::<Unit>(&function),
                    },
                )
                .expect("a coverage scope naming its own target builds a task")
            }

            /// A unit-class mutation task for the given name.
            fn mutation_task(name: &str) -> Task {
                let function = key(name);
                Task::new(
                    target(function.clone()),
                    TaskScope::MutationUnit {
                        unit: contracts::<Unit>(&function),
                    },
                )
                .expect("a mutation scope naming its own target builds a task")
            }

            /// One observation carrying the canonical source-level union.
            fn claimed() -> Observation {
                observation().with_coverage_claim(claim())
            }

            /// One observation accounting for a caught mutation candidate.
            fn mutation_observed() -> Observation {
                observation().with_mutation_evidence(MutationEvidence::new(
                    vec![mutation_candidate("caught", 2)],
                    Vec::new(),
                ))
            }

            /// One observation accounting for an unviable mutation candidate.
            fn mutation_unviable_observed() -> Observation {
                observation().with_mutation_evidence(MutationEvidence::new(
                    Vec::new(),
                    vec![mutation_candidate("unviable", 2)],
                ))
            }

            /// One mutation-policy failure with the given observation.
            fn mutation_failed(observation: Observation) -> TerminalState {
                TerminalState::Failed {
                    observation,
                    failure: TaskFailure::MutationFailures {
                        findings: Box::new(MutationFailures::new(
                            MutationFailure {
                                candidate: mutation_candidate("surviving", 2),
                                kind: MutationFailureKind::Surviving,
                            },
                            Vec::new(),
                        )),
                    },
                }
            }

            /// One uncovered-items verdict with the given observation.
            fn uncovered(observation: Observation) -> TerminalState {
                let start = SourcePosition::new(3, 1).expect("the start must build");
                let end = SourcePosition::new(4, 1).expect("the end must build");
                TerminalState::Failed {
                    observation,
                    failure: TaskFailure::UncoveredItems {
                        findings: UncoveredItems::new(
                            UncoveredItem {
                                dimension: CoverageDimension::Function,
                                location: SourceLocation::new(start, end)
                                    .expect("the location must build"),
                            },
                            Vec::new(),
                        ),
                    },
                }
            }

            #[test]
            fn accepts_exactly_the_truthful_coverage_states() {
                let states = [
                    TerminalState::Passed {
                        observation: claimed(),
                    },
                    uncovered(claimed()),
                    runner_failed(FailureClass::Tooling),
                    refused(FailureClass::Tooling),
                    TerminalState::Withheld {
                        reason: Withheld::Unstarted,
                    },
                ];
                for (index, state) in states.into_iter().enumerate() {
                    let task = coverage_task(&format!("coverage{index}"));
                    RunSummary::from_outcomes(
                        snapshot(),
                        Mode::Coverage,
                        vec![TaskOutcome { task, state }],
                    )
                    .expect("a truthful coverage state must record");
                }
            }

            #[test]
            fn rejects_every_coverage_claim_mismatch() {
                let cases = [
                    (
                        task("noncoverage"),
                        TerminalState::Passed {
                            observation: claimed(),
                        },
                        Mode::Test,
                        CoverageClaimMismatch::NonCoverageTask { mode: Mode::Test },
                    ),
                    (
                        coverage_task("passed"),
                        passed(),
                        Mode::Coverage,
                        CoverageClaimMismatch::MissingFromPassed,
                    ),
                    (
                        coverage_task("uncovered"),
                        uncovered(observation()),
                        Mode::Coverage,
                        CoverageClaimMismatch::MissingFromUncoveredItems,
                    ),
                    (
                        coverage_task("refused"),
                        TerminalState::Failed {
                            observation: claimed(),
                            failure: TaskFailure::RunnerFailure {
                                class: FailureClass::Tooling,
                                detail: Diagnostic::bounded("the fixture runner refused"),
                            },
                        },
                        Mode::Coverage,
                        CoverageClaimMismatch::UnexpectedForRefusal,
                    ),
                ];

                for (task, state, mode, mismatch) in cases {
                    let name = task.id().to_string();
                    assert_eq!(
                        RunSummary::from_outcomes(
                            snapshot(),
                            mode,
                            vec![TaskOutcome { task, state }]
                        ),
                        Err(Error::CoverageClaim {
                            task: name,
                            mismatch,
                        })
                    );
                }
            }

            #[test]
            fn accepts_exactly_the_truthful_mutation_states() {
                let states = [
                    TerminalState::Passed {
                        observation: mutation_observed(),
                    },
                    mutation_failed(mutation_observed()),
                    mutation_failed(
                        observation()
                            .with_mutation_evidence(MutationEvidence::new(Vec::new(), Vec::new())),
                    ),
                    TerminalState::Passed {
                        observation: mutation_unviable_observed(),
                    },
                    TerminalState::NotApplicable {
                        reason: MutationApplicability::NoGeneratedMutants,
                    },
                    runner_failed(FailureClass::Tooling),
                    refused(FailureClass::Tooling),
                    TerminalState::Withheld {
                        reason: Withheld::Unstarted,
                    },
                ];

                for (index, state) in states.into_iter().enumerate() {
                    let task = mutation_task(&format!("mutation{index}"));
                    RunSummary::from_outcomes(
                        snapshot(),
                        Mode::Mutation,
                        vec![TaskOutcome { task, state }],
                    )
                    .expect("a truthful mutation state must record");
                }
            }

            #[test]
            fn rejects_every_mutation_evidence_mismatch() {
                let cases = [
                    (
                        task("test"),
                        TerminalState::Passed {
                            observation: mutation_observed(),
                        },
                        Mode::Test,
                        MutationEvidenceMismatch::NonMutationTask { mode: Mode::Test },
                    ),
                    (
                        coverage_task("coverage"),
                        TerminalState::Passed {
                            observation: claimed().with_mutation_evidence(MutationEvidence::new(
                                Vec::new(),
                                Vec::new(),
                            )),
                        },
                        Mode::Coverage,
                        MutationEvidenceMismatch::NonMutationTask {
                            mode: Mode::Coverage,
                        },
                    ),
                    (
                        mutation_task("passed"),
                        passed(),
                        Mode::Mutation,
                        MutationEvidenceMismatch::MissingFromVerdict,
                    ),
                    (
                        mutation_task("failed"),
                        mutation_failed(observation()),
                        Mode::Mutation,
                        MutationEvidenceMismatch::MissingFromVerdict,
                    ),
                    (
                        mutation_task("vacuous_passed"),
                        TerminalState::Passed {
                            observation: observation().with_mutation_evidence(
                                MutationEvidence::new(Vec::new(), Vec::new()),
                            ),
                        },
                        Mode::Mutation,
                        MutationEvidenceMismatch::MissingFromVerdict,
                    ),
                    (
                        mutation_task("refused"),
                        TerminalState::Failed {
                            observation: mutation_observed(),
                            failure: TaskFailure::RunnerFailure {
                                class: FailureClass::Tooling,
                                detail: Diagnostic::bounded("the fixture runner refused"),
                            },
                        },
                        Mode::Mutation,
                        MutationEvidenceMismatch::UnexpectedForRefusal,
                    ),
                ];

                for (task, state, mode, mismatch) in cases {
                    let name = task.id().to_string();
                    assert_eq!(
                        RunSummary::from_outcomes(
                            snapshot(),
                            mode,
                            vec![TaskOutcome { task, state }]
                        ),
                        Err(Error::MutationEvidence {
                            task: name,
                            mismatch,
                        })
                    );
                }
            }

            #[test]
            fn renders_every_mutation_evidence_mismatch() {
                let cases = [
                    (
                        MutationEvidenceMismatch::NonMutationTask { mode: Mode::Test },
                        "the test task task cannot carry mutation evidence",
                    ),
                    (
                        MutationEvidenceMismatch::MissingFromVerdict,
                        "the mutation verdict for task task has no evidence",
                    ),
                    (
                        MutationEvidenceMismatch::UnexpectedForRefusal,
                        "the mutation task task carried evidence without a mutation verdict",
                    ),
                ];

                for (mismatch, expected) in cases {
                    let error = Error::MutationEvidence {
                        task: "task".to_owned(),
                        mismatch,
                    };

                    assert_eq!(error.to_string(), expected);
                }
            }

            #[test]
            fn an_empty_plan_reports_an_empty_selection() {
                let summary = RunSummary::from_outcomes(snapshot(), Mode::Test, Vec::new())
                    .expect("an empty plan records");
                assert_eq!(summary.verdict(), AggregateVerdict::EmptySelection);
            }

            #[test]
            fn a_plan_whose_tasks_all_passed_reports_a_pass() {
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Test,
                    vec![TaskOutcome {
                        task: task("double"),
                        state: passed(),
                    }],
                )
                .expect("one passing task records");
                assert_eq!(summary.snapshot().root().to_string(), "/home/user/repo");
                assert_eq!(summary.mode(), Mode::Test);
                assert_eq!(summary.count(), 1);
                assert_eq!(summary.verdict(), AggregateVerdict::Passed);
            }

            #[test]
            fn mutation_tasks_with_no_generated_mutants_report_not_applicable() {
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Mutation,
                    vec![TaskOutcome {
                        task: mutation_task("nodes"),
                        state: TerminalState::NotApplicable {
                            reason: MutationApplicability::NoGeneratedMutants,
                        },
                    }],
                )
                .expect("one proven non-applicable mutation task records");

                assert_eq!(summary.verdict(), AggregateVerdict::NotApplicable);
            }

            #[test]
            fn non_mutation_tasks_cannot_be_not_applicable_to_mutation_generation() {
                let task = task("nodes");
                let result = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Test,
                    vec![TaskOutcome {
                        task,
                        state: TerminalState::NotApplicable {
                            reason: MutationApplicability::NoGeneratedMutants,
                        },
                    }],
                );

                assert_eq!(
                    result,
                    Err(Error::ForeignMode {
                        summary: Mode::Test,
                        task: Mode::Mutation,
                    })
                );
            }

            #[test]
            fn passed_and_non_applicable_mutation_tasks_report_a_pass() {
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Mutation,
                    vec![
                        TaskOutcome {
                            task: mutation_task("double"),
                            state: TerminalState::Passed {
                                observation: mutation_observed(),
                            },
                        },
                        TaskOutcome {
                            task: mutation_task("nodes"),
                            state: TerminalState::NotApplicable {
                                reason: MutationApplicability::NoGeneratedMutants,
                            },
                        },
                    ],
                )
                .expect("applicable and non-applicable mutation tasks record");

                assert_eq!(summary.verdict(), AggregateVerdict::Passed);
            }

            #[test]
            fn one_failing_task_fails_the_aggregate() {
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Test,
                    vec![
                        TaskOutcome {
                            task: task("double"),
                            state: passed(),
                        },
                        TaskOutcome {
                            task: task("triple"),
                            state: failed(),
                        },
                    ],
                )
                .expect("two tasks record");
                assert_eq!(summary.verdict(), AggregateVerdict::Failed);
            }

            #[test]
            fn a_cancelled_task_fails_the_aggregate() {
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Test,
                    vec![TaskOutcome {
                        task: task("double"),
                        state: TerminalState::Withheld {
                            reason: Withheld::Cancelled,
                        },
                    }],
                )
                .expect("one withheld task records");
                assert_eq!(summary.verdict(), AggregateVerdict::Failed);
            }

            #[test]
            fn an_unstarted_task_fails_the_aggregate() {
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Test,
                    vec![TaskOutcome {
                        task: task("double"),
                        state: TerminalState::Withheld {
                            reason: Withheld::Unstarted,
                        },
                    }],
                )
                .expect("one withheld task records");
                assert_eq!(summary.verdict(), AggregateVerdict::Failed);
            }

            #[test]
            fn orders_outcomes_canonically_regardless_of_input_order() {
                let build = |outcomes: Vec<TaskOutcome>| {
                    RunSummary::from_outcomes(snapshot(), Mode::Test, outcomes)
                        .expect("two tasks record")
                };
                let first = TaskOutcome {
                    task: task("alpha"),
                    state: passed(),
                };
                let second = TaskOutcome {
                    task: task("beta"),
                    state: passed(),
                };
                let forward = build(vec![first.clone(), second.clone()]);
                let reversed = build(vec![second, first]);
                assert_eq!(
                    forward.outcomes().collect::<Vec<&TaskOutcome>>(),
                    reversed.outcomes().collect::<Vec<&TaskOutcome>>()
                );
            }

            #[test]
            fn selects_the_first_actual_failure_in_canonical_plan_order() {
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Test,
                    vec![
                        TaskOutcome {
                            task: task("zeta"),
                            state: runner_failed(FailureClass::Internal),
                        },
                        TaskOutcome {
                            task: task("middle"),
                            state: TerminalState::Withheld {
                                reason: Withheld::Cancelled,
                            },
                        },
                        TaskOutcome {
                            task: task("alpha"),
                            state: refused(FailureClass::Tooling),
                        },
                    ],
                )
                .expect("the permuted fixture outcomes must record");

                assert_eq!(summary.first_failure_class(), Some(FailureClass::Tooling));
                assert_eq!(
                    ExitStatus::of_summary(&summary, InputStability::Stable),
                    ExitStatus::Failed(FailureClass::Tooling)
                );
                assert_eq!(
                    ExitStatus::of_summary(&summary, InputStability::Drifted),
                    ExitStatus::Failed(FailureClass::Repository)
                );
            }

            #[test]
            fn withheld_only_work_has_no_actual_failure_class() {
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Test,
                    vec![TaskOutcome {
                        task: task("alpha"),
                        state: TerminalState::Withheld {
                            reason: Withheld::Unstarted,
                        },
                    }],
                )
                .expect("the withheld fixture outcome must record");

                assert_eq!(summary.first_failure_class(), None);
                assert_eq!(
                    ExitStatus::of_summary(&summary, InputStability::Stable),
                    ExitStatus::Failed(FailureClass::Verification)
                );
            }

            #[test]
            fn an_observed_failed_task_supplies_its_failure_class() {
                let summary = RunSummary::from_outcomes(
                    snapshot(),
                    Mode::Test,
                    vec![TaskOutcome {
                        task: task("alpha"),
                        state: runner_failed(FailureClass::Internal),
                    }],
                )
                .expect("the failed fixture outcome must record");

                assert_eq!(summary.first_failure_class(), Some(FailureClass::Internal));
            }

            #[test]
            fn rejects_two_outcomes_for_one_task() {
                assert_eq!(
                    RunSummary::from_outcomes(
                        snapshot(),
                        Mode::Test,
                        vec![
                            TaskOutcome {
                                task: task("double"),
                                state: passed(),
                            },
                            TaskOutcome {
                                task: task("double"),
                                state: failed(),
                            },
                        ],
                    ),
                    Err(Error::DuplicateTask {
                        task: "model::double#test".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_a_task_planned_under_another_mode() {
                let function = key("double");
                let mutation = Task::new(
                    target(function.clone()),
                    TaskScope::MutationUnit {
                        unit: contracts::<Unit>(&function),
                    },
                )
                .expect("a scope naming its own target builds a task");
                assert_eq!(
                    RunSummary::from_outcomes(
                        snapshot(),
                        Mode::Test,
                        vec![TaskOutcome {
                            task: mutation,
                            state: passed(),
                        }],
                    ),
                    Err(Error::ForeignMode {
                        summary: Mode::Test,
                        task: Mode::Mutation,
                    })
                );
            }

            #[test]
            fn a_child_exit_failure_carries_a_non_zero_status() {
                let failure = TaskFailure::ChildExit {
                    exit: FailedExit::Code {
                        code: NonZeroU8::new(101).expect("one hundred and one is positive"),
                    },
                };
                assert_eq!(failure.name(), "child-exit");
            }

            pub(in crate::model::task) fn exercise_constructor_contract() {
                accepts_exactly_the_truthful_coverage_states();
                rejects_every_coverage_claim_mismatch();
                accepts_exactly_the_truthful_mutation_states();
                rejects_every_mutation_evidence_mismatch();
                non_mutation_tasks_cannot_be_not_applicable_to_mutation_generation();
                rejects_two_outcomes_for_one_task();
                rejects_a_task_planned_under_another_mode();
            }

            pub(in crate::model::task) fn exercise_verdict_contract() {
                an_empty_plan_reports_an_empty_selection();
                a_plan_whose_tasks_all_passed_reports_a_pass();
                mutation_tasks_with_no_generated_mutants_report_not_applicable();
                passed_and_non_applicable_mutation_tasks_report_a_pass();
                one_failing_task_fails_the_aggregate();
                a_cancelled_task_fails_the_aggregate();
                an_unstarted_task_fails_the_aggregate();
            }

            pub(in crate::model::task) fn exercise_first_failure_class_contract() {
                selects_the_first_actual_failure_in_canonical_plan_order();
                withheld_only_work_has_no_actual_failure_class();
                an_observed_failed_task_supplies_its_failure_class();
            }
        }

        /// The `RunSummary::first_failure_class` contract.
        mod first_failure_class {
            #[test]
            fn selects_only_observed_failures_in_canonical_order() {
                super::from_outcomes::exercise_first_failure_class_contract();
            }
        }

        /// The `RunSummary::verdict` contract.
        mod verdict {
            #[test]
            fn derives_every_aggregate_disposition() {
                super::from_outcomes::exercise_verdict_contract();
            }
        }
    }
}

/// Property tests for the coverage-evidence constructors, grouped by
/// contract function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "generated fixture values are valid by construction; a panic reports generator drift"
)]
mod proptests {
    mod withheld {
        mod name {
            use crate::model::task::Withheld;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_withholding_name_mappings(
                    (reason, expected) in prop_oneof![
                        Just((Withheld::Cancelled, "cancelled")),
                        Just((Withheld::Unstarted, "unstarted")),
                    ],
                ) {
                    prop_assert_eq!(reason.name(), expected);
                }
            }
        }
    }

    mod uncovered_items {
        /// The `UncoveredItems::new` contract.
        mod new {
            use crate::model::task::{
                CoverageDimension, SourceLocation, SourcePosition, UncoveredItem, UncoveredItems,
            };
            use proptest::collection::vec;
            use proptest::prelude::{prop_assert_eq, proptest};

            /// One uncovered line fixture.
            fn item(line: u32) -> UncoveredItem {
                let start = SourcePosition::new(u64::from(line), 1)
                    .expect("the generated start must build");
                let end =
                    SourcePosition::new(u64::from(line), 2).expect("the generated end must build");
                UncoveredItem {
                    dimension: CoverageDimension::Line,
                    location: SourceLocation::new(start, end)
                        .expect("the generated location must build"),
                }
            }

            proptest! {
                #[test]
                fn always_contains_the_required_head_and_every_tail_item(
                    lines in vec(1..=u32::MAX, 0..16)
                ) {
                    let first = item(1);
                    let rest: Vec<UncoveredItem> = lines.into_iter().map(item).collect();

                    let findings = UncoveredItems::new(first, rest.clone());

                    let expected = [vec![first], rest].concat();

                    prop_assert_eq!(
                        (
                            findings.iter().count(),
                            findings.iter().copied().collect::<Vec<_>>()
                        ),
                        (expected.len(), expected),
                    );
                }
            }
        }

        mod iter {
            use crate::model::task::BranchSide;
            use crate::model::task::{
                CoverageDimension, SourceLocation, SourcePosition, UncoveredItem, UncoveredItems,
            };
            use proptest::prelude::*;

            fn item(line: u32, dimension: CoverageDimension) -> UncoveredItem {
                UncoveredItem {
                    dimension,
                    location: SourceLocation::new(
                        SourcePosition::new(u64::from(line), 1).expect("the start builds"),
                        SourcePosition::new(u64::from(line), 2).expect("the end builds"),
                    )
                    .expect("the location builds"),
                }
            }

            proptest! {
                #[test]
                fn retains_generated_items_in_exact_input_order(
                    first_line in 1..=u32::MAX,
                    rest in prop::collection::vec((1..=u32::MAX, prop_oneof![
                        Just(CoverageDimension::Function), Just(CoverageDimension::Line),
                        Just(CoverageDimension::Region),
                        Just(CoverageDimension::Branch { side: BranchSide::Taken }),
                        Just(CoverageDimension::Branch { side: BranchSide::NotTaken }),
                    ]), 0..32),
                ) {
                    let first = item(first_line, CoverageDimension::Function);
                    let remaining = rest.into_iter().map(|(line, dimension)| item(line, dimension)).collect::<Vec<_>>();
                    let mut expected = vec![first];
                    expected.extend(remaining.clone());
                    let findings = UncoveredItems::new(first, remaining);
                    prop_assert_eq!(findings.iter().copied().collect::<Vec<_>>(), expected);
                }
            }
        }
    }

    mod task_scope {
        mod mode {
            use crate::cli::Mode;
            use crate::model::contract::{
                BinaryKind, ClassTag, ContractPrefix, ContractSet, Property, RunnerBinaryId,
                TestBinaryId, TestId, TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName,
            };
            use crate::model::task::TaskScope;
            use proptest::prelude::*;

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names the generated target key"
            )]
            fn key(name: &str) -> FunctionKey {
                FunctionKey {
                    target: CargoTarget {
                        package: PackageName::parse("rust-test-isolator")
                            .expect("the fixture package parses"),
                        name: TargetName::parse("rust-test-isolator")
                            .expect("the fixture target parses"),
                        kind: TargetKind::Library,
                    },
                    module_path: ModulePath::parse("model").expect("the fixture module must parse"),
                    owner: Owner::Free,
                    name: Identifier::parse(name).expect("the fixture name must parse"),
                }
            }

            fn contracts<Class>(function: &FunctionKey) -> ContractSet<Class>
            where
                Class: ClassTag,
            {
                let contract =
                    Identifier::parse(function.name.text()).expect("the fixture name parses");
                let name = format!(
                    "model::{}::{}::covers_the_contract",
                    Class::CLASS.module_name(),
                    function.name
                );
                ContractSet::new(
                    function.clone(),
                    ContractPrefix::<Class>::new(
                        ModulePath::parse("model").expect("the fixture module must parse"),
                        contract,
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

            proptest! {
                #[test]
                fn maps_every_generated_contract_scope_to_its_mode(name in "[a-z]{1,16}") {
                    let function = key(&name);
                    let unit = contracts::<Unit>(&function);
                    let property = contracts::<Property>(&function);
                    for (scope, expected) in [
                    (TaskScope::TestUnit { unit: unit.clone() }, Mode::Test),
                    (TaskScope::TestUnitAndProperty { unit: unit.clone(), property: property.clone() }, Mode::Test),
                    (TaskScope::CoverageUnit { unit: unit.clone() }, Mode::Coverage),
                    (TaskScope::CoverageProperty { property: property.clone() }, Mode::Coverage),
                    (TaskScope::MutationUnit { unit }, Mode::Mutation),
                    (TaskScope::MutationProperty { property }, Mode::Mutation),
                ] {
                        prop_assert_eq!(scope.mode(), expected);
                    }
                }
            }
        }

        mod discriminator {
            use crate::model::contract::{
                BinaryKind, ClassTag, ContractPrefix, ContractSet, Property, RunnerBinaryId,
                TestBinaryId, TestId, TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName, TargetKind,
                TargetName,
            };
            use crate::model::task::{TaskDiscriminator, TaskScope};
            use proptest::prelude::*;

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names the generated target key"
            )]
            fn key(name: &str) -> FunctionKey {
                FunctionKey {
                    target: CargoTarget {
                        package: PackageName::parse("rust-test-isolator")
                            .expect("the fixture package parses"),
                        name: TargetName::parse("rust-test-isolator")
                            .expect("the fixture target parses"),
                        kind: TargetKind::Library,
                    },
                    module_path: ModulePath::parse("model").expect("the fixture module must parse"),
                    owner: Owner::Free,
                    name: Identifier::parse(name).expect("the fixture name must parse"),
                }
            }

            fn contracts<Class>(function: &FunctionKey) -> ContractSet<Class>
            where
                Class: ClassTag,
            {
                let contract =
                    Identifier::parse(function.name.text()).expect("the fixture name parses");
                let name = format!(
                    "model::{}::{}::covers_the_contract",
                    Class::CLASS.module_name(),
                    function.name
                );
                ContractSet::new(
                    function.clone(),
                    ContractPrefix::<Class>::new(
                        ModulePath::parse("model").expect("the fixture module must parse"),
                        contract,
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

            proptest! {
                #[test]
                fn maps_every_scope_for_generated_contract_targets(name in "[a-z]{1,16}") {
                    let function = key(&name);
                    let unit = contracts::<Unit>(&function);
                    let property = contracts::<Property>(&function);
                    for (scope, expected) in [
                    (TaskScope::TestUnit { unit: unit.clone() }, TaskDiscriminator::Test),
                    (TaskScope::TestUnitAndProperty { unit: unit.clone(), property: property.clone() }, TaskDiscriminator::Test),
                    (TaskScope::CoverageUnit { unit: unit.clone() }, TaskDiscriminator::CoverageUnit),
                    (TaskScope::CoverageProperty { property: property.clone() }, TaskDiscriminator::CoverageProperty),
                    (TaskScope::MutationUnit { unit }, TaskDiscriminator::MutationUnit),
                    (TaskScope::MutationProperty { property }, TaskDiscriminator::MutationProperty),
                ] {
                        prop_assert_eq!(scope.discriminator(), expected);
                    }
                }
            }
        }
    }

    mod task_failure {
        mod name {
            use crate::failure::FailureClass;
            use crate::model::function::{Identifier, PackageName};
            use crate::model::mutation::MutationCandidate;
            use crate::model::repository::RepositoryPath;
            use crate::model::task::{
                CoverageDimension, Diagnostic, FailedExit, MutationFailure, MutationFailureKind,
                MutationFailures, SourceLocation, SourcePosition, TaskFailure, UncoveredItem,
                UncoveredItems,
            };
            use core::num::{NonZeroU8, NonZeroU32};
            use proptest::prelude::*;

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names the exact mutant"
            )]
            fn mutation_candidate(name: &str, line: u64) -> MutationCandidate {
                let function_start =
                    SourcePosition::new(1, 1).expect("the function start must build");
                let function_end = SourcePosition::new(8, 1).expect("the function end must build");
                let mutation_start =
                    SourcePosition::new(line, 5).expect("the mutation start must build");
                let mutation_end =
                    SourcePosition::new(line, 6).expect("the mutation end must build");
                MutationCandidate::new(
                    RepositoryPath::parse("src/lib.rs").expect("the candidate path must parse"),
                    Identifier::parse("double").expect("the candidate function must parse"),
                    SourceLocation::new(function_start, function_end)
                        .expect("the function location must build"),
                    "FnValue".to_owned(),
                    SourceLocation::new(mutation_start, mutation_end)
                        .expect("the mutation location must build"),
                    name.to_owned(),
                    PackageName::parse("rust-test-isolator")
                        .expect("the candidate package must parse"),
                    "0".to_owned(),
                    "-> u64".to_owned(),
                )
            }

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture enumerates verification failures"
            )]
            fn verification_failures(count: NonZeroU32) -> [TaskFailure; 5] {
                let location = SourceLocation::new(
                    SourcePosition::new(1, 1).expect("the start builds"),
                    SourcePosition::new(2, 1).expect("the end builds"),
                )
                .expect("the location builds");
                [
                    TaskFailure::ChildExit {
                        exit: FailedExit::Code {
                            code: NonZeroU8::MIN,
                        },
                    },
                    TaskFailure::ZeroTestsSelected,
                    TaskFailure::SkippedRequiredTests { count },
                    TaskFailure::UncoveredItems {
                        findings: UncoveredItems::new(
                            UncoveredItem {
                                dimension: CoverageDimension::Function,
                                location,
                            },
                            Vec::new(),
                        ),
                    },
                    TaskFailure::MutationFailures {
                        findings: Box::new(MutationFailures::new(
                            MutationFailure {
                                candidate: mutation_candidate("surviving", 2),
                                kind: MutationFailureKind::Surviving,
                            },
                            Vec::new(),
                        )),
                    },
                ]
            }

            proptest! {
                #[test]
                fn names_generated_failure_payloads_exactly(
                    class in prop::sample::select(FailureClass::every().to_vec()),
                    count in 1..=u32::MAX,
                    detail in "[a-z]{1,16}",
                ) {
                    let runner = TaskFailure::RunnerFailure {
                        class, detail: Diagnostic::new(&detail).expect("the diagnostic builds"),
                    };
                    prop_assert_eq!(runner.name(), "runner-failure");
                    let nonzero_count = NonZeroU32::new(count).expect("the generated count is positive");
                    for (failure, expected) in verification_failures(nonzero_count).into_iter().zip([
                        "child-exit", "zero-tests-selected", "skipped-required-tests",
                        "uncovered-items", "mutation-failures",
                    ]) {
                        prop_assert_eq!(failure.name(), expected);
                    }
                }
            }
        }

        mod class {
            use crate::failure::FailureClass;
            use crate::model::function::{Identifier, PackageName};
            use crate::model::mutation::MutationCandidate;
            use crate::model::repository::RepositoryPath;
            use crate::model::task::{
                CoverageDimension, Diagnostic, FailedExit, MutationFailure, MutationFailureKind,
                MutationFailures, SourceLocation, SourcePosition, TaskFailure, UncoveredItem,
                UncoveredItems,
            };
            use core::num::{NonZeroU8, NonZeroU32};
            use proptest::prelude::*;

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names the exact mutant"
            )]
            fn mutation_candidate(name: &str, line: u64) -> MutationCandidate {
                let function_start =
                    SourcePosition::new(1, 1).expect("the function start must build");
                let function_end = SourcePosition::new(8, 1).expect("the function end must build");
                let mutation_start =
                    SourcePosition::new(line, 5).expect("the mutation start must build");
                let mutation_end =
                    SourcePosition::new(line, 6).expect("the mutation end must build");
                MutationCandidate::new(
                    RepositoryPath::parse("src/lib.rs").expect("the candidate path must parse"),
                    Identifier::parse("double").expect("the candidate function must parse"),
                    SourceLocation::new(function_start, function_end)
                        .expect("the function location must build"),
                    "FnValue".to_owned(),
                    SourceLocation::new(mutation_start, mutation_end)
                        .expect("the mutation location must build"),
                    name.to_owned(),
                    PackageName::parse("rust-test-isolator")
                        .expect("the candidate package must parse"),
                    "0".to_owned(),
                    "-> u64".to_owned(),
                )
            }

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture enumerates verification failures"
            )]
            fn verification_failures(count: NonZeroU32) -> [TaskFailure; 5] {
                let location = SourceLocation::new(
                    SourcePosition::new(1, 1).expect("the start builds"),
                    SourcePosition::new(2, 1).expect("the end builds"),
                )
                .expect("the location builds");
                [
                    TaskFailure::ChildExit {
                        exit: FailedExit::Code {
                            code: NonZeroU8::MIN,
                        },
                    },
                    TaskFailure::ZeroTestsSelected,
                    TaskFailure::SkippedRequiredTests { count },
                    TaskFailure::UncoveredItems {
                        findings: UncoveredItems::new(
                            UncoveredItem {
                                dimension: CoverageDimension::Function,
                                location,
                            },
                            Vec::new(),
                        ),
                    },
                    TaskFailure::MutationFailures {
                        findings: Box::new(MutationFailures::new(
                            MutationFailure {
                                candidate: mutation_candidate("surviving", 2),
                                kind: MutationFailureKind::Surviving,
                            },
                            Vec::new(),
                        )),
                    },
                ]
            }

            proptest! {
                #[test]
                fn preserves_generated_runner_classes_and_verification_counts(
                    class in prop::sample::select(FailureClass::every().to_vec()),
                    count in 1..=u32::MAX,
                    detail in "[a-z]{1,16}",
                ) {
                    let runner = TaskFailure::RunnerFailure {
                        class, detail: Diagnostic::new(&detail).expect("the diagnostic builds"),
                    };
                    prop_assert_eq!(runner.class(), class);
                    let nonzero_count = NonZeroU32::new(count).expect("the generated count is positive");
                    for failure in verification_failures(nonzero_count) {
                        prop_assert_eq!(failure.class(), FailureClass::Verification);
                    }
                }
            }
        }
    }

    mod task_discriminator {
        mod name {
            use crate::model::task::TaskDiscriminator;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_discriminator_name_mappings(
                    (discriminator, expected) in prop_oneof![
                        Just((TaskDiscriminator::Test, "test")),
                        Just((TaskDiscriminator::CoverageUnit, "coverage-unit")),
                        Just((TaskDiscriminator::CoverageProperty, "coverage-property")),
                        Just((TaskDiscriminator::MutationUnit, "mutation-unit")),
                        Just((TaskDiscriminator::MutationProperty, "mutation-property")),
                    ],
                ) {
                    prop_assert_eq!(discriminator.name(), expected);
                }
            }
        }
    }

    mod task {
        mod target {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
                ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind,
                TargetName, Visibility,
            };
            use crate::model::repository::RepositoryPath;
            use crate::model::task::{Task, TaskScope};
            use proptest::prelude::*;

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names generated target inputs"
            )]
            fn inputs(name: &str) -> (TargetFunction, TaskScope) {
                let package = PackageName::parse("rust-test-isolator").expect("the package parses");
                let target_name =
                    TargetName::parse("rust-test-isolator").expect("the target parses");
                let module = ModulePath::parse("model").expect("the module parses");
                let identifier = Identifier::parse(name).expect("the generated identifier parses");
                let key = FunctionKey {
                    target: CargoTarget {
                        package: package.clone(),
                        name: target_name.clone(),
                        kind: TargetKind::Library,
                    },
                    module_path: module.clone(),
                    owner: Owner::Free,
                    name: identifier.clone(),
                };
                let target = TargetFunction::new(
                    FunctionId {
                        key: key.clone(),
                        file: RepositoryPath::parse("src/lib.rs").expect("the path parses"),
                        span: SourceRange::new(0, 32).expect("the span builds"),
                    },
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("the fixture target is admitted");
                let unit = ContractSet::new(
                    key,
                    ContractPrefix::<Unit>::new(module, identifier),
                    vec![TestId {
                        binary: TestBinaryId {
                            package,
                            target: target_name,
                            kind: BinaryKind::Library,
                            runner_id: RunnerBinaryId::parse("rust-test-isolator")
                                .expect("the runner ID parses"),
                        },
                        name: TestName::parse(&format!(
                            "model::tests::{name}::covers_the_contract"
                        ))
                        .expect("the test name parses"),
                    }],
                )
                .expect("the unit contract is admitted");
                (target, TaskScope::TestUnit { unit })
            }

            proptest! {
                #[test]
                fn retains_generated_complete_targets(name in "[a-z]{1,16}") {
                    let (expected, scope) = inputs(&name);
                    let request = Task::new(expected.clone(), scope)
                        .expect("the generated scope names its target");
                    prop_assert_eq!(request.target(), &expected);
                }
            }
        }

        mod scope {
            use crate::cli::Mode;
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
                ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind,
                TargetName, Visibility,
            };
            use crate::model::repository::RepositoryPath;
            use crate::model::task::{Task, TaskScope};
            use proptest::prelude::*;

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names generated scope inputs"
            )]
            fn inputs(name: &str) -> (TargetFunction, ContractSet<Unit>) {
                let package = PackageName::parse("rust-test-isolator").expect("the package parses");
                let target_name =
                    TargetName::parse("rust-test-isolator").expect("the target parses");
                let module = ModulePath::parse("model").expect("the module parses");
                let identifier = Identifier::parse(name).expect("the generated identifier parses");
                let key = FunctionKey {
                    target: CargoTarget {
                        package: package.clone(),
                        name: target_name.clone(),
                        kind: TargetKind::Library,
                    },
                    module_path: module.clone(),
                    owner: Owner::Free,
                    name: identifier.clone(),
                };
                let target = TargetFunction::new(
                    FunctionId {
                        key: key.clone(),
                        file: RepositoryPath::parse("src/lib.rs").expect("the path parses"),
                        span: SourceRange::new(0, 32).expect("the span builds"),
                    },
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("the fixture target is admitted");
                let unit = ContractSet::new(
                    key,
                    ContractPrefix::<Unit>::new(module, identifier),
                    vec![TestId {
                        binary: TestBinaryId {
                            package,
                            target: target_name,
                            kind: BinaryKind::Library,
                            runner_id: RunnerBinaryId::parse("rust-test-isolator")
                                .expect("the runner ID parses"),
                        },
                        name: TestName::parse(&format!(
                            "model::tests::{name}::covers_the_contract"
                        ))
                        .expect("the test name parses"),
                    }],
                )
                .expect("the unit contract is admitted");
                (target, unit)
            }

            proptest! {
                #[test]
                fn retains_generated_complete_scopes(
                    name in "[a-z]{1,16}",
                    mode in prop_oneof![Just(Mode::Test), Just(Mode::Coverage), Just(Mode::Mutation)],
                ) {
                    let (target, unit) = inputs(&name);
                    let scope = match mode {
                        Mode::Test => TaskScope::TestUnit { unit },
                        Mode::Coverage => TaskScope::CoverageUnit { unit },
                        Mode::Mutation => TaskScope::MutationUnit { unit },
                    };
                    let request = Task::new(target, scope.clone())
                        .expect("the generated scope names its target");
                    prop_assert_eq!(request.scope(), &scope);
                }
            }
        }

        mod new {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestClass,
                TestId, TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
                ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind,
                TargetName, Visibility,
            };
            use crate::model::repository::RepositoryPath;
            use crate::model::task::{Error, Task, TaskDiscriminator, TaskId, TaskScope};
            use proptest::prelude::*;

            fn inputs(name: &str) -> (TargetFunction, TaskScope) {
                let package = PackageName::parse("rust-test-isolator").expect("the package parses");
                let target_name =
                    TargetName::parse("rust-test-isolator").expect("the target parses");
                let module = ModulePath::parse("model").expect("the module parses");
                let identifier = Identifier::parse(name).expect("the generated identifier parses");
                let key = FunctionKey {
                    target: CargoTarget {
                        package: package.clone(),
                        name: target_name.clone(),
                        kind: TargetKind::Library,
                    },
                    module_path: module.clone(),
                    owner: Owner::Free,
                    name: identifier.clone(),
                };
                let target = TargetFunction::new(
                    FunctionId {
                        key: key.clone(),
                        file: RepositoryPath::parse("src/lib.rs").expect("the path parses"),
                        span: SourceRange::new(0, 32).expect("the span builds"),
                    },
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("the fixture target is admitted");
                let unit = ContractSet::new(
                    key,
                    ContractPrefix::<Unit>::new(module, identifier),
                    vec![TestId {
                        binary: TestBinaryId {
                            package,
                            target: target_name,
                            kind: BinaryKind::Library,
                            runner_id: RunnerBinaryId::parse("rust-test-isolator")
                                .expect("the runner ID parses"),
                        },
                        name: TestName::parse(&format!(
                            "model::tests::{name}::covers_the_contract"
                        ))
                        .expect("the test name parses"),
                    }],
                )
                .expect("the unit contract is admitted");
                (target, TaskScope::TestUnit { unit })
            }

            proptest! {
                #[test]
                fn admits_only_contracts_naming_the_generated_target(
                    name in "[a-z]{1,16}", foreign in any::<bool>(),
                ) {
                    let (target, own_scope) = inputs(&name);
                    let (other, other_scope) = inputs(&format!("foreign_{name}"));
                    let scope = if foreign { other_scope } else { own_scope };
                    let result = Task::new(target.clone(), scope.clone());
                    if foreign {
                        prop_assert_eq!(result, Err(Error::ForeignContract {
                            target: target.key().qualified(),
                            contract: other.key().qualified(), class: TestClass::Unit,
                        }));
                    } else {
                        let request = result.expect("the matching contract is admitted");
                        prop_assert_eq!(request.id(), &TaskId {
                            target: target.key().clone(), discriminator: TaskDiscriminator::Test,
                        });
                        prop_assert_eq!(request.target(), &target);
                        prop_assert_eq!(request.scope(), &scope);
                    }
                }
            }
        }

        mod mode {
            use crate::cli::Mode;
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
                ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind,
                TargetName, Visibility,
            };
            use crate::model::repository::RepositoryPath;
            use crate::model::task::{Task, TaskScope};
            use proptest::prelude::*;

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names generated task setup"
            )]
            fn task(name: &str, mode: Mode) -> Task {
                let package = PackageName::parse("rust-test-isolator").expect("the package parses");
                let target_name =
                    TargetName::parse("rust-test-isolator").expect("the target parses");
                let module = ModulePath::parse("model").expect("the module parses");
                let identifier = Identifier::parse(name).expect("the generated identifier parses");
                let key = FunctionKey {
                    target: CargoTarget {
                        package: package.clone(),
                        name: target_name.clone(),
                        kind: TargetKind::Library,
                    },
                    module_path: module.clone(),
                    owner: Owner::Free,
                    name: identifier.clone(),
                };
                let target = TargetFunction::new(
                    FunctionId {
                        key: key.clone(),
                        file: RepositoryPath::parse("src/lib.rs").expect("the path parses"),
                        span: SourceRange::new(0, 32).expect("the span builds"),
                    },
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("the fixture target is admitted");
                let unit = ContractSet::new(
                    key,
                    ContractPrefix::<Unit>::new(module, identifier),
                    vec![TestId {
                        binary: TestBinaryId {
                            package,
                            target: target_name,
                            kind: BinaryKind::Library,
                            runner_id: RunnerBinaryId::parse("rust-test-isolator")
                                .expect("the runner ID parses"),
                        },
                        name: TestName::parse(&format!(
                            "model::tests::{name}::covers_the_contract"
                        ))
                        .expect("the test name parses"),
                    }],
                )
                .expect("the unit contract is admitted");
                let scope = match mode {
                    Mode::Test => TaskScope::TestUnit { unit },
                    Mode::Coverage => TaskScope::CoverageUnit { unit },
                    Mode::Mutation => TaskScope::MutationUnit { unit },
                };
                Task::new(target, scope).expect("the task is admitted")
            }

            proptest! {
                #[test]
                fn returns_generated_scope_modes(
                    name in "[a-z]{1,16}",
                    mode in prop_oneof![Just(Mode::Test), Just(Mode::Coverage), Just(Mode::Mutation)],
                ) {
                    let request = task(&name, mode);
                    prop_assert_eq!(request.mode(), mode);
                }
            }
        }

        mod id {
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
                ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind,
                TargetName, Visibility,
            };
            use crate::model::repository::RepositoryPath;
            use crate::model::task::{Task, TaskDiscriminator, TaskId, TaskScope};
            use proptest::prelude::*;

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names generated task setup"
            )]
            fn task(name: &str) -> Task {
                let package = PackageName::parse("rust-test-isolator").expect("the package parses");
                let target_name =
                    TargetName::parse("rust-test-isolator").expect("the target parses");
                let module = ModulePath::parse("model").expect("the module parses");
                let identifier = Identifier::parse(name).expect("the generated identifier parses");
                let key = FunctionKey {
                    target: CargoTarget {
                        package: package.clone(),
                        name: target_name.clone(),
                        kind: TargetKind::Library,
                    },
                    module_path: module.clone(),
                    owner: Owner::Free,
                    name: identifier.clone(),
                };
                let target = TargetFunction::new(
                    FunctionId {
                        key: key.clone(),
                        file: RepositoryPath::parse("src/lib.rs").expect("the path parses"),
                        span: SourceRange::new(0, 32).expect("the span builds"),
                    },
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("the fixture target is admitted");
                let unit = ContractSet::new(
                    key,
                    ContractPrefix::<Unit>::new(module, identifier),
                    vec![TestId {
                        binary: TestBinaryId {
                            package,
                            target: target_name,
                            kind: BinaryKind::Library,
                            runner_id: RunnerBinaryId::parse("rust-test-isolator")
                                .expect("the runner ID parses"),
                        },
                        name: TestName::parse(&format!(
                            "model::tests::{name}::covers_the_contract"
                        ))
                        .expect("the test name parses"),
                    }],
                )
                .expect("the unit contract is admitted");
                Task::new(target, TaskScope::TestUnit { unit }).expect("the task is admitted")
            }

            proptest! {
                #[test]
                fn returns_generated_complete_task_identities(name in "[a-z]{1,16}") {
                    let request = task(&name);
                    let expected = TaskId {
                        target: request.target().key().clone(),
                        discriminator: TaskDiscriminator::Test,
                    };
                    prop_assert_eq!(request.id(), &expected);
                }
            }
        }
    }

    mod pending_state {
        mod name {
            use crate::model::task::PendingState;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_pending_state_name_mappings(
                    (state, expected) in prop_oneof![
                        Just((PendingState::Planned, "planned")),
                        Just((PendingState::Running, "running")),
                    ],
                ) {
                    prop_assert_eq!(state.name(), expected);
                }
            }
        }
    }

    mod observation {
        mod with_mutation_evidence {
            use crate::model::task::{
                Capture, CoverageClaim, ExternalCommand, MutationEvidence, Observation,
                tests::mutation_candidate,
            };
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn replaces_generated_outcomes_while_preserving_unrelated_fields(
                    caught_names in prop::collection::vec("[a-z]{1,8}", 0..8),
                    unviable_names in prop::collection::vec("[a-z]{1,8}", 0..8),
                    retained in "[a-z]{0,32}",
                ) {
                    let total = u64::try_from(retained.len()).expect("the generated length fits");
                    let capture = Capture::new(&retained, total).expect("the generated capture is valid");
                    let claim = CoverageClaim::source_level_union(
                        NonZeroUsize::new(1).expect("one is positive"),
                    );
                    let original = Observation::captured(capture, Capture::empty())
                        .with_command(ExternalCommand::new("cargo".to_owned(), Vec::new()))
                        .with_coverage_claim(claim)
                        .with_mutation_evidence(MutationEvidence::new(
                            vec![mutation_candidate("previous", 4)], Vec::new(),
                        ));
                    let caught = caught_names.iter()
                        .map(|name| mutation_candidate(name, 2)).collect::<Vec<_>>();
                    let unviable = unviable_names.iter()
                        .map(|name| mutation_candidate(name, 3)).collect::<Vec<_>>();
                    let replacement = MutationEvidence::new(caught, unviable);
                    let observed = original.clone().with_mutation_evidence(replacement.clone());
                    prop_assert_eq!(observed.mutation_evidence(), Some(&replacement));
                    prop_assert_eq!(observed.command(), original.command());
                    prop_assert_eq!(observed.stdout(), original.stdout());
                    prop_assert_eq!(observed.stderr(), original.stderr());
                    prop_assert_eq!(observed.coverage_claim(), original.coverage_claim());
                }
            }
        }

        mod with_coverage_claim {
            use crate::model::task::{
                Capture, CoverageClaim, ExternalCommand, MutationEvidence, Observation,
            };
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn replaces_generated_claims_while_preserving_unrelated_fields(
                    previous_count in 1..=usize::MAX,
                    replacement_count in 1..=usize::MAX,
                    retained in "[a-z]{0,32}",
                ) {
                    let total = u64::try_from(retained.len()).expect("the generated length fits");
                    let capture = Capture::new(&retained, total).expect("the generated capture is valid");
                    let previous = CoverageClaim::source_level_union(
                        NonZeroUsize::new(previous_count).expect("the previous count is positive"),
                    );
                    let replacement = CoverageClaim::source_level_union(
                        NonZeroUsize::new(replacement_count).expect("the replacement count is positive"),
                    );
                    let original = Observation::captured(capture, Capture::empty())
                        .with_command(ExternalCommand::new("cargo".to_owned(), Vec::new()))
                        .with_mutation_evidence(MutationEvidence::new(Vec::new(), Vec::new()))
                        .with_coverage_claim(previous);
                    let observed = original.clone().with_coverage_claim(replacement);
                    prop_assert_eq!(observed.coverage_claim(), Some(&replacement));
                    prop_assert_eq!(observed.command(), original.command());
                    prop_assert_eq!(observed.stdout(), original.stdout());
                    prop_assert_eq!(observed.stderr(), original.stderr());
                    prop_assert_eq!(observed.mutation_evidence(), original.mutation_evidence());
                }
            }
        }

        mod with_command {
            use crate::model::task::{
                Capture, CoverageClaim, ExternalCommand, MutationEvidence, Observation,
            };
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn replaces_generated_commands_while_preserving_unrelated_fields(
                    program in "[a-z]{0,16}",
                    arguments in prop::collection::vec("[a-z ]{0,12}", 0..8),
                    retained in "[a-z]{0,32}",
                    count in 1..=usize::MAX,
                ) {
                    let total = u64::try_from(retained.len()).expect("the generated length fits");
                    let capture = Capture::new(&retained, total).expect("the generated capture is valid");
                    let claim = CoverageClaim::source_level_union(
                        NonZeroUsize::new(count).expect("the generated count is positive"),
                    );
                    let original = Observation::captured(capture, Capture::empty())
                        .with_coverage_claim(claim)
                        .with_mutation_evidence(MutationEvidence::new(Vec::new(), Vec::new()))
                        .with_command(ExternalCommand::new("previous".to_owned(), Vec::new()));
                    let command = ExternalCommand::new(program, arguments);
                    let observed = original.clone().with_command(command.clone());
                    prop_assert_eq!(observed.command(), Some(&command));
                    prop_assert_eq!(observed.stdout(), original.stdout());
                    prop_assert_eq!(observed.stderr(), original.stderr());
                    prop_assert_eq!(observed.coverage_claim(), original.coverage_claim());
                    prop_assert_eq!(observed.mutation_evidence(), original.mutation_evidence());
                }
            }
        }

        mod stdout {
            use crate::model::task::{Capture, Observation};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_output_capture_without_substituting_stderr(
                    retained in "[a-z]{0,32}",
                    extra in u64::MIN..32,
                ) {
                    let total = u64::try_from(retained.len())
                        .expect("the generated length fits").wrapping_add(extra);
                    let stdout = Capture::new(&retained, total)
                        .expect("the generated stdout capture is valid");
                    let stderr = Capture::new("ERROR", 5)
                        .expect("the distinct stderr fixture is valid");
                    let observed = Observation::captured(stdout.clone(), stderr);
                    prop_assert_eq!(observed.stdout(), &stdout);
                }
            }
        }

        mod stderr {
            use crate::model::task::{Capture, Observation};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_error_capture_without_substituting_stdout(
                    retained in "[a-z]{0,32}",
                    extra in u64::MIN..32,
                ) {
                    let total = u64::try_from(retained.len())
                        .expect("the generated length fits").wrapping_add(extra);
                    let stderr = Capture::new(&retained, total)
                        .expect("the generated stderr capture is valid");
                    let stdout = Capture::new("OUTPUT", 6)
                        .expect("the distinct stdout fixture is valid");
                    let observed = Observation::captured(stdout, stderr.clone());
                    prop_assert_eq!(observed.stderr(), &stderr);
                }
            }
        }

        mod mutation_evidence {
            use crate::model::task::{MutationEvidence, Observation, tests::mutation_candidate};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_optional_evidence_without_losing_candidates(
                    attached in any::<bool>(),
                    caught_names in prop::collection::vec("[a-z]{1,8}", 0..8),
                    unviable_names in prop::collection::vec("[a-z]{1,8}", 0..8),
                ) {
                    let caught = caught_names.iter()
                        .map(|name| mutation_candidate(name, 2)).collect::<Vec<_>>();
                    let unviable = unviable_names.iter()
                        .map(|name| mutation_candidate(name, 3)).collect::<Vec<_>>();
                    let evidence = MutationEvidence::new(caught, unviable);
                    let observed = if attached {
                        Observation::blank().with_mutation_evidence(evidence.clone())
                    } else {
                        Observation::blank()
                    };
                    prop_assert_eq!(observed.mutation_evidence(), attached.then_some(&evidence));
                }
            }
        }

        mod coverage_claim {
            use crate::model::task::{CoverageClaim, Observation};
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_optional_claim_identity(
                    attached in any::<bool>(),
                    count in 1..=usize::MAX,
                ) {
                    let nonzero = NonZeroUsize::new(count)
                        .expect("the generated count is positive");
                    let claim = CoverageClaim::source_level_union(nonzero);
                    let observed = if attached {
                        Observation::blank().with_coverage_claim(claim)
                    } else {
                        Observation::blank()
                    };
                    prop_assert_eq!(observed.coverage_claim(), attached.then_some(&claim));
                }
            }
        }

        mod command {
            use crate::model::task::{ExternalCommand, Observation};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_optional_command_identity(
                    attached in any::<bool>(),
                    program in "[a-z]{0,16}",
                    arguments in prop::collection::vec("[a-z ]{0,12}", 0..8),
                ) {
                    let command = ExternalCommand::new(program, arguments);
                    let observed = if attached {
                        Observation::blank().with_command(command.clone())
                    } else {
                        Observation::blank()
                    };
                    let expected = attached.then_some(&command);
                    prop_assert_eq!(observed.command(), expected);
                }
            }
        }

        mod blank {
            use crate::model::task::{Capture, ExternalCommand, Observation};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn creates_fresh_empty_observations_after_generated_process_evidence(
                    output in "[a-z]{0,32}",
                    program in "[a-z]{1,16}",
                ) {
                    let total = u64::try_from(output.len())
                        .expect("the generated capture length fits");
                    let capture = Capture::new(&output, total)
                        .expect("the generated capture is valid");
                    let command = ExternalCommand::new(program, Vec::new());
                    let previous = Observation::captured(capture.clone(), capture.clone())
                        .with_command(command.clone());
                    let blank = Observation::blank();

                    prop_assert_eq!(blank.stdout(), &Capture::empty());
                    prop_assert_eq!(blank.stderr(), &Capture::empty());
                    prop_assert!(blank.command().is_none());
                    prop_assert!(blank.coverage_claim().is_none());
                    prop_assert!(blank.mutation_evidence().is_none());
                    prop_assert_eq!(previous.stdout(), &capture);
                    prop_assert_eq!(previous.stderr(), &capture);
                    prop_assert_eq!(previous.command(), Some(&command));
                }
            }
        }

        mod captured {
            use crate::model::task::{Capture, Observation};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_independently_generated_capture_values(
                    stdout in "[a-z]{0,32}",
                    stderr in "[A-Z]{0,32}",
                    extra_stdout in u64::MIN..32,
                    extra_stderr in u64::MIN..32,
                ) {
                    let stdout_total = u64::try_from(stdout.len())
                        .expect("the generated stdout length fits").wrapping_add(extra_stdout);
                    let stderr_total = u64::try_from(stderr.len())
                        .expect("the generated stderr length fits").wrapping_add(extra_stderr);
                    let output = Capture::new(&stdout, stdout_total)
                        .expect("the generated stdout capture is valid");
                    let error = Capture::new(&stderr, stderr_total)
                        .expect("the generated stderr capture is valid");
                    let observed = Observation::captured(output.clone(), error.clone());
                    prop_assert_eq!(observed.stdout(), &output);
                    prop_assert_eq!(observed.stderr(), &error);
                    prop_assert!(observed.command().is_none());
                    prop_assert!(observed.coverage_claim().is_none());
                    prop_assert!(observed.mutation_evidence().is_none());
                }
            }
        }
    }

    mod mutation_failures {
        mod new {
            use crate::model::task::{
                MutationFailure, MutationFailureKind, MutationFailures, tests::mutation_candidate,
            };
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_generated_candidate_identities_and_failure_kinds(
                    names in prop::collection::vec(
                        ("[a-z]{1,8}", prop_oneof![
                            Just(MutationFailureKind::Surviving),
                            Just(MutationFailureKind::TimedOut),
                            Just(MutationFailureKind::Unaccounted),
                        ]), 1..8,
                    ),
                ) {
                    let expected = names.iter().map(|(name, kind)| MutationFailure {
                        candidate: mutation_candidate(name, 2),
                        kind: *kind,
                    }).collect::<Vec<_>>();
                    let (first, rest) = expected.split_first()
                        .expect("the generated findings are nonempty");
                    let failures = MutationFailures::new(first.clone(), rest.to_vec());
                    prop_assert_eq!(failures.iter().cloned().collect::<Vec<_>>(), expected);
                }
            }
        }

        mod iter {
            use crate::model::task::{
                MutationFailure, MutationFailureKind, MutationFailures, tests::mutation_candidate,
            };
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn traverses_generated_findings_in_their_original_order(
                    names in prop::collection::vec("[a-z]{1,8}", 1..8),
                ) {
                    let expected = names.iter().map(|name| MutationFailure {
                        candidate: mutation_candidate(name, 2),
                        kind: MutationFailureKind::Unaccounted,
                    }).collect::<Vec<_>>();
                    let (first, rest) = expected.split_first()
                        .expect("the generated findings are nonempty");
                    let failures = MutationFailures::new(first.clone(), rest.to_vec());
                    prop_assert_eq!(failures.iter().collect::<Vec<_>>(), expected.iter().collect::<Vec<_>>());
                }
            }
        }
    }

    mod mutation_failure_kind {
        mod name {
            use crate::model::task::MutationFailureKind;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_failure_name_mappings(
                    (kind, expected) in prop_oneof![
                        Just((MutationFailureKind::Surviving, "surviving")),
                        Just((MutationFailureKind::TimedOut, "timed-out")),
                        Just((MutationFailureKind::Unaccounted, "unaccounted")),
                    ],
                ) {
                    prop_assert_eq!(kind.name(), expected);
                }
            }
        }
    }

    mod mutation_evidence {
        mod unviable {
            use crate::model::task::{MutationEvidence, tests::mutation_candidate};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_unviable_candidates_without_projection(
                    names in prop::collection::vec("[a-z]{1,8}", 0..8),
                ) {
                    let unviable = names.iter()
                        .map(|name| mutation_candidate(name, 2)).collect::<Vec<_>>();
                    let evidence = MutationEvidence::new(
                        vec![mutation_candidate("caught", 4)], unviable.clone(),
                    );
                    prop_assert_eq!(evidence.unviable(), unviable);
                }
            }
        }

        mod new {
            use crate::model::task::{MutationEvidence, tests::mutation_candidate};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_independently_generated_outcome_collections(
                    caught_names in prop::collection::vec("[a-z]{1,8}", 0..8),
                    unviable_names in prop::collection::vec("[a-z]{1,8}", 0..8),
                ) {
                    let caught = caught_names.iter()
                        .map(|name| mutation_candidate(name, 2)).collect::<Vec<_>>();
                    let unviable = unviable_names.iter()
                        .map(|name| mutation_candidate(name, 4)).collect::<Vec<_>>();
                    let evidence = MutationEvidence::new(caught.clone(), unviable.clone());
                    prop_assert_eq!(evidence.caught(), caught);
                    prop_assert_eq!(evidence.unviable(), unviable);
                }
            }
        }

        mod caught {
            use crate::model::task::{MutationEvidence, tests::mutation_candidate};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_caught_candidates_without_projection(
                    names in prop::collection::vec("[a-z]{1,8}", 0..8),
                ) {
                    let caught = names.iter()
                        .map(|name| mutation_candidate(name, 2))
                        .collect::<Vec<_>>();
                    let evidence = MutationEvidence::new(
                        caught.clone(), vec![mutation_candidate("unviable", 4)],
                    );
                    prop_assert_eq!(evidence.caught(), caught);
                }
            }
        }
    }

    mod external_command {
        mod program {
            use crate::model::task::ExternalCommand;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_each_generated_executable_spelling_unchanged(
                    program in prop_oneof![
                        "[a-zA-Z][a-zA-Z0-9_/ .-]{0,32}",
                        "\u{3bb}[a-z]{0,16}",
                    ],
                    arguments in vec(any::<String>(), 0..=12),
                ) {
                    let command = ExternalCommand::new(program.clone(), arguments);

                    prop_assert_eq!(command.program(), program.as_str());
                }
            }
        }

        mod new {
            use crate::model::task::ExternalCommand;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_each_generated_executable_and_argument_vector(
                    program in "[a-z][a-z0-9_/ .-]{0,32}",
                    arguments in vec(any::<String>(), 0..=12),
                ) {
                    let command = ExternalCommand::new(program.clone(), arguments.clone());

                    prop_assert_eq!(command.program(), program.as_str());
                    prop_assert_eq!(command.arguments(), arguments.as_slice());
                }
            }
        }

        mod arguments {
            use crate::model::task::ExternalCommand;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_each_generated_argument_vector_without_changes(
                    program in "[a-z]{1,8}",
                    arguments in vec(any::<String>(), 0..=12),
                ) {
                    let command = ExternalCommand::new(program, arguments.clone());

                    prop_assert_eq!(command.arguments(), arguments.as_slice());
                }
            }
        }
    }

    mod coverage_claim {
        mod source_level_union {
            use crate::model::task::CoverageClaim;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_each_generated_positive_count(count in 1..=usize::MAX) {
                    let nonzero = NonZeroUsize::new(count)
                        .expect("the generated count is positive");
                    let claim = CoverageClaim::source_level_union(nonzero);

                    prop_assert_eq!(claim.generated_function_count(), nonzero);
                }
            }
        }

        mod kind {
            use crate::model::task::CoverageClaim;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn names_the_source_level_union_for_each_positive_count(
                    count in 1..=usize::MAX,
                ) {
                    let nonzero = NonZeroUsize::new(count)
                        .expect("the generated count is positive");
                    let claim = CoverageClaim::source_level_union(nonzero);

                    prop_assert_eq!(claim.kind(), "source-level-union");
                }
            }
        }

        mod generated_function_count {
            use crate::model::task::CoverageClaim;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_each_generated_positive_count(count in 1..=usize::MAX) {
                    let nonzero = NonZeroUsize::new(count)
                        .expect("the generated count is positive");
                    let claim = CoverageClaim::source_level_union(nonzero);

                    prop_assert_eq!(claim.generated_function_count(), nonzero);
                }
            }
        }

        mod boundary {
            use crate::model::task::CoverageClaim;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn names_the_owned_span_for_every_generated_positive_count(
                    count in 1..=usize::MAX,
                ) {
                    let nonzero = NonZeroUsize::new(count)
                        .expect("the generated count is positive");
                    let claim = CoverageClaim::source_level_union(nonzero);

                    prop_assert_eq!(claim.boundary(), "task-target-owned-source-span");
                }
            }
        }
    }

    mod capture {
        mod total_bytes {
            use crate::model::task::Capture;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_produced_totals(
                    text in "[a-z]{0,32}",
                    produced in any::<u64>(),
                ) {
                    let retained_length = u64::try_from(text.len())
                        .expect("the generated retained length must fit");
                    let total = produced.max(retained_length);
                    let capture = Capture::new(&text, total)
                        .expect("the generated capture must build");

                    prop_assert_eq!(capture.total_bytes(), total);
                }
            }
        }

        mod structured {
            use crate::model::task::{Capture, Error};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn admits_generated_documents_and_refuses_shrinking_totals(
                    text in "[a-z]{1,64}",
                    tail in "[a-z]{0,16}",
                ) {
                    let retained = u64::try_from(text.len())
                        .expect("the generated retained length must fit");
                    let extra = u64::try_from(tail.len())
                        .expect("the generated tail length must fit");
                    let total = retained.wrapping_add(extra);
                    let capture = Capture::structured(&text, total)
                        .expect("the generated document must build");

                    prop_assert_eq!(capture.retained(), text.as_str());
                    prop_assert_eq!(capture.total_bytes(), total);
                    prop_assert_eq!(
                        Capture::structured(&text, retained.wrapping_sub(1)),
                        Err(Error::CaptureShrank {
                            retained: text.len(),
                            total: retained.wrapping_sub(1),
                        })
                    );
                }
            }
        }

        mod retained {
            use crate::model::task::Capture;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_retained_text_independently_of_dropped_bytes(
                    text in "[a-z]{0,32}",
                    tail in "[a-z]{0,16}",
                ) {
                    let retained_length = u64::try_from(text.len())
                        .expect("the generated retained length must fit");
                    let dropped_length = u64::try_from(tail.len())
                        .expect("the generated dropped length must fit");
                    let capture = Capture::new(
                        &text, retained_length.wrapping_add(dropped_length)
                    ).expect("the generated capture must build");

                    prop_assert_eq!(capture.retained(), text);
                }
            }
        }

        mod new {
            use crate::model::task::{Capture, Error, MAX_CAPTURE_BYTES};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn admits_generated_captures_and_refuses_both_invalid_bounds(
                    text in "[a-z]{1,64}",
                    tail in "[a-z]{1,16}",
                ) {
                    let retained = u64::try_from(text.len())
                        .expect("the generated retained length must fit");
                    let extra = u64::try_from(tail.len())
                        .expect("the generated tail length must fit");
                    let total = retained.wrapping_add(extra);
                    let capture = Capture::new(&text, total)
                        .expect("the generated capture must build");
                    prop_assert_eq!(capture.retained(), text.as_str());
                    prop_assert_eq!(capture.total_bytes(), total);

                    prop_assert_eq!(
                        Capture::new(&text, retained.wrapping_sub(1)),
                        Err(Error::CaptureShrank {
                            retained: text.len(),
                            total: retained.wrapping_sub(1),
                        })
                    );

                    let length = MAX_CAPTURE_BYTES.wrapping_add(tail.len());
                    let overlong = format!("{}{tail}", "a".repeat(MAX_CAPTURE_BYTES));
                    prop_assert_eq!(
                        Capture::new(&overlong, u64::MAX),
                        Err(Error::TooLong {
                            domain: "capture length",
                            limit: MAX_CAPTURE_BYTES,
                            length,
                        })
                    );
                }
            }
        }

        mod is_truncated {
            use crate::model::task::Capture;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn distinguishes_generated_complete_and_dropped_tail_captures(
                    text in "[a-z]{0,32}",
                    dropped in "[a-z]{1,16}",
                ) {
                    let retained = u64::try_from(text.len())
                        .expect("the generated retained length must fit");
                    let extra = u64::try_from(dropped.len())
                        .expect("the generated dropped length must fit");
                    let complete = Capture::new(&text, retained)
                        .expect("the complete capture must build");
                    let truncated = Capture::new(&text, retained.wrapping_add(extra))
                        .expect("the truncated capture must build");

                    prop_assert!(!complete.is_truncated());
                    prop_assert!(truncated.is_truncated());
                }
            }
        }

        mod empty {
            use crate::model::task::Capture;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn equals_only_generated_zero_length_complete_captures(
                    text in "[a-z]{0,32}",
                ) {
                    let total = u64::try_from(text.len())
                        .expect("the generated length must fit in u64");
                    let generated = Capture::new(&text, total)
                        .expect("the generated complete capture must build");

                    prop_assert_eq!(Capture::empty() == generated, text.is_empty());
                }
            }
        }
    }

    mod uncovered_item {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::{
                        BranchSide, CoverageDimension, SourceLocation, SourcePosition,
                        UncoveredItem,
                    };
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_locations_for_every_dimension(
                            line in 1..=u32::from(u16::MAX),
                            start_column in 1..=u32::from(u16::MAX),
                            width in 1..=u32::from(u16::MAX),
                        ) {
                            let end_column = start_column.wrapping_add(width);
                            let start = SourcePosition::new(
                                u64::from(line), u64::from(start_column)
                            ).expect("the generated start must build");
                            let end = SourcePosition::new(
                                u64::from(line), u64::from(end_column)
                            ).expect("the generated end must build");
                            let location = SourceLocation::new(start, end)
                                .expect("the generated location must build");
                            let cases = [
                                (CoverageDimension::Function, "function"),
                                (CoverageDimension::Line, "line"),
                                (CoverageDimension::Region, "region"),
                                (
                                    CoverageDimension::Branch { side: BranchSide::Taken },
                                    "branch taken",
                                ),
                                (
                                    CoverageDimension::Branch { side: BranchSide::NotTaken },
                                    "branch not-taken",
                                ),
                            ];

                            for (dimension, name) in cases {
                                let item = UncoveredItem { dimension, location };
                                prop_assert_eq!(
                                    item.to_string(),
                                    format!(
                                        "{line}:{start_column}-{line}:{end_column} uncovered {name} count=0"
                                    )
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod task_id {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::function::{
                        CargoTarget, FunctionKey, Identifier, ModulePath, Owner, PackageName,
                        TargetKind, TargetName,
                    };
                    use crate::model::task::{TaskDiscriminator, TaskId};
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_target_names_for_every_discriminator(
                            name in "[a-z]{1,16}",
                        ) {
                            let target = FunctionKey {
                                target: CargoTarget {
                                    package: PackageName::parse("rust-test-isolator")
                                        .expect("the fixture package must parse"),
                                    name: TargetName::parse("rust-test-isolator")
                                        .expect("the fixture target must parse"),
                                    kind: TargetKind::Library,
                                },
                                module_path: ModulePath::parse("model")
                                    .expect("the fixture module must parse"),
                                owner: Owner::Free,
                                name: Identifier::parse(&name)
                                    .expect("the generated function name must parse"),
                            };
                            let cases = [
                                (TaskDiscriminator::Test, "test"),
                                (TaskDiscriminator::CoverageUnit, "coverage-unit"),
                                (TaskDiscriminator::CoverageProperty, "coverage-property"),
                                (TaskDiscriminator::MutationUnit, "mutation-unit"),
                                (TaskDiscriminator::MutationProperty, "mutation-property"),
                            ];

                            for (discriminator, suffix) in cases {
                                let id = TaskId {
                                    target: target.clone(),
                                    discriminator,
                                };
                                prop_assert_eq!(
                                    id.to_string(),
                                    format!("model::{name}#{suffix}")
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod job_limit {
        mod is_serial {
            use crate::model::task::{JobLimit, MAX_JOBS};
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn classifies_generated_serial_and_parallel_limits(
                    (jobs, expected) in prop_oneof![
                        Just((1, true)),
                        (2..=MAX_JOBS).prop_map(|jobs| (jobs, false)),
                    ],
                ) {
                    let count = NonZeroUsize::new(usize::from(jobs))
                        .expect("the generated count is positive");
                    let limit = JobLimit::new(count).expect("the generated limit is admitted");

                    prop_assert_eq!(limit.is_serial(), expected);
                }
            }
        }

        mod new {
            use crate::model::task::{Error, JobLimit, MAX_JOBS};
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn admits_only_generated_counts_within_the_operational_ceiling(
                    jobs in prop_oneof![
                        1..=usize::from(MAX_JOBS),
                        usize::from(MAX_JOBS).wrapping_add(1)..=usize::from(u16::MAX),
                        usize::from(u16::MAX).wrapping_add(1)..=usize::MAX,
                    ],
                ) {
                    let count = NonZeroUsize::new(jobs)
                        .expect("the generated count is positive");
                    let result = JobLimit::new(count);

                    if jobs <= usize::from(MAX_JOBS) {
                        let expected = u16::try_from(jobs)
                            .expect("an admitted count fits the carrier");
                        let limit = result.expect("a count within the ceiling is admitted");
                        prop_assert_eq!(limit.get(), expected);
                    } else {
                        prop_assert_eq!(result, Err(Error::JobLimit { limit: jobs }));
                    }
                }
            }
        }

        mod get {
            use crate::model::task::{JobLimit, MAX_JOBS};
            use core::num::NonZeroUsize;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_each_generated_admitted_count(jobs in 1..=MAX_JOBS) {
                    let count = NonZeroUsize::new(usize::from(jobs))
                        .expect("the generated count is positive");
                    let limit = JobLimit::new(count).expect("the generated limit is admitted");

                    prop_assert_eq!(limit.get(), jobs);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::{JobLimit, MAX_JOBS};
                    use core::num::NonZeroUsize;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_each_generated_valid_limit(jobs in 1..=MAX_JOBS) {
                            let nonzero = NonZeroUsize::new(usize::from(jobs))
                                .expect("the generated job count is positive");
                            let limit = JobLimit::new(nonzero)
                                .expect("the generated limit is within the ceiling");

                            prop_assert_eq!(limit.to_string(), jobs.to_string());
                        }
                    }
                }
            }
        }
    }

    mod failed_exit {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::FailedExit;
                    use core::num::NonZeroU8;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_nonzero_codes_and_signals(number in 1..=u8::MAX) {
                            let value = NonZeroU8::new(number)
                                .expect("the generated exit value is positive");

                            prop_assert_eq!(
                                FailedExit::Code { code: value }.to_string(),
                                format!("exit code {number}")
                            );
                            prop_assert_eq!(
                                FailedExit::Signal { signal: value }.to_string(),
                                format!("signal {number}")
                            );
                        }
                    }
                }
            }
        }
    }

    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::cli::Mode;
                    use crate::model::contract::TestClass;
                    use crate::model::task::{
                        CoverageClaimMismatch, Error, MAX_JOBS, MutationEvidenceMismatch,
                        SourcePosition,
                    };
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_error_details(
                            label in "[a-z]{1,16}",
                            raw_count in any::<u16>(),
                        ) {
                            let count = usize::from(raw_count);
                            let longer = count.wrapping_add(1);
                            let task = format!("{label}#test");
                            let start = SourcePosition::new(2, 1)
                                .expect("the fixture start must build");
                            let end = SourcePosition::new(1, 1)
                                .expect("the fixture end must build");
                            let cases = [
                                (
                                    Error::JobLimit { limit: count },
                                    format!("job limit {count} is outside 1 through {MAX_JOBS}"),
                                ),
                                (
                                    Error::TooLong {
                                        domain: "diagnostic",
                                        limit: count,
                                        length: longer,
                                    },
                                    format!("diagnostic is {longer}, above the limit of {count}"),
                                ),
                                (
                                    Error::Empty { domain: "diagnostic" },
                                    "diagnostic must not be empty".to_owned(),
                                ),
                                (
                                    Error::InvalidSourcePosition {
                                        line: 0,
                                        column: u64::from(raw_count),
                                    },
                                    format!(
                                        "source position 0:{count} is outside one through {}",
                                        u32::MAX
                                    ),
                                ),
                                (
                                    Error::InvalidSourceLocation { start, end },
                                    "source location 2:1-1:1 must have its start before its end"
                                        .to_owned(),
                                ),
                                (
                                    Error::CaptureShrank {
                                        retained: longer,
                                        total: u64::from(raw_count),
                                    },
                                    format!(
                                        "a capture retained {longer} bytes but claims a total of {count}"
                                    ),
                                ),
                                (
                                    Error::ForeignContract {
                                        target: label.clone(),
                                        contract: task.clone(),
                                        class: TestClass::Unit,
                                    },
                                    format!(
                                        "the unit contract set for {task} cannot scope a task targeting {label}"
                                    ),
                                ),
                                (
                                    Error::DuplicateTask { task: task.clone() },
                                    format!("two outcomes claim the task {task}"),
                                ),
                                (
                                    Error::ForeignMode {
                                        summary: Mode::Coverage,
                                        task: Mode::Mutation,
                                    },
                                    "a mutation task cannot appear in a coverage run summary"
                                        .to_owned(),
                                ),
                            ];

                            for (error, expected) in cases {
                                prop_assert_eq!(error.to_string(), expected);
                            }

                            let coverage_cases = [
                                (
                                    CoverageClaimMismatch::NonCoverageTask { mode: Mode::Test },
                                    format!("the test task {task} cannot carry a coverage claim"),
                                ),
                                (
                                    CoverageClaimMismatch::MissingFromPassed,
                                    format!("the passing coverage task {task} has no coverage claim"),
                                ),
                                (
                                    CoverageClaimMismatch::MissingFromUncoveredItems,
                                    format!("the uncovered coverage task {task} has no coverage claim"),
                                ),
                                (
                                    CoverageClaimMismatch::UnexpectedForRefusal,
                                    format!(
                                        "the coverage task {task} carried a claim without a coverage verdict"
                                    ),
                                ),
                            ];
                            for (mismatch, expected) in coverage_cases {
                                prop_assert_eq!(
                                    Error::CoverageClaim {
                                        task: task.clone(),
                                        mismatch,
                                    }
                                    .to_string(),
                                    expected
                                );
                            }

                            let mutation_cases = [
                                (
                                    MutationEvidenceMismatch::NonMutationTask { mode: Mode::Test },
                                    format!("the test task {task} cannot carry mutation evidence"),
                                ),
                                (
                                    MutationEvidenceMismatch::MissingFromVerdict,
                                    format!("the mutation verdict for task {task} has no evidence"),
                                ),
                                (
                                    MutationEvidenceMismatch::UnexpectedForRefusal,
                                    format!(
                                        "the mutation task {task} carried evidence without a mutation verdict"
                                    ),
                                ),
                            ];
                            for (mismatch, expected) in mutation_cases {
                                prop_assert_eq!(
                                    Error::MutationEvidence {
                                        task: task.clone(),
                                        mismatch,
                                    }
                                    .to_string(),
                                    expected
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod coverage_dimension {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::{BranchSide, CoverageDimension};
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_every_dimension_with_generated_branch_order(
                            first_is_taken in any::<bool>(),
                        ) {
                            for (dimension, expected) in [
                                (CoverageDimension::Function, "function"),
                                (CoverageDimension::Line, "line"),
                                (CoverageDimension::Region, "region"),
                            ] {
                                prop_assert_eq!(dimension.to_string(), expected);
                            }
                            for is_taken in [first_is_taken, !first_is_taken] {
                                let side = if is_taken {
                                    BranchSide::Taken
                                } else {
                                    BranchSide::NotTaken
                                };
                                let expected = if is_taken {
                                    "branch taken"
                                } else {
                                    "branch not-taken"
                                };
                                prop_assert_eq!(
                                    CoverageDimension::Branch { side }.to_string(),
                                    expected
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod branch_side {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::BranchSide;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_both_sides_for_generated_order(reverse in any::<bool>()) {
                            let sides = if reverse {
                                [BranchSide::NotTaken, BranchSide::Taken]
                            } else {
                                [BranchSide::Taken, BranchSide::NotTaken]
                            };
                            for side in sides {
                                let expected = match side {
                                    BranchSide::Taken => "taken",
                                    BranchSide::NotTaken => "not-taken",
                                };
                                prop_assert_eq!(side.to_string(), expected);
                            }
                        }
                    }
                }
            }
        }
    }

    mod diagnostic {
        mod text {
            use crate::model::task::{Diagnostic, MAX_DIAGNOSTIC_BYTES};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_each_generated_admitted_text_unchanged(
                    text in prop_oneof![
                        vec(any::<char>(), 1..=64)
                            .prop_map(|characters| characters.into_iter().collect::<String>()),
                        (1..=MAX_DIAGNOSTIC_BYTES)
                            .prop_map(|length| "a".repeat(length)),
                        Just("a".repeat(MAX_DIAGNOSTIC_BYTES)),
                    ],
                ) {
                    let diagnostic = Diagnostic::new(&text)
                        .expect("the generated text is nonempty and within the byte limit");

                    prop_assert_eq!(diagnostic.text(), text.as_str());
                }
            }
        }

        mod new {
            use crate::model::task::{Diagnostic, Error, MAX_DIAGNOSTIC_BYTES};
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn admits_exactly_nonempty_text_within_the_utf8_byte_limit(
                    text in prop_oneof![
                        Just(String::new()),
                        any::<String>(),
                        (MAX_DIAGNOSTIC_BYTES.wrapping_sub(1)
                            ..=MAX_DIAGNOSTIC_BYTES.wrapping_add(1))
                            .prop_map(|length| "a".repeat(length)),
                        vec(
                            any::<char>(),
                            MAX_DIAGNOSTIC_BYTES..=MAX_DIAGNOSTIC_BYTES.wrapping_add(1),
                        ).prop_map(|characters| characters.into_iter().collect::<String>()),
                    ],
                ) {
                    let result = Diagnostic::new(&text);

                    if text.is_empty() {
                        prop_assert_eq!(result, Err(Error::Empty { domain: "diagnostic" }));
                    } else if text.len() > MAX_DIAGNOSTIC_BYTES {
                        prop_assert_eq!(result, Err(Error::TooLong {
                            domain: "diagnostic length",
                            limit: MAX_DIAGNOSTIC_BYTES,
                            length: text.len(),
                        }));
                    } else {
                        let diagnostic = result.expect("the generated text fits the byte limit");
                        prop_assert_eq!(diagnostic.text(), text.as_str());
                    }
                }
            }
        }

        mod bounded {
            use crate::model::task::{Diagnostic, MAX_DIAGNOSTIC_BYTES};
            use core::iter::once;
            use proptest::collection::vec;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_the_longest_complete_utf8_prefix(
                    text in prop_oneof![
                        Just(String::new()),
                        any::<String>(),
                        vec(
                            any::<char>(),
                            MAX_DIAGNOSTIC_BYTES..=MAX_DIAGNOSTIC_BYTES.wrapping_add(1),
                        ).prop_map(|characters| characters.into_iter().collect::<String>()),
                    ],
                ) {
                    let content = if text.is_empty() {
                        "the runner returned no diagnostic"
                    } else {
                        text.as_str()
                    };
                    let end = content.char_indices()
                        .map(|(offset, _)| offset)
                        .chain(once(content.len()))
                        .filter(|offset| *offset <= MAX_DIAGNOSTIC_BYTES)
                        .max()
                        .expect("the first character always starts at byte zero");
                    let expected = content.get(..end)
                        .expect("the selected prefix ends at a character boundary");
                    let diagnostic = Diagnostic::bounded(&text);

                    prop_assert_eq!(diagnostic.text(), expected);
                    prop_assert!(!diagnostic.text().is_empty());
                    prop_assert!(diagnostic.text().len() <= MAX_DIAGNOSTIC_BYTES);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::Diagnostic;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_each_generated_diagnostic_unchanged(
                            text in "[a-z][a-z0-9 ]{0,63}",
                        ) {
                            let diagnostic = Diagnostic::new(&text)
                                .expect("the generated diagnostic must build");

                            prop_assert_eq!(diagnostic.to_string(), text);
                        }
                    }
                }
            }
        }
    }

    mod terminal_state {
        mod is_passed {
            use crate::failure::FailureClass;
            use crate::model::task::Capture;
            use crate::model::task::{
                Diagnostic, MutationApplicability, Observation, TaskFailure, TerminalState,
                Withheld,
            };
            use proptest::prelude::*;

            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture enumerates terminal outcomes"
            )]
            fn cases(observation: Observation) -> [(TerminalState, bool); 6] {
                [
                    (
                        TerminalState::Passed {
                            observation: observation.clone(),
                        },
                        true,
                    ),
                    (
                        TerminalState::Failed {
                            observation,
                            failure: TaskFailure::ZeroTestsSelected,
                        },
                        false,
                    ),
                    (
                        TerminalState::Refused {
                            class: FailureClass::Tooling,
                            detail: Diagnostic::new("runner refusal")
                                .expect("the diagnostic builds"),
                        },
                        false,
                    ),
                    (
                        TerminalState::NotApplicable {
                            reason: MutationApplicability::NoGeneratedMutants,
                        },
                        false,
                    ),
                    (
                        TerminalState::Withheld {
                            reason: Withheld::Cancelled,
                        },
                        false,
                    ),
                    (
                        TerminalState::Withheld {
                            reason: Withheld::Unstarted,
                        },
                        false,
                    ),
                ]
            }

            proptest! {
                #[test]
                fn classifies_all_variants_with_generated_observations(
                    retained in "[a-z]{0,32}",
                ) {
                    let total = u64::try_from(retained.len()).expect("the capture length fits");
                    let capture = Capture::new(&retained, total).expect("the generated capture builds");
                    let observation = Observation::captured(capture.clone(), capture);
                    for (state, expected) in cases(observation) {
                        prop_assert_eq!(state.is_passed(), expected);
                    }
                }
            }
        }

        mod state_name {
            use crate::model::task::tests::terminal_state::state_name::exercise;
            use proptest::prelude::*;

            proptest! {
            #[test]
            fn names_every_state_for_every_generated_rotation(_rotate in any::<bool>()) {
                exercise();
            }
            }
        }

        mod terminal_coverage_claim {
            use crate::model::task::tests::terminal_state::terminal_coverage_claim::exercise;
            use proptest::prelude::*;

            proptest! {
            #[test]
            fn projects_every_claim_carrier_for_every_generated_rotation(_rotate in any::<bool>()) {
                exercise();
            }
            }
        }

        mod terminal_mutation_evidence {
            use crate::model::task::tests::terminal_state::terminal_mutation_evidence::exercise;
            use proptest::prelude::*;

            proptest! {
            #[test]
            fn projects_every_evidence_carrier_for_every_generated_rotation(
                _rotate in any::<bool>()
            ) {
                exercise();
            }
            }
        }
    }

    mod task_state {
        mod task_state_name {
            use crate::model::task::tests::task_state::task_state_name::exercise;
            use proptest::prelude::*;

            proptest! {
            #[test]
            fn names_both_state_families_for_every_generated_rotation(_rotate in any::<bool>()) {
                exercise();
            }
            }
        }
    }

    mod aggregate_verdict {
        mod verdict_name {
            use crate::model::task::tests::aggregate_verdict::verdict_name::exercise;
            use proptest::prelude::*;

            proptest! {
            #[test]
            fn names_every_verdict_for_every_generated_rotation(_rotate in any::<bool>()) {
                exercise();
            }
            }
        }
    }

    mod run_summary {
        mod snapshot {
            use crate::cli::Mode;
            use crate::model::repository::{
                AbsolutePath, BuildConfiguration, FeatureSelection, ObjectId, Profile,
                RepositorySnapshot, Subdirectory, TargetTriple, ToolName, ToolVersions, Version,
                fixture_cargo_execution_inputs,
            };
            use crate::model::task::RunSummary;
            use proptest::prelude::*;
            use std::collections::BTreeSet;

            proptest! {
                #[test]
                fn retains_generated_repository_snapshots(
                    directory in "[a-z]{1,16}",
                    object_text in "[0-9a-f]{40}",
                    mode in prop_oneof![Just(Mode::Test), Just(Mode::Coverage), Just(Mode::Mutation)],
                ) {
                    let object = ObjectId::parse(&object_text).expect("the generated object parses");
                    let expected = RepositorySnapshot::new(
                        AbsolutePath::parse(&format!("/home/user/{directory}")).expect("the root parses"),
                        object, object, Subdirectory::Root,
                        BuildConfiguration {
                            target: TargetTriple::parse("aarch64-apple-darwin").expect("the triple parses"),
                            profile: Profile::Test, features: FeatureSelection::Default,
                        }, fixture_cargo_execution_inputs(), BTreeSet::new(),
                        ToolVersions::new(vec![(ToolName::Rustc,
                            Version::parse("1.97.0").expect("the compiler version parses"))])
                            .expect("the compiler pin is admitted"),
                    ).expect("the generated snapshot is admitted");
                    let summary = RunSummary::from_outcomes(expected.clone(), mode, Vec::new())
                        .expect("the empty summary is valid");
                    prop_assert_eq!(summary.snapshot(), &expected);
                }
            }
        }

        mod outcomes {
            use crate::cli::Mode;
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
                ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind,
                TargetName, Visibility,
            };
            use crate::model::repository::{
                AbsolutePath, BuildConfiguration, FeatureSelection, ObjectId, Profile,
                RepositoryPath, RepositorySnapshot, Subdirectory, TargetTriple, ToolName,
                ToolVersions, Version, fixture_cargo_execution_inputs,
            };
            use crate::model::task::{
                Observation, RunSummary, Task, TaskFailure, TaskOutcome, TaskScope, TerminalState,
            };
            use proptest::prelude::*;
            use std::collections::BTreeSet;

            /// One private unit-only task fixture with a distinct identity.
            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names the generated task setup"
            )]
            fn task(name: &str) -> Task {
                let package = PackageName::parse("rust-test-isolator").expect("the package parses");
                let target_name =
                    TargetName::parse("rust-test-isolator").expect("the target parses");
                let module = ModulePath::parse("model").expect("the module parses");
                let identifier = Identifier::parse(name).expect("the generated identifier parses");
                let key = FunctionKey {
                    target: CargoTarget {
                        package: package.clone(),
                        name: target_name.clone(),
                        kind: TargetKind::Library,
                    },
                    module_path: module.clone(),
                    owner: Owner::Free,
                    name: identifier.clone(),
                };
                let target = TargetFunction::new(
                    FunctionId {
                        key: key.clone(),
                        file: RepositoryPath::parse("src/lib.rs").expect("the path parses"),
                        span: SourceRange::new(0, 32).expect("the span builds"),
                    },
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("the fixture target is admitted");
                let unit = ContractSet::new(
                    key,
                    ContractPrefix::<Unit>::new(module, identifier),
                    vec![TestId {
                        binary: TestBinaryId {
                            package,
                            target: target_name,
                            kind: BinaryKind::Library,
                            runner_id: RunnerBinaryId::parse("rust-test-isolator")
                                .expect("the runner ID parses"),
                        },
                        name: TestName::parse(&format!(
                            "model::tests::{name}::covers_the_contract"
                        ))
                        .expect("the test name parses"),
                    }],
                )
                .expect("the unit contract is admitted");
                Task::new(target, TaskScope::TestUnit { unit }).expect("the task is admitted")
            }

            /// One private repository snapshot fixture for outcome summaries.
            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names the summary snapshot setup"
            )]
            fn snapshot() -> RepositorySnapshot {
                let object = ObjectId::parse("0123456789abcdef0123456789abcdef01234567")
                    .expect("the object ID parses");
                RepositorySnapshot::new(
                    AbsolutePath::parse("/home/user/repo").expect("the root parses"),
                    object,
                    object,
                    Subdirectory::Root,
                    BuildConfiguration {
                        target: TargetTriple::parse("aarch64-apple-darwin")
                            .expect("the triple parses"),
                        profile: Profile::Test,
                        features: FeatureSelection::Default,
                    },
                    fixture_cargo_execution_inputs(),
                    BTreeSet::new(),
                    ToolVersions::new(vec![(
                        ToolName::Rustc,
                        Version::parse("1.97.0").expect("the compiler version parses"),
                    )])
                    .expect("the compiler pin is admitted"),
                )
                .expect("the snapshot is admitted")
            }

            proptest! {
                #[test]
                fn returns_generated_outcomes_in_canonical_order(
                    passing in prop::collection::vec(any::<bool>(), 0..32),
                ) {
                    let mut expected = passing.iter().enumerate().map(|(index, success)| {
                        let state = if *success {
                            TerminalState::Passed { observation: Observation::blank() }
                        } else {
                            TerminalState::Failed { observation: Observation::blank(), failure: TaskFailure::ZeroTestsSelected }
                        };
                        TaskOutcome { task: task(&format!("function_{index}")), state }
                    }).collect::<Vec<_>>();
                    expected.sort_by_key(|outcome| outcome.task.id().clone());
                    let mut reversed = expected.clone();
                    reversed.reverse();
                    let summary = RunSummary::from_outcomes(snapshot(), Mode::Test, reversed)
                        .expect("the generated summary is admitted");
                    prop_assert_eq!(summary.outcomes().cloned().collect::<Vec<_>>(), expected);
                }
            }
        }

        mod mode {
            use crate::cli::Mode;
            use crate::model::repository::{
                AbsolutePath, BuildConfiguration, FeatureSelection, ObjectId, Profile,
                RepositorySnapshot, Subdirectory, TargetTriple, ToolName, ToolVersions, Version,
                fixture_cargo_execution_inputs,
            };
            use crate::model::task::RunSummary;
            use proptest::prelude::*;
            use std::collections::BTreeSet;

            proptest! {
                #[test]
                fn retains_generated_verification_modes(
                    mode in prop_oneof![Just(Mode::Test), Just(Mode::Coverage), Just(Mode::Mutation)],
                ) {
                    let object = ObjectId::parse("0123456789abcdef0123456789abcdef01234567")
                        .expect("the object ID parses");
                    let snapshot = RepositorySnapshot::new(
                        AbsolutePath::parse("/home/user/repo").expect("the root parses"),
                        object, object, Subdirectory::Root,
                        BuildConfiguration {
                            target: TargetTriple::parse("aarch64-apple-darwin").expect("the triple parses"),
                            profile: Profile::Test, features: FeatureSelection::Default,
                        }, fixture_cargo_execution_inputs(), BTreeSet::new(),
                        ToolVersions::new(vec![(ToolName::Rustc,
                            Version::parse("1.97.0").expect("the compiler version parses"))])
                            .expect("the compiler pin is admitted"),
                    ).expect("the snapshot is admitted");
                    let summary = RunSummary::from_outcomes(snapshot, mode, Vec::new())
                        .expect("an empty summary admits the generated mode");
                    prop_assert_eq!(summary.mode(), mode);
                }
            }
        }

        mod count {
            use crate::cli::Mode;
            use crate::model::contract::{
                BinaryKind, ContractPrefix, ContractSet, RunnerBinaryId, TestBinaryId, TestId,
                TestName, Unit,
            };
            use crate::model::function::{
                CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier,
                ModulePath, Owner, PackageName, SourceRange, TargetFunction, TargetKind,
                TargetName, Visibility,
            };
            use crate::model::repository::{
                AbsolutePath, BuildConfiguration, FeatureSelection, ObjectId, Profile,
                RepositoryPath, RepositorySnapshot, Subdirectory, TargetTriple, ToolName,
                ToolVersions, Version, fixture_cargo_execution_inputs,
            };
            use crate::model::task::{
                Observation, RunSummary, Task, TaskFailure, TaskOutcome, TaskScope, TerminalState,
            };
            use proptest::prelude::*;
            use std::collections::BTreeSet;

            /// One private unit-only task fixture with a distinct identity.
            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names the generated task setup"
            )]
            fn task(name: &str) -> Task {
                let package = PackageName::parse("rust-test-isolator").expect("the package parses");
                let target_name =
                    TargetName::parse("rust-test-isolator").expect("the target parses");
                let module = ModulePath::parse("model").expect("the module parses");
                let identifier = Identifier::parse(name).expect("the generated identifier parses");
                let key = FunctionKey {
                    target: CargoTarget {
                        package: package.clone(),
                        name: target_name.clone(),
                        kind: TargetKind::Library,
                    },
                    module_path: module.clone(),
                    owner: Owner::Free,
                    name: identifier.clone(),
                };
                let target = TargetFunction::new(
                    FunctionId {
                        key: key.clone(),
                        file: RepositoryPath::parse("src/lib.rs").expect("the path parses"),
                        span: SourceRange::new(0, 32).expect("the span builds"),
                    },
                    Visibility::PublicContract,
                    ExplicitInputs::Present,
                    &CfgActivity::Active,
                )
                .expect("the fixture target is admitted");
                let unit = ContractSet::new(
                    key,
                    ContractPrefix::<Unit>::new(module, identifier),
                    vec![TestId {
                        binary: TestBinaryId {
                            package,
                            target: target_name,
                            kind: BinaryKind::Library,
                            runner_id: RunnerBinaryId::parse("rust-test-isolator")
                                .expect("the runner ID parses"),
                        },
                        name: TestName::parse(&format!(
                            "model::tests::{name}::covers_the_contract"
                        ))
                        .expect("the test name parses"),
                    }],
                )
                .expect("the unit contract is admitted");
                Task::new(target, TaskScope::TestUnit { unit }).expect("the task is admitted")
            }

            /// One private repository snapshot fixture for count summaries.
            #[expect(
                clippy::single_call_fn,
                reason = "the private fixture names the summary snapshot setup"
            )]
            fn snapshot() -> RepositorySnapshot {
                let object = ObjectId::parse("0123456789abcdef0123456789abcdef01234567")
                    .expect("the object ID parses");
                RepositorySnapshot::new(
                    AbsolutePath::parse("/home/user/repo").expect("the root parses"),
                    object,
                    object,
                    Subdirectory::Root,
                    BuildConfiguration {
                        target: TargetTriple::parse("aarch64-apple-darwin")
                            .expect("the triple parses"),
                        profile: Profile::Test,
                        features: FeatureSelection::Default,
                    },
                    fixture_cargo_execution_inputs(),
                    BTreeSet::new(),
                    ToolVersions::new(vec![(
                        ToolName::Rustc,
                        Version::parse("1.97.0").expect("the compiler version parses"),
                    )])
                    .expect("the compiler pin is admitted"),
                )
                .expect("the snapshot is admitted")
            }

            proptest! {
                #[test]
                fn counts_generated_unique_tasks_regardless_of_terminal_result(
                    passing in prop::collection::vec(any::<bool>(), 0..32),
                ) {
                    let outcomes = passing.iter().enumerate().map(|(index, success)| {
                        let state = if *success {
                            TerminalState::Passed { observation: Observation::blank() }
                        } else {
                            TerminalState::Failed { observation: Observation::blank(), failure: TaskFailure::ZeroTestsSelected }
                        };
                        TaskOutcome { task: task(&format!("function_{index}")), state }
                    }).collect::<Vec<_>>();
                    let summary = RunSummary::from_outcomes(snapshot(), Mode::Test, outcomes)
                        .expect("the generated summary is admitted");
                    prop_assert_eq!(summary.count(), passing.len());
                }
            }
        }

        mod from_outcomes {
            use crate::model::task::tests::run_summary::from_outcomes::exercise_constructor_contract;
            use proptest::prelude::*;

            proptest! {
            #[test]
            fn enforces_every_summary_invariant_for_every_generated_rotation(_rotate in any::<bool>()) {
                exercise_constructor_contract();
            }
            }
        }

        mod first_failure_class {
            use crate::model::task::tests::run_summary::from_outcomes::exercise_first_failure_class_contract;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn selects_every_failure_shape_for_every_generated_rotation(_rotate in any::<bool>()) {
                    exercise_first_failure_class_contract();
                }
            }
        }

        mod verdict {
            use crate::model::task::tests::run_summary::from_outcomes::exercise_verdict_contract;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn derives_every_disposition_for_every_generated_rotation(_rotate in any::<bool>()) {
                    exercise_verdict_contract();
                }
            }
        }
    }

    mod source_position {
        /// The `SourcePosition::new` contract.
        mod new {
            use crate::model::task::{Error, SourcePosition};
            use proptest::prelude::{prop_assert_eq, prop_oneof, proptest};

            proptest! {
                #[test]
                fn preserves_every_positive_coordinate(line in 1..=u32::MAX, column in 1..=u32::MAX) {
                    let position = SourcePosition::new(u64::from(line), u64::from(column))
                        .expect("every positive u32 coordinate must build");

                    let observed = (position.line().get(), position.column().get());

                    prop_assert_eq!(observed, (line, column));
                }

                #[test]
                fn rejects_every_coordinate_outside_the_carrier(
                    (line, column) in prop_oneof![
                        (u64::MIN..=u64::MIN, 1..=u64::from(u32::MAX)),
                        (1..=u64::from(u32::MAX), u64::MIN..=u64::MIN),
                        ((u64::from(u32::MAX) + 1)..=u64::MAX, 1..=u64::from(u32::MAX)),
                        (1..=u64::from(u32::MAX), (u64::from(u32::MAX) + 1)..=u64::MAX),
                    ]
                ) {
                    let error = SourcePosition::new(line, column)
                        .expect_err("every coordinate outside non-zero u32 must be refused");

                    prop_assert_eq!(error, Error::InvalidSourcePosition { line, column });
                }
            }
        }

        mod column {
            use crate::model::task::SourcePosition;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_columns_independently_of_the_line(
                    line in 1..=u32::MAX,
                    column in 1..=u32::MAX,
                ) {
                    let position = SourcePosition::new(u64::from(line), u64::from(column))
                        .expect("the generated position builds");
                    prop_assert_eq!(position.column().get(), column);
                }
            }
        }

        mod line {
            use crate::model::task::SourcePosition;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_lines_independently_of_the_column(
                    line in 1..=u32::MAX,
                    column in 1..=u32::MAX,
                ) {
                    let position = SourcePosition::new(u64::from(line), u64::from(column))
                        .expect("the generated position builds");
                    prop_assert_eq!(position.line().get(), line);
                }
            }
        }

        mod line_start {
            use crate::model::task::SourcePosition;
            use core::num::NonZeroU32;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn places_generated_lines_at_the_first_column(
                    line in 1..=u32::MAX,
                ) {
                    let nonzero_line = NonZeroU32::new(line).expect("the generated line is positive");
                    let position = SourcePosition::line_start(nonzero_line);
                    prop_assert_eq!(position.line(), nonzero_line);
                    prop_assert_eq!(position.column(), NonZeroU32::MIN);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::SourcePosition;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_positive_coordinates(
                            line in 1..=u32::MAX,
                            column in 1..=u32::MAX,
                        ) {
                            let position = SourcePosition::new(
                                u64::from(line), u64::from(column)
                            ).expect("the generated position must build");

                            prop_assert_eq!(
                                position.to_string(),
                                format!("{line}:{column}")
                            );
                        }
                    }
                }
            }
        }
    }

    mod source_location {
        mod start {
            use crate::model::task::{SourceLocation, SourcePosition};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_included_endpoints(
                    line in 1..=u32::MAX,
                    column in 1..u32::MAX,
                ) {
                    let start = SourcePosition::new(u64::from(line), u64::from(column))
                        .expect("the generated start builds");
                    let end = SourcePosition::new(u64::from(line), u64::from(column.wrapping_add(1)))
                        .expect("the generated end builds");
                    let location = SourceLocation::new(start, end)
                        .expect("the generated location builds");
                    prop_assert_eq!(location.start(), start);
                }
            }
        }

        mod spanning {
            use crate::model::task::{SourceLocation, SourcePosition};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_the_exact_generated_enclosing_location(
                    first_line in 1..=u32::from(u16::MAX),
                    first_width in 1..=u32::from(u16::MAX),
                    second_line in 1..=u32::from(u16::MAX),
                    second_width in 1..=u32::from(u16::MAX),
                ) {
                    let first_start = SourcePosition::new(u64::from(first_line), 1)
                        .expect("the first start builds");
                    let first_end = SourcePosition::new(u64::from(first_line.wrapping_add(first_width)), 1)
                        .expect("the first end builds");
                    let second_start = SourcePosition::new(u64::from(second_line), 1)
                        .expect("the second start builds");
                    let second_end = SourcePosition::new(u64::from(second_line.wrapping_add(second_width)), 1)
                        .expect("the second end builds");
                    let first = SourceLocation::new(first_start, first_end)
                        .expect("the first location builds");
                    let second = SourceLocation::new(second_start, second_end)
                        .expect("the second location builds");
                    let expected = SourceLocation::new(
                        first_start.min(second_start), first_end.max(second_end),
                    ).expect("the enclosing location builds");

                    prop_assert_eq!(first.spanning(second), expected);
                    prop_assert_eq!(second.spanning(first), expected);
                }
            }
        }

        /// The `SourceLocation::new` contract.
        mod new {
            use crate::model::task::{Error, SourceLocation, SourcePosition};
            use proptest::prelude::{prop_assert_eq, proptest};

            proptest! {
                #[test]
                fn accepts_every_generated_forward_location(
                    line in 1..=u32::from(u16::MAX),
                    start_column in 1..=u32::from(u16::MAX),
                    width in 1..=u32::from(u16::MAX),
                ) {
                    let start = SourcePosition::new(u64::from(line), u64::from(start_column))
                        .expect("the generated start must build");
                    let end_column = start_column.wrapping_add(width);
                    let end = SourcePosition::new(u64::from(line), u64::from(end_column))
                        .expect("the generated end must build");

                    let location = SourceLocation::new(start, end)
                        .expect("every generated forward location must build");

                    prop_assert_eq!((location.start(), location.end()), (start, end));
                }

                #[test]
                fn rejects_every_generated_non_forward_location(
                    line in 1..=u32::from(u16::MAX),
                    end_column in 1..=u32::from(u16::MAX),
                    width in 0..=u32::from(u16::MAX),
                ) {
                    let start_column = end_column.wrapping_add(width);
                    let start = SourcePosition::new(u64::from(line), u64::from(start_column))
                        .expect("the generated start must build");
                    let end = SourcePosition::new(u64::from(line), u64::from(end_column))
                        .expect("the generated end must build");

                    let error = SourceLocation::new(start, end)
                        .expect_err("every generated non-forward location must be refused");

                    prop_assert_eq!(error, Error::InvalidSourceLocation { start, end });
                }
            }
        }

        mod clipped {
            use crate::model::task::{SourceLocation, SourcePosition};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_the_exact_generated_half_open_intersection(
                    source_line in 1..=u32::from(u16::MAX),
                    source_width in 1..=u32::from(u16::MAX),
                    bound_start_line in 1..=u32::from(u16::MAX),
                    bound_end_line in 1..=u32::from(u16::MAX),
                ) {
                    let start = SourcePosition::new(u64::from(source_line), 1)
                        .expect("the generated source start builds");
                    let end = SourcePosition::new(u64::from(source_line.wrapping_add(source_width)), 1)
                        .expect("the generated source end builds");
                    let bound_start = SourcePosition::new(u64::from(bound_start_line), 1)
                        .expect("the generated bound start builds");
                    let bound_end = SourcePosition::new(u64::from(bound_end_line), 1)
                        .expect("the generated bound end builds");
                    let source = SourceLocation::new(start, end).expect("the source is nonempty");
                    let expected_start = start.max(bound_start);
                    let expected_end = end.min(bound_end);
                    let expected = SourceLocation::new(expected_start, expected_end).ok();

                    prop_assert_eq!(source.clipped(bound_start, bound_end), expected);
                }
            }
        }

        mod end {
            use crate::model::task::{SourceLocation, SourcePosition};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_excluded_endpoints(
                    line in 1..=u32::MAX,
                    column in 2..=u32::MAX,
                ) {
                    let start = SourcePosition::new(u64::from(line), 1)
                        .expect("the generated start builds");
                    let end = SourcePosition::new(u64::from(line), u64::from(column))
                        .expect("the generated end builds");
                    let location = SourceLocation::new(start, end)
                        .expect("the generated location builds");
                    prop_assert_eq!(location.end(), end);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::task::{SourceLocation, SourcePosition};
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_forward_locations(
                            line in 1..=u32::from(u16::MAX),
                            start_column in 1..=u32::from(u16::MAX),
                            width in 1..=u32::from(u16::MAX),
                        ) {
                            let end_column = start_column.wrapping_add(width);
                            let start = SourcePosition::new(
                                u64::from(line), u64::from(start_column)
                            ).expect("the generated start must build");
                            let end = SourcePosition::new(
                                u64::from(line), u64::from(end_column)
                            ).expect("the generated end must build");
                            let location = SourceLocation::new(start, end)
                                .expect("the generated forward location must build");

                            prop_assert_eq!(
                                location.to_string(),
                                format!("{line}:{start_column}-{line}:{end_column}")
                            );
                        }
                    }
                }
            }
        }
    }
}
