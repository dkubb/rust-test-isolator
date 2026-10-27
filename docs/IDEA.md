# Rust Test Isolator Idea Requirements

Status of This Memo

This document is an internal experimental project specification written in an
RFC-style Markdown form. It is authoritative for the Rust Test Isolator
project's current goals, scope, non-goals, and invariants; it does not claim
that the desired long-term behavior is settled. The companion
`ARCHITECTURE.md` document is authoritative for current concrete architecture
and technology choices only when those choices preserve this document's
requirements.

Abstract

This document defines a deterministic Rust command-line tool that selects a
current change anchored at Git `HEAD`, explicit current functions, their
intersection, or every current production function; maps the resulting
functions to conventionally named unit and
applicable property-test contract modules; and runs the smallest useful
verification task for each function. The shorthand `HEAD` selects pending
checkout changes when they exist and otherwise selects the current commit. An
explicit range selects a strict ancestor or Git's canonical empty tree through
`HEAD`. A repeatable function query selects an exact current function and,
when combined with a Git selector, filters the change to that function.
Verification always executes the current checkout, including caller-owned
pending changes. The default mode runs the scoped tests. Coverage mode runs
each applicable test class separately so neither class can supply incidental
coverage for the other. Mutation mode runs function-scoped mutation testing.
Every ambiguous mapping, missing required test class, uncovered target item,
surviving target mutant, or external-tool failure is reported explicitly and
causes a non-zero exit.

The tool is intended to accelerate a trailblazer and verification workflow. It
does not use an LLM at runtime: source discovery, test selection, execution,
and verdicts are deterministic. Agents consume its structured evidence and
decide what code or tests to change.

Table of Contents

- [Section 1: Introduction](#1-introduction)
- [Section 2: Requirements Language](#2-requirements-language)
- [Section 3: Scope](#3-scope)
- [Section 4: Product Model](#4-product-model)
- [Section 5: Normative Requirements](#5-normative-requirements)
- [Section 6: Non-Goals](#6-non-goals)
- [Section 7: Reliability and Security Considerations](#7-reliability-and-security-considerations)
- [Section 8: References](#8-references)

## 1. Introduction

Fast implementation lanes benefit from running only the checks that can
directly refute the current change. A formatter and Clippy are usually cheap,
but a full workspace test, coverage, or mutation pass can be too expensive to
run after every small commit. A naive test-name substring is faster, but it
does not prove that the selected test belongs to the changed function, that a
required test class exists, or that the changed function was covered without
help from unrelated tests.

Rust Test Isolator makes the narrow check explicit and reproducible. A Git
selector identifies the change under examination, exact function queries name
current functions, and the two forms compose by intersection. Rust syntax
identifies the affected functions in the current checkout. The repository's
adopted test-module convention supplies the mapping from each function
contract to its unit and property tests. The selected verification mode then
determines which isolated tasks must pass.

The tool complements rather than replaces the full project gate. The fast lane
can use default mode while a following verification lane uses coverage or
mutation mode, and an integration lane can still run the full repository gate.
An isolated success says only that the declared target functions passed the
declared isolated checks.

## 2. Requirements Language

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT",
"SHOULD", "SHOULD NOT", "RECOMMENDED", "NOT RECOMMENDED", "MAY", and
"OPTIONAL" in this document are to be interpreted as described in BCP 14
[RFC2119] [RFC8174] when, and only when, they appear in all capitals.

Lowercase uses of these words have their ordinary English meanings.

## 3. Scope

The tool operates inside a Git checkout containing one Rust package or a Cargo
workspace. The index MAY differ from `HEAD`; tracked working-tree bytes MAY
differ from both the index and `HEAD`; and untracked or ignored paths MAY
exist. These states are not preflight errors. The caller chooses to verify the
checkout as invoked, and verification always runs against its current bytes.
The tool MUST NOT clean, stash, reset, or check out another tree.

The initial selector forms are `HEAD` and one two-dot range. When the CLI
receives no selector, function query, or all-functions flag, it selects `HEAD`
in every workflow. Explicit function-only and all-functions selections do not
gain an implicit range. `HEAD` means the
current change:

- when tracked working-tree bytes differ from `HEAD` or a non-ignored untracked
  path exists, compare the `HEAD` tree to a snapshot of the current checkout;
- otherwise, when `HEAD` has at least one parent, compare its first-parent tree
  to the `HEAD` tree; and
- otherwise, for a root `HEAD`, compare Git's empty tree to the `HEAD` tree.

A two-dot range has the form `<start>..<end>` or `<start>..`. An omitted end
means `HEAD`. The end MUST resolve to the current `HEAD` commit. The start MUST
either resolve to a strict ancestor commit or equal Git's exact canonical
empty-tree object ID. The empty-tree form selects the complete endpoint tree
as additions and provides a strict full-project verification sweep without an
invented commit. A start that resolves to `HEAD` is an empty range and MUST
fail. An explicit expression such as `HEAD^1` that does not exist at a root
commit also MUST fail; only `HEAD` at a root and the exact canonical empty-tree
range start receive empty-tree behavior. Standalone historical revisions,
multiple selectors, unions, three-dot ranges, and other revision-set syntax
are outside the initial selector language.

The Git selector is optional when at least one `--function FUNCTION` query is
present. The function option is repeatable. A query is either an exact
owner-qualified function projection such as `evidence::render`, or the same
projection qualified by package and Cargo target, such as
`rust-test-isolator/bin:rust-test-isolator/evidence::render`. A short query
MUST resolve to exactly one supported current function across the selected
workspace. A fully qualified query MUST resolve to exactly one function in
that Cargo target. Missing, inactive, unsupported, or ambiguous queries MUST
fail before planning; they MUST NOT become an empty successful selection.

With no Git selector, the resolved queries are the target set. With a Git
selector, the target set is the intersection of the changed current functions
and the resolved query identities. A valid resolved query outside the change
is a recorded non-match, not an error. When the intersection is empty, the
tool emits the explicit `empty_selection` outcome and MAY exit zero; it MUST
state that no function verification ran. The optional `--` delimiter before a
positional Git selector changes only command-line tokenization and MUST NOT
change normalized selection, evidence, or run identity. At least one Git
selector or function query is REQUIRED unless `--all-functions` is present.

`--all-functions` MUST be unnarrowed: it conflicts with every Git selector and
function query. It MUST use the canonical current inventory, select every
active supported function in every production library and binary target in the
workspace, and enumerate cfg-inactive definitions as exact exclusions.
Unsupported function identity, undecidable cfg activity, multiple active
definitions of one canonical identity, malformed Cargo metadata,
missing contracts, and empty private-provider sets MUST fail rather than
silently reduce the inventory. Planned and taskless evidence MUST identify the
selection as `all-functions`; it MUST NOT fabricate caller queries.

Explicit ranges select the committed endpoint tree diff from their start to
`HEAD`. Pending checkout changes do not widen that target set, but they remain
part of the source and test bytes that execute. The tool MUST NOT check out
another tree or silently execute historical source bytes.

The initial product accepts no Cargo feature, target-triple, profile, or
package-selection overrides. It uses default features, the host target, the
test profile, and the Cargo package and target that own each changed function.
The same effective build configuration MUST govern source discovery, test
inventory, and verification. A changed function that is inactive under that
configuration is a recognized non-targeting skip. An active function whose
test contract or verification cannot be proved still refuses rather than
producing a vacuous pass.

The initial source language is Rust. The tool targets source-level free
functions and implementation methods that can be mapped unambiguously to the
repository's contract-test convention. Syntactically valid constructs that do
not target one of those supported current functions are skipped rather than
refused. Invalid Rust syntax and ambiguous identity remain refusals, not
guesses.

The adopted test convention is:

- unit tests live below `mod tests`;
- property tests live below `mod proptests`;
- each class groups tests by the public function or method contract, such as
  `tests::parse::...` for a free function and
  `proptests::request::try_new::...` for an inherent `Request::try_new`, while
  `<fmt::Display for Error>::fmt` uses
  `tests::error::fmt::display::fmt::...`;
- a public function's tests are scoped to its own contract module; and
- a private function is tested only through public contracts in its source
  module, never through a direct private-function test surface.

The tool has three verification task modes and four invocation workflows:

- default mode: run the scoped unit tests and any applicable property tests for
  each target function;
- coverage mode: run each applicable class in a separate isolated coverage
  task for each target function and require zero uncovered target functions,
  lines, regions, and branches in every planned class; and
- mutation mode: run target-scoped mutation testing in separate isolated unit
  and, when applicable, property tasks for each target function.

Selecting both `--coverage` and `--mutate` MUST resolve the target selection
once, run Coverage before Mutation, and admit Mutation only after Coverage
passes and the recorded inputs remain stable. Default test mode MUST NOT run
in this workflow. An interruption, Coverage failure, or input drift MUST
prevent every Mutation child from starting. The final result MUST have one
process exit status and explicit evidence when Mutation was skipped. Proven
Mutation non-applicability can satisfy the Mutation phase; it makes no
Coverage claim of its own.

## 4. Product Model

The product model contains these concepts:

- repository and current checkout snapshot;
- effective Cargo build configuration;
- target selection: change, exact functions, changed functions, or exhaustive
  current functions;
- resolved change when a Git selector is present;
- changed source hunk;
- current source file;
- function identity and function span;
- binary-entrypoint process contract, public contract, and private
  implementation function;
- test binary and test inventory;
- explicit runtime-input shape;
- required unit contract set and optional applicable property contract set;
- verification mode;
- isolated task;
- job limit;
- task observation and task verdict;
- aggregate verdict;
- discovery, contract, verification, and tooling failure.

A selector names one change anchored at the current `HEAD`. A resolved change
contains the selected before and after states and their changed paths and
hunks. The `HEAD` shorthand may use the current checkout as its after state;
an explicit range always uses the `HEAD` commit as its after state. A function
query is only a checked lookup projection: successful resolution produces a
canonical function identity before intersection, planning, task identity, or
evidence can consume it.

A function identity names one function in the current checkout using its Cargo
package, target, source module path, owner where applicable, function name,
source file, and current span. Identity is structured; rendered names and
regular expressions are projections used only at external-tool boundaries.

A test inventory is the machine-readable list of test binaries and exact test
names reported by the adopted runner. A contract set contains the exact tests
whose names satisfy the repository convention for one target function and one
test class.

An isolated task combines exactly one target function, one verification mode,
and the contract set or sets permitted by that mode. The job limit bounds the
number of outer tasks in flight. External tools may have their own internal
parallelism.

An aggregate verdict contains every planned task and every observation, even
when some tasks fail. With fail-fast enabled, it also records which tasks were
not started or were cancelled after the first decisive failure.

## 5. Normative Requirements

### 5.1. Repository and Selector Resolution

The tool MUST record the initial `HEAD` and the current checkout inputs used by
discovery and verification. It MUST NOT refuse solely because the index,
tracked working tree, untracked paths, or ignored paths differ from `HEAD`.
It MUST fail with a stale-input error if `HEAD` or a recorded input changes
during the invocation. The recorded inputs are the executed bytes: the `HEAD`
commit and the captured checkout snapshot. An index-only change during the
invocation does not alter executed bytes and is not drift.

All child build and verification artifacts MUST be redirected to
invocation-owned directories outside the repository. Pre-existing ignored
output paths MUST NOT participate in source discovery or change selection,
although caller-owned configuration visible to Cargo remains part of the
invoked checkout's execution context.

The exact Cargo build MUST select one Cargo workspace at or below the Git
repository from the invocation directory, and that repository-relative
workspace identity MUST be recorded with the other execution inputs. The
selected workspace's `Cargo.lock` presence and bytes MUST also be recorded. One
invocation-owned lockfile MUST be seeded from those bytes or generated under
the verified Cargo version when the selected workspace had none. Every later
Cargo-aware child MUST run from that workspace, and every dependency-resolving
child MUST use that one resolution without creating or updating the selected
workspace's lockfile. A selected-workspace lockfile or accepted Cargo
configuration source that changes during the invocation MUST fail postflight.
The complete inherited child environment after the mandatory scrub policy MUST
also be captured before the first Cargo probe, identified in the repository
snapshot and run identity without publishing raw values, and rechecked at
postflight. Cargo home resolution MUST use that same captured environment.

Every selector MUST be parsed as structured input and resolved by Git without
shell interpolation. For an explicit range, an omitted end MUST normalize to
`HEAD`; a supplied end MUST resolve to the same commit as `HEAD`; and the start
MUST either be Git's exact canonical empty-tree object ID or resolve to a
commit that is both a strict ancestor of `HEAD` and distinct from it. A missing
start, invalid expression, non-commit object other than that exact empty tree,
non-ancestor start, identity-empty range, or unsupported selector form MUST be
refused with the selector and reason.

Every function query MUST be parsed as bounded structured input and resolved
against the supported functions in the captured current checkout before a Git
target set filters it. One invocation MUST accept at most 256 function queries,
at most 4,096 UTF-8 bytes per query, and at most 65,536 UTF-8 bytes across all
queries. Those limits MUST be enforced before splitting, scanning, retaining,
or copying an invalid query set. A short query that matches several Cargo
targets, or a fully qualified query that does not match its exact package and
target, MUST
refuse with every canonical candidate needed to correct the query. Query
ordering, duplicate spelling, and the optional command-line `--` delimiter
MUST NOT change the normalized selection. Distinct queries that resolve to one
canonical function identity MUST select that function once.

For `HEAD`, the tool MUST choose exactly one of the pending-checkout,
first-parent, or root rules from Section 3. A merge commit uses its first parent
as the branch state immediately before the merge. A fast-forward has no merge
commit and therefore has no discoverable pre-fast-forward base; the caller
MUST provide that base explicitly when the complete fast-forwarded series is
the intended change.

The tool MUST preserve Git's path and rename information and MUST deduplicate
target functions by structured identity so a function touched by several hunks
is verified once.

### 5.2. Function Discovery

The tool MUST parse Rust source on both sides of each selected diff and MUST
classify every changed production Rust hunk before any verification command
runs. Changed ranges owned by supported current functions become targets;
recognized valid Rust constructs that cannot target one are skipped.

When function queries are present without a Git selector, discovery MUST
index the captured current checkout and expose the exact supported current
functions required for query resolution without inventing historical change
provenance. When both forms are present, discovery MUST first resolve the
queries to canonical identities and then intersect those identities with the
ordinary Git-selected targets. Contract mapping and planning MUST receive only
the intersection, while evidence retains every resolved query and whether it
was selected or lay outside the change.

The discovery algorithm MUST include a function's signature, attributes, and
body in its owned source span. A hunk that intersects several functions MUST
target all of them.

A supported trait owner MUST retain its base trait path and every ordered
generic argument when each argument is a bounded recursive nominal type path.
Each nominal argument may carry the same argument form only on its final path
segment. Thus `impl From<process::Error> for Error` owns the canonical display
projection `<From<process::Error> for Error>::from`, while
`impl TryFrom<Dag<NestedWorkflow<T>>> for Workflow<T>` owns
`<TryFrom<Dag<NestedWorkflow<T>>> for Workflow>::try_from`. The recursively
nested argument forest is bounded to 16 nodes before its model or source
rendering is allocated. References, lifetimes, syntactically explicit const
arguments, associated bindings or constraints, parenthesized arguments,
qualified-self paths, non-path types, and generic arguments on non-final path
segments remain outside the supported exact identity grammar and are
non-targeting. Source discovery is parser-only and cannot perform Rust
type/value namespace resolution. Syn represents a bare const name as a type
path, so a single-segment argument whose spelling matches either an impl const
parameter or a const item declared in the current or an enclosing inline module
is also non-targeting as syntactically ambiguous. This refusal is conservative
even when a same-spelled type exists and Rust would resolve that particular
program to the type. Other bare paths inhabit the nominal source grammar; their
acceptance is a syntax projection, not a claim that parser-only discovery has
proved their semantic namespace. Generic arguments on the implementing type
remain outside owner identity; otherwise identical implementations
distinguished only by those arguments still collide and refuse as ambiguous.

### Planned Reference and Lifetime Arguments

Status: accepted design, not implemented. This extension supersedes the
reference and lifetime exclusions above only when its implementation stage
passes acceptance; other exclusions remain in force.

Trait arguments MUST support shared and mutable references to supported types,
including nested references and references inside nominal generic arguments.
Explicit lifetime arguments and reference lifetimes MUST retain their source
identity, including named lifetimes, `'static`, and `'_`; an elided reference
lifetime MUST remain distinguishable from an explicit lifetime. This is a
bounded syntax identity, not Rust type resolution or lifetime equivalence.
Lifetime binder renaming is not normalized in this stage.

Owned argument contract namespaces MUST remain unchanged. Each leading shared
reference contributes `shared_ref`, and each leading mutable reference
contributes `mut_ref`, before the referent's existing nominal carrier path.
Lifetimes MUST NOT contribute namespace components. Equal or ancestor-related
contract projections MUST still refuse before inventory or execution; lifetime
erasure MUST NOT permit unrelated implementations to share verification credit.
The same rules apply below both `tests` and `proptests`.

Tuples remain out of scope, including tuples nested inside otherwise supported
references or generic paths. Slices, arrays, const arguments, qualified-self
paths, associated bindings or constraints, function types, trait objects, and
generics on non-final path segments also remain outside this extension.

The production current-schema structured owner evidence MUST retain that full
generic trait identity. Compatibility renderers MUST preserve every published
non-colliding schema value: schemas V7 through V10 project a supported generic
trait to the base trait path they historically carried, while the current
schema retains its ordered arguments. That projection applies to every
identity-bearing coordinate, including run identity, normalized selection,
task and target displays, structured failure identity, and contract prefixes.
Canonical identity, task, and contract-scope sets MUST be ordered and
deduplicated after projection into the selected schema only when every
distinct current task retains a distinct projected task identity. If two
distinct current tasks project to one legacy task identity, the renderer MUST
refuse the complete document before emitting any event; it MUST NOT merge,
deduplicate, or aggregate their outcomes. Non-colliding documents preserve the
published legacy order and values. The normalized selection query array MUST
retain caller order.

Legacy contract-prefix projection has a separate per-class integrity
boundary. Equal projected prefixes MUST retain the frozen V1-through-V10
canonicalization behavior. After that equality quotient, the distinct typed
projections MUST form a strict antichain. The published legacy scope order
remains frozen. A separate preflight-only comparison MUST order by module and
then by the flattened `owner_path ++ contract` sequence so every descendant
interval is contiguous without changing safe legacy wire order. If one
projection is a structural ancestor of another, the renderer MUST refuse the
complete legacy document before emitting any event, because the ancestor
scope would otherwise claim tests that belong only to the descendant current
scope. The refusal MUST retain the schema and class, both exact current source
prefixes, and the derived projected ancestor and descendant. V11 MUST retain
its exact current prefixes unchanged.

Every syntactically valid selected Rust change MUST be admissible. Recognized
non-targeting constructs — including structure definitions and fields,
module-level items, macros, functions inactive under the effective build
configuration, valid Rust identities outside the supported exact test-naming
model's grammar or bounds, and deleted functions with no current target — MUST
be skipped, not refused. This includes raw and non-ASCII identities, overlong
identifier components, and overdeep module or owner paths. A mixed hunk or
change set MUST still select every supported current function it touches. When
every selected change is non-targeting, the tool MUST produce the explicit
`empty_selection` outcome from Section 5.4.

Rust source that cannot be read or parsed, a normalized hunk that cannot be
located in that source, and a historical identity that maps ambiguously into
the current checkout MUST fail closed. Test-only hunks, non-Rust paths, and
Rust hunks containing only parser-confirmed semantically inert whitespace or
non-documentation comments MAY be skipped after they are classified
explicitly; they MUST NOT be mistaken for production targets. Documentation
comments and attributes owned by a supported function still target it.
The contract build may compile with `cfg(test)`, but production discovery MUST
treat that atom as inactive so test-only functions, methods, and helpers remain
non-targeting.

Source locations, display strings, and mutant names MUST NOT serve as the
canonical function identity. They are allowed only as checked projections of
the structured identity.

### 5.3. Test Inventory and Mapping

The tool MUST obtain the current test inventory from a machine-readable runner
interface before it constructs execution commands. It MUST select by exact
package, test binary, and validated test name rather than trusting an
unverified substring to mean what the convention intends.

For every public target function, the unit contract set MUST contain at least
one test. The property contract set MUST contain at least one test when the
signature accepts an explicit runtime input: a receiver or one or more value
parameters. Type and const generic parameters are compile-time parameters and
do not count as explicit runtime inputs.

Each public target function MUST select only its own exact owner-qualified
contract set in each applicable class. A sibling public function's contract
MUST NOT enter that set or supply default, coverage, or mutation credit, even
when executing the sibling contract happens to call the target function.

For a public target function with no receiver and no value parameters, the
property contract set is OPTIONAL. If matching property tests exist, the tool
MUST select and enforce them exactly as it would a required property class. If
none exist, the tool MUST represent the class as not applicable and MUST NOT
construct an empty contract set or a vacuous property task.

For a private target function, the tool MUST select contract tests owned by
production-active public provider functions in the containing source module
that are eligible for contract mapping under the adopted review convention.
Production-active means active under the effective production build
configuration from Section 5.2; a `cfg(test)` or otherwise inactive function
cannot provide scope. A property class is required when at least one public
contract in that scope accepts an explicit runtime input; it is optional when
every public contract in the scope accepts none. An optional property class
that exists MUST still be selected and enforced. The tool MUST refuse before
execution when the eligible-provider scope is empty or cannot be proven
structurally. When an eligible provider exists but a required contract class is
absent below its exact prefix, the tool MUST instead issue a missing-class
refusal; that class is repaired only below the provider's exact owner-qualified
namespace. Coverage and mutation modes MUST then prove dynamic reachability
through their respective observations; failure to reach the private function
is a verification failure. Default mode proves only that the selected public
contracts pass and MUST NOT make a dynamic-reachability claim.

A test module or leaf below the private function's own projected name MUST NOT
become a contract surface. An empty eligible-provider scope is a structural
refusal, not proof that the private function is dead code. If the function is
reachable only through genuine production entrypoints or public interfaces
outside the eligible scope in a supported production configuration, including
a child module's public interface or a binary entrypoint, the repository owner
MUST refactor it so an eligible production public contract in the same Cargo
target and logical module reaches it, and author that provider's exact
contract. Before removing the private function, the repository owner MUST
prove it unreachable through every genuine production entrypoint and public
interface in every supported production configuration, including other
logical modules. The tool MUST NOT recommend widening private visibility
merely for RTI eligibility, a test-only public API, or a direct private-function
contract as an escape hatch.

If an eligible provider can reach the private function with a genuine
production-valid input but its current exact contract does not, the repository
owner MUST strengthen that provider's exact contract to witness the reachable
behavior.

Public contracts MUST use this structural namespace grammar, mirrored below
`proptests` for the property class:

- a free function uses `tests::<function>::<test-name>`;
- an inherent associated function or method uses
  `tests::<type-path>::<function>::<test-name>`; and
- a trait-associated function or method uses
  `tests::<type-path>::<trait-path>::<function>::<carrier-paths>::<test-name>`.
  When the trait's final component projects to the function name, that
  component and the function share one module instead of being repeated.

When a supported trait path carries recursive nominal type-path arguments,
each top-level argument's carrier path follows the function. Nested arguments
remain in exact structured identity; if omitting them makes two contract
projections equal or ancestor-related, preflight refuses both before any
runner. For example,
`<From<process::Error> for Error>::from` uses
`tests::error::from::process::error::<test-name>`. Angle brackets,
commas, spaces, and other non-identifier syntax never become module names.
`<TryFrom<Dag<NestedWorkflow<T>>> for Workflow>::try_from` therefore uses
`tests::workflow::try_from::dag::<test-name>`.

Every component of the implementing type path, trait base path, and each
top-level argument carrier path MUST be projected to Rust's snake-case module
spelling while preserving component boundaries as `::`. Nested argument
components remain only in exact structured identity. Function and test names
MUST retain their exact case. The final `<test-name>` is exactly one
test-function leaf; descendants below that leaf are not part of the contract.

After discovery and before acquiring test inventory, the tool MUST project the
contract prefixes of the selected target's relevant public-contract scope. If
two distinct source functions project to the same prefix, or either projected
prefix is a structural ancestor of the other, the tool MUST report every
colliding identity and prefix and refuse before starting any runner process.
A direct function query MUST NOT bypass a collision with an unselected
function in that scope. This static refusal prevents a descendant function
module from being mistaken for an ancestor function's test leaf and prevents
inventory, coverage, or mutation evidence for one function from proving
another.

### 5.4. Default Verification

Default mode MUST create one task per target function. That task MUST contain
the unit contract set and MAY also contain an applicable property contract set;
the two classes may run together because the task does not produce a coverage
or mutation claim.

Every selected test MUST pass. Zero selected tests, skipped required tests,
runner startup failure, or an unparseable runner result MUST fail the task.
Pass MUST be derived from a pinned machine-readable runner result that accounts
for every intended test and suite; the process exit alone is not a verdict.

When no supported current function is targeted, including when every selected
Rust change is a recognized non-targeting construct or every valid requested
function lies outside the selected Git change, the tool MUST emit an explicit
`empty_selection` aggregate summary and MAY exit zero if the recorded
repository state is unchanged. That outcome MUST state that no function
verification was performed and distinguish an empty change target set from an
empty function-filter intersection.

### 5.5. Coverage Verification

Coverage mode MUST create one unit task per target function and one property
task when a property contract set exists. Each task contains only one class.
Profiles and reports from different tasks MUST NOT be merged.

For a public target, each task MUST run only that target's own exact
owner-qualified contract set. Execution through a sibling public contract
MUST NOT contribute to the target's coverage profile or verdict.

Coverage MUST use machine-readable LLVM coverage output with branch coverage
enabled. The tool MUST evaluate every current target location that intersects
the function's source span across four dimensions:

- functions;
- lines;
- regions; and
- branches.

Each dimension has an absolute uncovered ceiling of zero. Percentages MUST NOT
be used for enforcement or reporting. Every uncovered item MUST be reported
with its dimension, file, source location, execution count where available,
function identity, and test class.

Coverage is a source-level union across monomorphizations in the initial
product. The tool MUST NOT report that every monomorphization was independently
covered. Any future per-instantiation check MUST be introduced only after a
prototype proves a stable, complete mapping; an incomplete mapping MUST fail
closed.

The unstable branch-coverage interface and its required Rust toolchain and
coverage-tool versions MUST be pinned and verified before execution.

### 5.6. Mutation Verification

Mutation mode MUST create one unit task per target function and one property
task when a property contract set exists. Every planned task MUST scope the
same candidate mutants to the target function before execution. Their build
artifacts, outcome reports, and verdicts MUST remain isolated and MUST NOT be
merged.

Candidate-name filtering alone MUST NOT authorize a mutation task. Every
non-empty global proof, target proof, and execution MUST intersect the exact
validated candidate-name set with the selected functions' captured line spans.
Global and target relistings MUST reproduce the intended structured candidate
set and complete reported count before planning may continue. Execution MUST
reuse its target's proven file, candidate-name filter, and owned span
projection. Candidates outside selected lines MUST be excluded by that
projection; candidates sharing selected lines MUST still satisfy the exact
relisting proof, even when the external tool ignores their name filter.

The synthetic span projection MUST be emitted through an invocation-owned,
descriptor-confined artifact boundary. Both the complete input and aggregate
artifact bytes MUST be bounded before execution. A write refusal MUST retain
its typed cause and exact relative path, while aggregate accounting MUST charge
only bytes accepted by the descriptor before that refusal.

An exact target projection MAY prove that cargo-mutants generated no candidate
for a selected supported function. That result is successful but explicitly
`not_applicable` with reason `no_generated_mutants`; it is neither
`empty_selection` nor mutation success, and it starts no mutation execution
child. The complete pinned initial listing and exact structural attribution
MUST prove the absence. A failed, malformed, truncated, ambiguous, or unstable
listing MUST still fail closed rather than claim non-applicability. Mutation
mode retains the planned unit task and any property task for that target so the
evidence names every selected function and contract class.

When every mutation task is `not_applicable`, the aggregate verdict is
`not_applicable`. When at least one mutation task passes and every remaining
task is `not_applicable`, the aggregate verdict is `passed`. Either successful
aggregate MAY exit zero only while the recorded repository state is unchanged.
Neither result makes a coverage claim, and a `not_applicable` task carries no
ordinary mutation-verdict evidence.

That is the production current-schema contract. Compatibility renderers for
schemas V1 through V9 MUST preserve their frozen wire contract by projecting
this state onto the former `passed` task with a blank observation and explicit
empty mutation evidence, plus the former `passed` aggregate verdict. Production
MUST NOT emit those legacy schemas.

Every planned class task MUST independently have zero surviving and zero
unaccounted in-scope mutants. A passing result from one test class MUST NOT
compensate for a failing result from another.

For a public target function, only mutants attributed to that function are in
scope for both tasks. A mutant killed only by another public function's tests
is a miss in that test class, because incidental mutation coverage is not
permitted.

For a private target function, each task MUST test in-scope mutants through the
eligible production-active public contract sets in the same Cargo target and
logical module for that task's test class. A private function that cannot be
reached through those contracts is a weak-contract, design, or dead-code
signal. If an eligible provider can reach it, the repository owner MUST
strengthen that provider's exact contract in each failing class. If only
genuine production entrypoints or public interfaces outside the eligible
scope reach it in a supported production configuration, the owner MUST
refactor it so an eligible production public contract in the same Cargo target
and logical module reaches it, and author that provider's exact contract.
Before removing it, the owner MUST prove it unreachable through every genuine
production entrypoint and public interface in every supported production
configuration, including other logical modules. The tool MUST NOT recommend
widening private visibility merely for RTI eligibility, create a direct
private-test convention, or recommend a test-only public API to make it pass.
A reachable surviving mutant remains a mutation failure under the ordinary
policy below; this disposition does not excuse it.

Within each test class, every in-scope mutant MUST be accounted for as caught,
unviable, timed out, or surviving according to an explicit policy. Surviving
mutants and unaccounted outcomes MUST fail that class independently. The initial
policy for unviable and timed-out mutants MUST be resolved by a proof spike
before mutation mode is declared complete.

### 5.7. Parallelism and Failure Collection

Tasks SHOULD run in parallel by default. `--jobs` sets the maximum number of
outer tasks in flight; its default is the available CPU count, and `--jobs 1`
provides serial execution.

The scheduler MUST prevent two coverage tasks from sharing profile or report
state. Every task owns its child processes and temporary artifacts.

Without `--fail-fast`, the tool MUST finish every planned task and report the
aggregate failures. With `--fail-fast`, it MUST stop scheduling new work after
the first decisive failure, cancel owned in-flight work safely, and report
completed, cancelled, and unstarted tasks distinctly.

A refusal after planning MUST NOT discard the plan or any outcome already
collected. Every planned task MUST receive exactly one terminal state. A
failure before a child observation exists MUST use a distinct refused state
rather than fabricate an empty observation. A refused task is decisive for
`--fail-fast`.

### 5.8. Output and Exit Status

The command has a meaningful streaming result. Standard output MUST therefore
contain JSONL only: one versioned object per task observation followed by one
aggregate summary object. Human-readable progress, warnings, and errors belong
on standard error.

After a plan exists, the aggregate summary MUST be emitted even when setup,
execution, report collection, postflight verification, or cleanup refuses.
The summary MUST record execution, postflight, cleanup, and termination as
separate closed results, so a later refusal cannot overwrite an earlier one.
Combined failures MUST survive in one terminal report. Cleanup evidence MUST
name a retained path only when the invocation can prove that exact owned root
still exists; otherwise it MUST remain path-free and fail closed.

Skipped-construct diagnostics MUST be silent by default. With `--verbose`, the
tool MUST render every skipped Rust construct to standard error in a
deterministic order with its source path, construct description, and owned
byte range. Enabling verbosity MUST NOT add prose to standard output or change
the JSONL verdict.

Every planned-task failure object MUST state what was checked, what was found,
the exact function and test class, the relevant exact tool versions, and the
next useful corrective action. When a child reached the process boundary, the
failure MUST retain the exact program and argument boundaries; a refusal
before that point MUST state that no command was observed rather than
fabricating one. Coverage failures MUST identify every uncovered dimension and
location; mutation failures MUST identify every surviving or unaccounted
mutant. A failure before planning has no function or test class and MUST retain
its exact phase, cause, and any observed request without inventing planned-task
context.
Its current-schema selection evidence MUST preserve the bounded raw request
without claiming resolution. The three non-empty raw shapes use `change`,
`functions`, or `changed-functions`; an embedding caller that constructs a
request with neither operand uses the taskless-only `missing` kind. The CLI
MUST reject that missing shape before it constructs a request and therefore
emits no partial JSONL for it.
If that request completed before parsing or projection refused, the failure
MUST also retain the bounded terminal child result rather than imply that the
command was not observed. When one refusal jointly depends on several
completed requests, it MUST retain every request and bounded result in causal
order rather than selecting one as a proxy for the others.

Exit zero means every required task was satisfied by a pass or a proven
mutation non-applicability and the recorded repository inputs remained stable.
An empty selection also exits zero while explicitly recording that no function
verification ran. Usage, discovery, contract, verification, external-tool, and
internal-invariant failures MUST be distinguishable to an embedding caller
through exit status plus the final JSONL summary.

An indeterminate termination cause MUST fail closed. It MUST NOT be interpreted
as ordinary completion merely because every observed task passed.

### 5.9. Determinism and Testability

Given the same current checkout snapshot, `HEAD`, normalized target selection,
effective Cargo build configuration, tool versions, CLI options, and child
observations, the discovery plan, task ordering, JSON fields, and aggregate
verdict MUST be deterministic. Parallel completion order MAY vary; every event
MUST carry a stable task identity, and the final summary MUST use a canonical
order.

Core discovery, mapping, planning, and verdict logic MUST be pure. Git,
filesystem, process, clock, CPU-count, and external-tool interactions MUST be
isolated at explicit boundaries.

Tests MUST construct repositories, Rust fixtures, test inventories, coverage
reports, and mutant lists deterministically. Timing accidents MUST NOT be the
primary way scheduler and cancellation states are tested.

## 6. Non-Goals

The initial product does not:

- replace the repository's full test, coverage, mutation, integration, or
  deterministic-simulation gates;
- prove correctness of composition across several functions or components;
- generate tests, repair code, or rewrite test modules;
- infer semantic contracts from arbitrary test names;
- support languages other than Rust;
- expand a change through a rust-analyzer or type/call dependency graph;
- interpret function queries as globs, regular expressions, source positions,
  or substrings;
- fall back to whole-crate verification when precise function targeting
  selects nothing;
- implement a Rust compiler, LLVM coverage engine, custom instrumentation, or
  per-monomorphization coverage proof;
- provide MC/DC enforcement;
- implement custom mutation operators or the expression-removal runtime
  instrumentation discussed separately from this tool;
- measure property-generator distribution or behavioral state-space coverage;
- add a repeat or determinism-stress option; or
- silently fall back to broader tests when a precise mapping fails.

Integration and deterministic-simulation tests remain separate system-level
layers. A failure found there should normally be reduced into the smallest
unit or property regression when possible, but this tool does not automate that
reduction.

## 7. Reliability and Security Considerations

Git selectors, repository paths, child output, and external-tool JSON are
untrusted boundary inputs. They MUST be bounded, parsed into validated domain
types, and rejected when unknown fields or unsupported schema versions would
change the verdict.

The tool runs Cargo, nextest, cargo-llvm-cov, and cargo-mutants with the user's
authority. It MUST document those commands and MUST NOT evaluate repository
content through an extra shell. Child tools may compile and execute repository
code; this trust model is the same as invoking the selected test commands
directly.

Temporary task directories MUST be unique, permission-restricted where the
platform supports it, and removed after ordinary completion. A diagnostic mode
MAY retain them explicitly. Cleanup MUST operate only on paths created and
owned by the current invocation.

Captured child output MUST be bounded. Cancellation MUST target owned child
handles rather than reconstructed process identifiers. An interrupt MUST leave
the repository source and Git state unchanged and MUST report any retained
temporary artifacts.

The tool's verdict depends on unstable and versioned external interfaces.
Supported versions and parsed schemas are part of the correctness contract,
not installation trivia. Unknown versions MUST fail closed until compatibility
is proven.

## 8. References

### 8.1. Normative References

[RFC2119] Bradner, S., "Key words for use in RFCs to Indicate Requirement
Levels", BCP 14, RFC 2119, March 1997,
<https://www.rfc-editor.org/rfc/rfc2119.html>.

[RFC8174] Leiba, B., "Ambiguity of Uppercase vs Lowercase in RFC 2119 Key
Words", BCP 14, RFC 8174, May 2017,
<https://www.rfc-editor.org/rfc/rfc8174.html>.

[CARGOTEST] "cargo-test(1)", The Cargo Book,
<https://doc.rust-lang.org/cargo/commands/cargo-test.html>.

[NEXTEST] "About filtersets", cargo-nextest,
<https://nexte.st/docs/filtersets/>.

[NEXTESTLIST] "Test and binary lists", cargo-nextest,
<https://nexte.st/docs/machine-readable/list/>.

[LLVMCOV] "llvm-cov — emit coverage information", LLVM Documentation,
<https://llvm.org/docs/CommandGuide/llvm-cov.html>.

[CARGOLLVMCOV] "cargo-llvm-cov", cargo-llvm-cov,
<https://github.com/taiki-e/cargo-llvm-cov>.

[MUTANTFILTER] "Filtering functions and mutants", cargo-mutants,
<https://mutants.rs/filter_mutants.html>.

[MUTANTLIST] "Listing and previewing mutations", cargo-mutants,
<https://mutants.rs/list.html>.

### 8.2. Informative References

[SYN] "syn", docs.rs,
<https://docs.rs/syn/latest/syn/>.
