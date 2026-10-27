# Rust Test Isolator Architecture

Status of This Memo

This document specifies the initial architecture of Rust Test Isolator. It is
subordinate to [IDEA.md](IDEA.md). Decisions marked "proof spike" are not yet
adopted implementation facts: implementation MUST resolve them with executable
evidence before the affected mode is considered complete.

Abstract

Rust Test Isolator is a deterministic Rust CLI. It selects exact current Rust
functions directly, from one change selector anchored at the current Git
`HEAD`, or from the intersection of both operands. It maps each selected
function to exact unit and property-test contracts, plans isolated tasks,
delegates execution to existing Rust tools, parses their structured output,
and emits JSONL evidence. The `HEAD` shorthand selects pending checkout
changes when present and otherwise selects the current commit. It owns the
mappings and verdicts; Git, cargo-nextest, cargo-llvm-cov, LLVM, and
cargo-mutants remain replaceable boundary adapters.

Table of Contents

- [Section 1: Architecture Goals](#1-architecture-goals)
- [Section 2: Conformance Map](#2-conformance-map)
- [Section 3: Command Surface](#3-command-surface)
- [Section 4: Domain Model](#4-domain-model)
- [Section 5: Pipeline](#5-pipeline)
- [Section 6: Git Selector Resolution](#6-git-selector-resolution)
- [Section 7: Rust Function Discovery](#7-rust-function-discovery)
- [Section 8: Test Inventory and Contract Mapping](#8-test-inventory-and-contract-mapping)
- [Section 9: Task Planning and Scheduling](#9-task-planning-and-scheduling)
- [Section 10: Verification Adapters](#10-verification-adapters)
- [Section 11: Evidence, Failures, and Exit Status](#11-evidence-failures-and-exit-status)
- [Section 12: Module Shape](#12-module-shape)
- [Section 13: Testing Architecture](#13-testing-architecture)
- [Section 14: Reliability and Security](#14-reliability-and-security)
- [Section 15: Ratified Proof-Spike Decisions](#15-ratified-proof-spike-decisions)
- [Section 16: References](#16-references)

## 1. Architecture Goals

The architecture prioritizes five properties:

1. A narrow success has a precise meaning. It is never widened by an
   incidental test, merged coverage profile, or unrelated mutant kill.
2. Invalid or ambiguous source shapes fail before expensive commands run;
   recognized valid shapes outside function targeting are skipped explicitly.
3. Every decision has structured input and output that can be replayed in a
   unit test.
4. External tools perform compilation, test execution, instrumentation, and
   mutation. This project does not duplicate their semantic engines.
5. Parallelism changes latency, not the plan, evidence schema, or verdict.

The CLI contains no runtime LLM. An agent may choose a selector or act on the
result, but the command's plan and verdict are mechanical.

## 2. Conformance Map

| Idea requirement | Architectural carrier |
| --- | --- |
| Current checkout execution | `RepositorySnapshot` captures caller-owned inputs without requiring cleanliness |
| One effective Cargo configuration | validated `BuildConfiguration` shared by every phase |
| Optional selector anchored at `HEAD` | `GitAdapter` produces one normalized `ChangeSet` |
| Exact function queries | validated projections resolve to canonical `FunctionKey` values |
| Selected functions | changed functions intersect the optional query set |
| Non-targeting Rust changes | canonical skipped-construct records retained by discovery |
| Stable identity | structured `FunctionId`, never an external display name |
| Exact contract tests | nextest inventory plus convention validator |
| Separate coverage classes | independent `CoverageTask` artifacts and reports |
| Function-scoped mutation | structured mutant inventory, then checked CLI projection |
| Bounded concurrency | scheduler with explicit `JobLimit` |
| Aggregate or fail-fast | one task-state machine with two scheduling policies |
| Machine-actionable failures | versioned JSONL event and summary schemas |
| Fail closed | typed refusals at every unproven boundary |

## 3. Command Surface

The proposed initial command is:

```text
rust-test-isolator [--coverage] [--mutate] [--jobs N] [--fail-fast]
                   [--verbose]
                   [SELECTOR | --function FUNCTION... | --all-functions]
```

`SELECTOR` is at most one positional value. Its forms are `HEAD`,
`<start>..<end>`, and `<start>..`. Clap preserves the value, but selector
meaning belongs to the Git adapter rather than to a shell. A range's omitted
end normalizes to `HEAD`; a supplied end may use any expression that resolves
to the current `HEAD` commit. A range start is either a strict ancestor commit
or Git's exact canonical empty-tree object ID.

`--function FUNCTION` is repeatable. A short value is one exact
owner-qualified `FunctionKey::qualified` projection. A fully qualified value
has the form `<package>/<kind>:<target>/<function>`, where kind is `lib` or
`bin`. Ingress permits at most 256 queries, at most 4,096 UTF-8 bytes per query,
and at most 65,536 UTF-8 bytes across the query set. The CLI enforces those
limits incrementally, and the embedding boundary repeats the content-agnostic
check before root creation or evidence retention. Every query resolves against
the captured current checkout before any change filtering. A selector alone
keeps the existing change behavior;
functions alone directly select those current functions; and the combination
intersects the Git targets with the resolved function identities. With none of
these selection forms, the CLI supplies `HEAD` to every workflow. It does not
add `HEAD` to an explicit function-only or all-functions selection. The
exhaustive flag conflicts with both narrowing forms. It inventories the same
canonical current functions, selects every active supported function in every
production workspace member, and carries cfg-inactive functions as explicit
exclusions. Unsupported identity or activity, duplicate active identity,
malformed Cargo metadata, and unusable contracts
refuse before planning. The conventional `--` delimiter before the selector
is accepted but has no semantic effect.

With neither verification flag, the workflow runs the `test` task mode.
Either flag alone runs its named task mode. Both flags select Coverage followed
by Mutation: selection, discovery, and input capture happen once; Mutation
starts only after Coverage passes and an intermediate stability check succeeds.
`--jobs` is a non-zero integer and defaults to the platform's available
CPU count. `--jobs 1` is the supported serial form. `--fail-fast` changes task
scheduling and cancellation, not the definition of a passing task.
`--verbose` renders deterministically ordered skipped-construct diagnostics to
standard error; without it, those diagnostics are silent.

The first release reads no Rust Test Isolator configuration file and accepts no
Cargo feature, target-triple, profile, or package-selection overrides.
Preflight records each logical program boundary, exact reported tool identity,
and the fingerprint of the inherited environment that resolves it. The first
release does not separately claim a resolved executable pathname or file
digest. The validated effective configuration uses default features, the host
target, the test profile, and the Cargo package and target that own each
changed function. Every nextest inventory, relist, and execution boundary uses
the invocation-owned nextest configuration and passes
`--ignore-default-filter`, so repository or user runner policy cannot remove an
IDEA-required test.

Standard output is reserved for JSONL. Standard error carries progress and a
human summary. A future `--output-format` may add another structured format,
but plain prose must not become the default data interface.
Verbosity never changes the JSONL document or verdict.

## 4. Domain Model

The core model uses validated types rather than strings passed between stages.
Representative fields below describe identity requirements, not a frozen Rust
API.

### 4.1. Repository and Change Types

- `RepositorySnapshot`: canonical repository root, `HEAD`, current tracked,
  non-ignored untracked, and execution-relevant ignored input snapshot,
  repository-relative Cargo workspace root, effective build configuration,
  non-secret identities for the captured Cargo configuration graph, source
  lock, and inherited child environment, excluded invocation-owned output
  roots, and supported external-tool versions.
- `Selector`: original bytes plus `CurrentChange` or `BaseToHead` kind.
- `FunctionQuery`: bounded original projection plus an optional exact Cargo
  target qualifier.
- `FunctionQueries`: a non-empty canonically ordered query set.
- `TargetSelection`: exactly one of change, functions, changed functions, or
  exhaustive current functions.
- `ResolvedFunction`: original query, canonical `FunctionKey`, and selected or
  outside-change disposition.
- `SourceSnapshot`: empty tree, commit tree, or captured current checkout.
- `ResolvedChange`: selector, before snapshot, selected after snapshot, and
  normalized diff.
- `DiffHunk`: old and new path, old and new line ranges, and change kind.
- `ChangeSet`: canonically ordered normalized hunks from one resolved change.

### 4.2. Source Types

- `SourceRevision`: before or current.
- `ParsedFile`: logical module, bytes, syntax tree, and indexed owned spans.
- `FunctionId`: package, target, module path, optional owner identity, function
  name, current file, and current source span.
- `TraitPath`: base trait path plus a bounded ordered forest of recursive
  nominal type paths whose arguments attach only to each final path segment.
- `FunctionKind`: free function, inherent method, or supported trait method.
- `ExplicitInputs`: no receiver or value parameter, or at least one such
  runtime input; type and const generics do not count.
- `Visibility`: binary-entrypoint process contract, public-contract surface,
  or private implementation detail.
- `CfgActivity`: active, inactive, or unsupported under the effective build
  configuration, with the evaluated predicate evidence.
- `FunctionChange`: current identity, contributing hunks, and
  historical-to-current mapping evidence.
- `SkippedConstruct`: source path, construct description, owned byte range,
  and current or historical side.

The file and span contribute to disambiguation and diagnostics but are not
alone sufficient identity. Owner identity distinguishes same-named methods.

### 4.3. Test Types

- `TestBinaryId`: package, Cargo target, binary kind, and runner binary ID.
- `TestId`: binary ID plus exact fully qualified test name.
- `TestClass`: unit or property.
- `ContractPrefix`: validated module prefix derived from a public contract.
- `ContractSet`: target function, class, prefix, and non-empty ordered tests.
- `Contracts`: either a non-empty unit set alone or non-empty unit and property
  sets; absence is never encoded as an empty set.
- `TestInventory`: runner version plus all parsed test binaries and test IDs.

### 4.4. Execution Types

- `Mode`: test, coverage, or mutation task execution.
- `Workflow`: one of test, coverage, mutation, or coverage then mutation.
- `TaskId`: stable digest or canonical encoding of mode, function identity,
  test class, and contract scope.
- `Task`: a fully validated execution request with no discovery left to do.
- `TaskState`: planned or running before termination; passed, failed, refused,
  not applicable, cancelled, or unstarted after termination.
- `Observation`: bounded structured child result.
- `MutationApplicability`: a proven reason that candidate generation does not
  apply to a selected mutation task.
- `Verdict`: passed, failed, empty selection, or all tasks not applicable, with
  typed evidence for every non-passing state.
- `RunSummary`: repository snapshot, canonical plan, observations, and aggregate
  verdict.

## 5. Pipeline

One invocation moves through these phases:

```text
preflight -> resolve -> discover -> filter -> inventory -> map -> plan
          -> execute -> parse -> judge -> render -> postflight
```

Preflight records the repository, current checkout inputs, effective Cargo
configuration, and toolchain. Resolve converts an optional selector to one
normalized change set and parses the non-empty function-query carrier.
Discover attributes production hunks to current functions, or indexes the
current checkout for direct queries, under that same configuration. Filter
resolves every query to one canonical identity and intersects it with the Git
targets when both forms are present. Inventory obtains exact runnable tests.
Map constructs the required unit set and any applicable property set. Plan
expands each function into mode-specific tasks. Execute runs bounded child
processes. Parse translates tool output into domain observations. Judge applies
absolute pass criteria. Render emits JSONL and, only when requested, skipped
diagnostics. Postflight proves that `HEAD` and recorded inputs still match
preflight.

Cargo preparation is a closed preflight substage. Before its first Cargo probe,
it captures the complete inherited environment after the child scrub policy
and derives Cargo home from those same captured values. It verifies the exact
Cargo build identity before trusting the external-lockfile interface, then uses
that Cargo's `locate-project --workspace` result to select and canonicalize
one workspace at or below the Git repository. The repository-relative
workspace is recorded in `RepositorySnapshot` and `RunId`. Preparation then
captures that workspace's `Cargo.lock` as present bytes or explicit absence.
Present bytes are copied mode 0600 into the invocation root without
regeneration, then validated by the following metadata probe and later locked
Cargo children. Only an absent source lock invokes `cargo generate-lockfile`.
All later Cargo-aware probes and tasks run from the selected workspace and
share the prepared lock through `CARGO_RESOLVER_LOCKFILE_PATH`;
dependency-resolving commands also pass `--locked` directly or through the
driver's Cargo-argument interface. Nextest inventory and test execution pass
the captured host target and `test` profile explicitly. Coverage passes the
same target through cargo-llvm-cov and forwards `--cargo-profile test` to
nextest; cargo-nextest's distinct `--profile` option selects runner
configuration and is never used for the Cargo profile. Mutation disables
cargo-mutants configuration, selects profile `test`, and forwards the target
and lock options through cargo-mutants' Cargo-argument interface. Metadata uses
`--no-deps`, a disjoint
invocation-owned target, and the same lock environment. Postflight rereads the
selected workspace lockfile and complete captured Cargo configuration graph,
and recaptures the scrubbed inherited environment. The three independently
domain-separated fingerprints are required fields of `RepositorySnapshot`,
contribute to `RunId`, and appear in planned V5-and-later evidence; raw configuration
bytes, lock bytes, and environment values are not emitted.

Preflight also creates one mode-0600 nextest configuration below the owned
root. Inventory and every adapter that invokes nextest pass that file
explicitly. It selects an owned absolute store and replaces repository or user
nextest configuration, so neither unrecorded runner policy nor nextest's
default `target/nextest` store can enter the run.

Every phase takes immutable input and returns either validated output or a
typed failure. Planning completes before the first verification task starts, so
a late discovery problem cannot leave a misleading partial success.
After planning, phase composition is constructive instead: the sealed tasks,
all collected outcomes, and each later phase result travel together to
terminal rendering. A setup refusal seals every still-unobserved task as
`refused`; it never creates a blank child observation.

The impure shell is deliberately thin:

- filesystem access reads source and owns temporary directories;
- Git resolves revisions and emits diffs and historical file bytes;
- the process runner owns child handles, output limits, and cancellation;
- environment adapters supply available parallelism and the captured inherited
  lookup environment;
- a renderer writes already validated event objects.

All normalization, range intersection, identity, mapping, task expansion,
verdict, and ordering logic stays pure.

## 6. Git Selector Resolution

### 6.1. Preflight

The Git adapter finds the repository root, resolves `HEAD`, and captures the
tracked working-tree bytes and non-ignored untracked paths used as invocation
inputs. Index, working-tree, untracked, and ignored state are not cleanliness
preconditions. The index is recorded for evidence but does not supply executed
source bytes; Cargo and the test processes see the current working tree.
Invocation-owned output roots are recorded separately and excluded from input
stability checks.

All Git calls use argument vectors. No selector enters a shell program. Object
IDs returned by Git are parsed and then used for later calls.

Source acquisition distinguishes absence from failure constructively. A
successful `git ls-tree -z --full-name` query with one root-anchored literal
path proves either absence or one exact blob identity; only that identity is
then read. Non-zero exits, malformed listings, disappearing objects, and
non-UTF-8 content remain typed refusals. The identity-coupled source reader
caches the complete typed result for each tree and path, so discovery,
coverage preparation, and mutation attribution reuse the same proven bytes,
absence, or refusal without starting a later unaccounted Git child.
Later module-graph and discovery projections retain a non-empty, causal,
deduplicated sequence of successful acquisitions. Refusals that depend on
both conventional candidates or on several recorded claims therefore retain
the declaring source and every candidate observation instead of attributing
the result to one convenient child.

The checkout snapshot is a Git tree object built under an invocation-owned
index file: `read-tree HEAD`, then `add --all`, then `write-tree`, using the
repository's object store but never its real index. This capture is
deterministic (identical checkout bytes yield an identical tree OID), includes
non-ignored untracked paths, excludes ignored paths, and excludes index-only
staged content. The recorded inputs for drift checking are the `HEAD` commit
OID and this snapshot tree OID, recorded for every dispatch including explicit
ranges; postflight recomputes both and any difference is a stale-input
failure. An index-only change made mid-invocation is not drift, because the
executed bytes did not change.

### 6.2. Selector Semantics

`HEAD` is a `CurrentChange` selector. The adapter first asks whether tracked
working-tree bytes differ from the `HEAD` tree or any non-ignored untracked path
exists; the probe is exactly that pair (worktree-vs-`HEAD` differences plus
untracked presence), so the index never participates. Ordinary staged changes
participate because their bytes remain in the working tree; an index-only
change — whether its value is absent from the working tree or the working tree
still holds the `HEAD` bytes — dispatches clean, does not become executed
source, and never enters the snapshot.

When pending checkout changes exist, the before snapshot is the `HEAD` tree and
the after snapshot is the captured current checkout. Untracked paths are
represented as additions from absence. When no pending checkout change exists,
the after snapshot is the `HEAD` tree and the before snapshot is its first
parent's tree. For a merge commit that is `HEAD`, this is parent one: the state
of the current branch immediately before the merge. For a root `HEAD`, the
before snapshot is Git's empty tree. A fast-forward is indistinguishable from
an ordinary commit series, so `HEAD` selects only its current change; selecting
the complete fast-forward requires an explicit base.

An explicit selector has the form `<start>..<end>` or `<start>..`. The adapter
normalizes an omitted end to `HEAD`, peels the end to a commit, and requires
its object ID to equal the current `HEAD`. An annotated tag end that peels to
`HEAD` is accepted. The exact canonical empty-tree object ID is the only start
that bypasses commit peeling and ancestry: it produces the existing empty
`SourceSnapshot` and selects the complete endpoint tree as additions. Every
other start peels through `rev-parse --verify <expr>^{commit}`; blobs and trees
refuse, and an unresolvable expression such as `HEAD^1` at a root commit
refuses with no special casing. A commit start must be a strict ancestor of
`HEAD`; equality is an identity-empty range, and a valid non-ancestor is
refused. Strictness is two checks in order, because
`merge-base --is-ancestor` treats equal commits as ancestors: the
identity-empty refusal fires on object-ID equality first, then the ancestor
probe decides the non-ancestor refusal. The probe's exit statuses must be
distinguished: 1 means not an ancestor; greater than 1 is an operational
error, never a refusal. Pending checkout changes may affect execution and
current-source mapping but do not widen an explicit range's hunks.

Missing starts, invalid or non-commit expressions other than the exact
canonical empty tree, non-`HEAD` ends, explicit nonexistent parents such as
`HEAD^1` at a root commit, standalone historical revisions, multiple
selectors, three-dot ranges, exclusions, and other revision set syntax are
unsupported initially.

### 6.3. Function Query Composition

Function-query parsing is independent of Git revision parsing. A short query
retains one bounded exact owner-qualified projection. A fully qualified query
parses its package, `lib` or `bin` target kind, target name, and exact function
projection into validated fields. Slashes delimit those fields and therefore
cannot occur inside a function projection. Globs, regular expressions,
substrings, and source positions are not accepted query forms.

Resolution indexes supported functions in the captured current checkout. A
short query matches the exact `FunctionKey::qualified` projection and must be
unique across the workspace. A qualified query additionally requires exact
Cargo-target equality. Missing, inactive, unsupported, and ambiguous queries
are typed pre-plan refusals. Multiple spellings that resolve to one key
deduplicate by that key.

The closed target-selection carrier has three variants: change, functions,
and changed functions. The last computes the canonical set intersection after
both operands resolve. Every query is retained with a selected or
outside-change disposition. An empty intersection is an explicit
`empty_selection`, not a query failure, while a malformed or unresolved query
can never become a successful empty result.

### 6.4. Diff Normalization

The adapter requests or constructs machine-parseable name-status, rename, and
zero-context hunk data for the selected snapshots. It retains original selector
evidence while canonicalizing paths and ranges. Equivalent hunks may be
coalesced.

Normalization is deterministic: paths use repository-relative byte ordering,
ranges use start/end ordering, and functions deduplicate by `FunctionId` after
historical mapping succeeds. A normalized change carries the name-status kind
(added, deleted, modified, or a rename with its score; unknown status letters
fail closed) plus zero-context hunks keyed by the after path (the before path
for deletes). Pure renames carry zero hunks; untracked additions surface as
additions from absence. Production normalization must also handle Git's
quoted-path output and binary modifications, which the spike fixtures
deliberately did not exercise.

## 7. Rust Function Discovery

### 7.1. Workspace and Module Context

Cargo metadata supplies package roots, targets, and workspace membership. A
module index relates source files to logical module paths. A path that belongs
to several enabled targets is either represented with distinct target
identities or refused; it is never silently assigned to the first match.

Active out-of-file module declarations follow Rust's conventional
`name.rs`/`name/mod.rs` search or one explicit `path` attribute. A direct
attribute is relative to the declaring source file; an attribute inside an
inline module is relative to that inline module's attributed directory.
Active `cfg_attr` paths use the same rule. Missing, malformed, escaping,
multiply active, or configuration-undecidable paths fail closed, while an
inactive attributed path does not replace conventional resolution.

The ratified parser is `syn` 3.0.3 with full parsing plus proc-macro2
span locations (Stage 0.4 spike): `Spanned::span().byte_range()` yields
byte-exact owned spans — outer attributes including documentation comments,
qualifiers, generics, signature, where clause, and body — for every supported
free-function and method shape, proven by slice-and-compare fixtures. No
compiler-derived source map is needed for the default mode. The major version
is also forced: clap_derive pins syn 3 and duplicate crate versions are
denied. Two API deltas from syn 2 worth noting: `ItemImpl::trait_` drops the
polarity member (negative polarity lives in the impl's modifiers), and
same-named methods are distinguished through the owner identity rather than
span heuristics.

### 7.2. Configuration Activity

Discovery evaluates every candidate function's own and ancestor `cfg` and
`cfg_attr` attributes against the validated `BuildConfiguration`. The
evaluation set comes from `cargo rustc` with explicit `--locked`,
`--profile test`, `--target <host>`, `--package <package>`, target selector,
and `-- --print cfg` arguments for every production library and binary target
reported by metadata. That compiler-visible
set includes the selected profile, Cargo-resolved default features, rustflags,
and build-script cfg output. Production discovery removes the `test` name atom:
the test profile may report it because contract binaries compile with
`cfg(test)`, but it must not activate test-only functions or impl blocks as
production targets. Other built-in names and key-value atoms remain exactly as
reported. Targets in one package must report the same set
because the public carrier is package-scoped; disagreement fails closed. A
false predicate makes the
function a recognized non-targeting skip. An unknown predicate, custom
configuration outside the built-in and feature universes, or attribute shape
that the adapter cannot evaluate completely is also skipped; it never degrades
into an active assumption.

`syn` supplies attribute syntax but not compiler semantics; the ratified
evaluator (Stage 0.4 spike) is a Kleene three-valued interpretation over the
built-in predicate universes: a predicate whose result is decided by proven
operands evaluates definitively even beside an unknown atom (`all` with a
false operand is inactive; `any` with a true operand is active), and an
unknown atom stays unknown exactly when the result genuinely depends on it —
so unknown never degrades into a wrong definite answer. Predicate heads outside
`all`/`any`/`not`, non-string values, multi-segment paths, atoms outside the
built-in universes (every custom or build-script cfg), and any applied-position
meta whose head is `cfg` or `cfg_attr` but whose shape is not a plain
evaluable `cfg` list — including nested `cfg_attr` — classify as unknown.
Production populates the universes from `rustc --print cfg` validated against
the built-in tables; that acquisition step is what `syn` cannot supply.

### 7.3. Owned Spans

An owned span covers outer attributes, qualifiers, generic parameters,
signature, where clause, and body. A changed current range that intersects an
owned span selects that function. One hunk may select several spans.

Methods also retain a separate selection-only span for their enclosing impl
header, including its attributes, generic parameters, trait and self types,
where clause, and opening brace. Inner impl attributes are included. A header
change selects every method of that impl on both current and historical sides.
The method's executable span remains unchanged for coverage and mutation
ownership; a body-only change does not select sibling methods. A zero-width
deletion point at a header boundary selects the impl's methods, consistent
with the fail-safe boundary rule for function spans.

The discovery index classifies, rather than discards:

- production function-owned ranges;
- test-module ranges;
- recognized non-targeting production ranges, including module-level items,
  fields, macros, generated ranges, inactive or unknown functions, plus valid
  identities outside the supported exact test-naming model's grammar or bounds,
  including raw, non-ASCII, overlong, and overdeep identities; and
- parser-confirmed semantically inert whitespace or non-documentation comments.

Only active, uniquely identified functions become targets. Test-only changes
and semantically inert comments or whitespace are explicitly ignorable.
Recognized non-targeting intersections become canonical `SkippedConstruct`
records; documentation comments and attributes are not inert. A mixed diff
still selects every supported function while retaining the skipped records. If
all hunks are ignorable or skipped, the run emits the IDEA-defined
`empty_selection` outcome and states that it performed no function
verification.

Every syntactically valid selected Rust change is therefore admissible without
guessing its dependency impact. Discovery does not ask rust-analyzer to expand
dependencies and does not widen a skipped construct to the whole crate. A
source read or parse failure, an impossible hunk-to-source range, or ambiguous
function identity remains a typed discovery failure.

Direct function selection traverses the same Cargo module index, effective cfg
configuration, source parser, and identity projection as changed-function
discovery. It reads the captured current-checkout tree and constructs no
historical `FunctionChange` evidence. Range composition retains the ordinary
changed-function provenance first, then filters its canonical target set; it
never widens a range to another current function.

### 7.4. Historical-to-Current Mapping

For the selected change, the adapter parses its before and after file versions.
When the selected after state is the `HEAD` tree but the execution checkout is
dirty, it also parses the current file version. Added and modified functions
are related to current functions by structured module, owner, and item identity,
with Git rename information retained. Line-number proximity is corroborating
evidence only.

A deleted function has no current target and is retained as a skipped
historical construct. Moves with competing candidates, renames not expressible
by a unique supported identity, and other ambiguous mappings fail with all
candidate evidence. The tool does not verify a nearby function as a fallback.

## 8. Test Inventory and Contract Mapping

### 8.1. Inventory

The nextest adapter asks cargo-nextest for its machine-readable test and binary
list. The list document carries no schema-version field, so schema acceptance
rides entirely on the pinned tool version. The parser retains the package,
target, binary ID, ignored state, filter-match status, and exact fully
qualified test name. The document's `test-count` counts listed tests, not
matches: the matched set is the testcases whose `filter-match.status` is
`matches`, zero matching tests is decided from that set before execution, and
a zero-match `nextest run` exits 4. The parser fails closed on any mismatch
reason outside the proven set (`ignored`, `expression`, `default-filter`).

Execution filters are derived from validated `TestId` values as
`package(=<pkg>) & ((binary_id(=<binary>) & test(=<name>)) | ...)`.
`PackageName` admits an ASCII letter followed by ASCII alphanumerics, dashes,
or underscores; `RunnerBinaryId` retains nextest's validated suite identity;
and `TestName` admits one or more `::`-joined ASCII identifier components.
The renderer projects those closed types without a second string-validation
state. Both qualifiers are required because an unqualified `test(=...)`
filter can match across packages and across multiple test binaries in one
package. The initial inventory lists each package owning selected functions
separately with `--package`, using the same package scope as that owner's
exact-selection relists and executions. Combining selected packages into one
Cargo build could unify features and hide or invent required contracts.
A root package cannot hide a selected member, and unrelated members do not
compile merely to discover or run those contracts.
`--ignore-default-filter` is REQUIRED: a repository
`.config/nextest.toml` `default-filter` otherwise silently masks an exactly
selected test. A required test listed `ignored: true` still mismatches with
reason `ignored`; the adapter refuses before execution rather than passing on
a skipped required test. A string predicate is only a serialized projection;
after projection, the adapter compares the selected list back to the intended
set before running tests.

### 8.2. Public Contracts

For a public function named `try_new` in module `crate::widget`, accepted unit
tests have the structural prefix `crate::widget::tests::try_new`; property
tests use `crate::widget::proptests::try_new`. An inherent `RunId::try_new`
uses `tests::run_id::try_new`, while `<fmt::Display for RunId>::fmt` uses
`tests::run_id::fmt::display::fmt`. Full type and trait paths retain their `::`
component boundaries, with each owner component projected to Rust's snake-case
module spelling. Function names remain exact and case-sensitive.

A supported generic trait argument is a bounded recursive nominal type path
retained in canonical identity. Its top-level carrier path is projected after
the function; nested arguments remain in identity and make a lossy equal or
ancestor-related namespace projection refuse before inventory. Therefore
`<From<process::Error> for Error>::from` uses
`tests::error::from::process::error`, while the `selection::Error`
implementation substitutes `selection` for `process`. The structured
`TraitPath` retains the complete recursive argument forest even though the
Rust module projection contains only ordinary top-level carrier components.
If different structures project to an equal or ancestor-related prefix, the
ordinary projection preflight refuses them before inventory.

For a nested example,
`<TryFrom<Dag<NestedWorkflow<T>>> for Workflow>::try_from` uses
`tests::workflow::try_from::dag`. Model ingress
consumes the shared node budget before allocating each retained child. Source
indexing validates and counts the complete recursive argument forest into a
typed carrier without allocating its textual rendering, then renders that
bounded carrier without further refusal states. Both refuse the first node
above the shared 16-node ceiling. The model parser is the public
construction boundary; the private legacy projection that removes arguments
preserves a valid already-constructed value. Lifetime, syntactically explicit
const, associated-constraint, parenthesized, qualified-self, reference, tuple
and other non-path arguments, and generics on non-final path segments remain
non-targeting. Source indexing does not perform Rust namespace resolution, and
Syn represents a bare const name as a type path. A bare single-segment argument
whose spelling matches an impl const parameter or a const item declared in the
current or an enclosing inline module therefore also remains non-targeting as
syntactically ambiguous. This refusal is conservative even when a same-spelled
type exists and rustc would resolve that particular program to the type. Other
bare paths are accepted as nominal source syntax, not as evidence that the
parser resolved their semantic namespace.

#### Reference and Lifetime Projection

Implementation qualification is tracked in the reference/lifetime stage in
PLAN.md. Existing nominal-only identities and projections remain unchanged.

Extend the bounded argument model with an ordered generic-argument distinction
between types and lifetimes. A type is either the existing nominal path or a
reference containing mutability, an elided or explicit lifetime, and a supported
referent type. Nominal paths recursively contain generic arguments. Use typed
constructors; do not introduce an arbitrary Rust token-string fallback.
Explicit lifetimes distinguish named identifiers, static, and placeholder forms.
Preserve spelling and occurrence positions without binder renaming or semantic
lifetime inference. Reject malformed syntax at ingress.

Keep the aggregate 16-node budget. Each nominal argument node, reference node,
and explicit lifetime occurrence consumes one node; an elided lifetime adds
none. The trait root remains excluded. Count before allocating retained children
or rendering source identity, preserving the existing nominal-only boundary.

For an implementation on `RoutingInput`, the proposed prefixes are:

| Trait argument | Unit contract prefix |
| --- | --- |
| `Input` | `tests::routing_input::try_from::input` |
| `&Input` | `tests::routing_input::try_from::shared_ref::input` |
| `&mut Input` | `tests::routing_input::try_from::mut_ref::input` |
| `&str` | `tests::routing_input::try_from::shared_ref::str` |
| `&'a Input` | `tests::routing_input::try_from::shared_ref::input` |
| `&&Input` | `tests::routing_input::try_from::shared_ref::shared_ref::input` |
| `&mut &Input` | `tests::routing_input::try_from::mut_ref::shared_ref::input` |
| `Wrapper<&Input>` | `tests::routing_input::try_from::wrapper` |

Replace `tests` with `proptests` for property contracts. For each top-level type
argument, emit its leading reference markers, then its nominal carrier path;
concatenate projections in argument order. Skip top-level lifetime arguments.
Once the nominal carrier is reached, its nested arguments remain exclusively in
structured identity, preserving existing nested-generic projection behavior.
A trait with only lifetime arguments adds no argument namespace components.

Markers are ordinary namespace components, not an escaping scheme. A nominal
path such as `shared_ref::Input` can collide with `&Input`; the existing complete
projection preflight must reject equal and ancestor-related prefixes. The same
refusal covers lifetime-only distinctions and hidden nested arguments. Never
resolve a collision by widening test selection or adding an ad hoc suffix.

Source discovery, historical/current matching, function queries, function keys,
tasks, and run evidence must use the same validated identity. Reference syntax
must not be accepted by discovery before its downstream representation is ready.
Mutation and coverage adapters must either match that identity exactly or return
an explicit unsupported/refusal result; no name-flattening fallback is allowed.

Schema V15 carries the extended owner shape without redefining frozen schemas.
Select V15 when an owner in tasks, queries, inactive exclusions, or invocation
query provenance requires it. Combined summaries use the newest phase schema,
with V14 as their minimum. Preserve existing nominal-only output.
For newly supported owners, older schema renderers must refuse the whole
requested document before emission rather than silently erase references or
lifetimes. Existing legacy handling for nominal-only owners remains unchanged.
All structured owner coordinates, including query and refusal provenance, must
retain the extended identity in the new schema.

Exactly one test-function name MUST follow the prefix. At least one exact unit
leaf is required. At least one property leaf is required when the function
accepts a receiver or value parameter. For a function with no such input,
property tests are optional; when present, they remain part of the enforced
contract.

The public mapper constructs only this one exact prefix per class. It never
adds a sibling public function's prefix, even when that sibling's tests call
the target, so default, coverage, and mutation tasks cannot borrow incidental
credit from another public contract.

Discovery projects this owner-qualified namespace for every relevant public
function before test inventory is acquired. If distinct source functions
project to one prefix, such as owners `Url` and `URL` both projecting to `url`,
or one prefix is a structural ancestor of another, such as `tests::url` and
`tests::url::parse`, the preflight reports every conflicting identity and
prefix and refuses before any runner process. The same preflight applies when
a direct function query selected only one member of the conflicting group.

### 8.3. Private Functions

A private function does not map to `tests::<private_name>`. The mapper finds
all production-active public provider functions in the same production source
module that are eligible for contract mapping and maps their contract modules.
Section 7.2's activity projection removes `cfg(test)` and excludes every
otherwise inactive function before this scope is constructed. Unit scope is
always required. Property scope is required when any public contract in the
module accepts an explicit runtime input and optional when all accept none.
Authored optional properties are still enforced. Default tasks combine the
applicable sets; coverage and mutation modes isolate each applicable class.
Empty public scope is a contract failure: it means production discovery found
no eligible production-active public provider function in the module. Missing
tests below an existing provider's prefix are instead a missing-class refusal
and are repaired only below that provider's exact owner-qualified namespace.

A test module or leaf below the private function's own projected name is not a
contract and does not enter either class. An empty eligible-provider scope is
a structural refusal, not proof of dead code. If the private function is
reachable only through genuine production entrypoints or public interfaces
outside the eligible scope in a supported production configuration, including
a child module's public interface or a binary entrypoint, it must be
refactored so an eligible production public contract in the same Cargo target
and logical module reaches it, and that provider's exact contract must be
authored. Before removing it, the owner must prove it unreachable through
every genuine production entrypoint and public interface in every supported
production configuration, including other logical modules. Widening private
visibility merely for RTI eligibility, a test-only public API, or a direct
private-function contract module is never a repair.

If an eligible provider can reach the private function with a genuine
production-valid input but its current exact contract does not, that
provider's exact contract must be strengthened to witness the reachable
behavior.

The mapping alone proves only convention scope, not dynamic reachability.
Coverage and mutation observations supply that proof: the private function must
have zero uncovered items in each coverage class, and its mutants must satisfy
the adopted mutation policy independently through the public unit contracts
and the public property contracts. Default mode makes no dynamic-reachability
claim.

## 9. Task Planning and Scheduling

### 9.1. Plan Expansion

For every deduplicated target:

- test mode creates one task containing the unit set and any property set;
- coverage mode creates one unit task and, when present, one property task; and
- mutation mode creates one unit task and, when present, one property task.

The planner sorts by package, target, module, owner, function, mode, and test
class. Task IDs and the final summary therefore remain stable across scheduler
completion orders.

Planning validates that every present contract set is non-empty, every tool
version is supported, every external projection round-trips to the intended
identity, and every output location is uniquely owned. An invalid plan never
starts.

### 9.2. Scheduler

The scheduler maintains a bounded queue and owns every child handle. A task
receives a unique, permission-restricted temporary root and bounded output
buffers. Coverage tasks also receive distinct LLVM profile, target, and report
paths. Mutation tasks receive distinct build, output, and report paths for each
test class. The outer scheduler obeys the requested `--jobs` limit, while every
cargo-mutants execution receives the explicit fixed inner limit `--jobs 1`.
The two limits are independently visible, so the effective process count is
understandable.

Every child receives task-owned build and report paths outside the repository,
including an external `CARGO_TARGET_DIR`. Every Cargo child in the invocation
also receives the same invocation-owned `CARGO_RESOLVER_LOCKFILE_PATH`, so
disjoint build roots cannot independently resolve different dependency graphs.
The prepared lock is the only resolution authority: inventory, test, coverage,
and mutation commands carry `--locked`; inventory and all verification tasks
also reproduce the captured host target and `test` profile explicitly. Metadata
is the pinned
`cargo metadata --no-deps` interface and receives the same external lock and
target environment.
An adapter that cannot prevent its tool from writing inside the repository is
unsupported until the relevant proof spike establishes an equally strict
owned-output boundary. Child tools therefore do not modify the permitted
pre-existing workspace target directory.

Coverage passes the task's exact `--package` at the cargo-llvm-cov driver
boundary before forwarding the one-class filter to nextest. A contract selected
from any member is built from the workspace root without compiling unrelated
workspace members.

Without fail-fast, every task reaches a terminal state. With fail-fast, the
first decisive failure closes the admission queue and requests cancellation of
running children. Child-exit races are resolved by the state machine, not by
wall-clock assumptions. Planned tasks not admitted are `unstarted`; admitted
tasks terminated by policy are `cancelled`. A post-plan runner refusal with
no child observation is `refused` and is decisive for fail-fast.

Signal handling requests the same owned-child cancellation path and still
attempts postflight and final-summary emission. Terminalization snapshots the
cancellation authority only after cleanup. If that authority is poisoned, the
summary records `indeterminate` termination and the status fails closed.

## 10. Verification Adapters

### 10.1. Test Adapter

The default adapter runs cargo-nextest with the prevalidated union of the exact
unit and any property `TestId` values for one function. It rejects default
filters or ignored-test behavior that would silently remove a required test.
Both list and run select the task's exact `--package` and pass the mandatory
`--ignore-default-filter`; the list round-trip fails before execution when an
intended ignored test is not in the matched set.

Pass requires successful runner startup, the exact intended selected set, and
all selected tests passing. The run requests cargo-nextest 0.9.122's
`libtest-json-plus` result with `--message-format-version 0.1` and the exact
`NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1` opt-in. Standard output uses the 16 MiB
structured-capture boundary. The parser accepts interleaved and repeated suite
sessions but requires exactly one start and terminal event for every intended
test and one summary for every suite session. A test outside the exact selected
set is accepted only when the preceding exact relist proves that identity is an
ignored mismatch and its events cannot represent execution. Suite counts must
account separately for those proven filtered ignored tests and the selected
results. Malformed, unknown, missing, duplicate, unexpected, executed-filtered,
negative-duration, overflowing, or truncated results become an observed runner
failure. A skipped required test becomes a typed verification failure. A
successful process exit that reports a failed test is also a runner failure.
Runner summaries therefore determine the verdict together with the process
completion; an exit code alone can never produce a pass.

### 10.2. Coverage Adapter

Each coverage task runs only one function's one test class through
cargo-llvm-cov and nextest. The profile is passed after the `nextest`
subcommand as `--cargo-profile test`: pinned cargo-llvm-cov 0.8.7 otherwise
translates its top-level `--profile test` into nextest's unrelated
configuration-profile selector. A real pinned-tool witness rejects that former
composition and passes the Cargo-profile form. The adapter requests LLVM JSON
and branch coverage. Branch
coverage requires a nightly toolchain (`-Z coverage-options=branch`); the
ratified pin is `nightly-2026-09-03`, including Cargo
`1.100.0-nightly (b2e9d5f9d 2026-09-02)` and rustc
`1.100.0-nightly (2e2b193f8 2026-09-02)`, and the accepted export schema is
`llvm.coverage.json.export` version 3.1.0 only. The stable-fallback trap is
load-bearing: without `--branch`, branch arrays are empty and the summary
branch count is zero — indistinguishable from branch-free code — so the
branch dimension MUST NOT be trusted until the toolchain pin is verified.
Function names in the export are mangled; attribution uses file names and
region spans. Task isolation needs no profile-variable juggling: disjoint
per-task `CARGO_TARGET_DIR` and report paths keep concurrent tasks fully
separate, proven by concurrent-run fixtures.

For a public target, the nextest filter contains only that target's exact
owner-qualified leaves; sibling public leaves never execute in the task and
therefore cannot contribute incidental coverage. Private targets instead use
the mapper-proven eligible production-active same-module public contract set.

The adapter parses files, functions, regions, lines, and branches, normalizes
paths, and intersects coverage locations with the target function's current
owned span. It reports every zero-count target item by dimension and location.
No task profile is merged with another task profile. Percentages do not appear
in enforcement, JSONL events, or human summaries; verdicts and reports use only
absolute located coverage items.

LLVM may report several generated functions for one generic source function.
The initial verdict unions their source-level locations and says so in the
summary. It does not claim per-monomorphization coverage.

### 10.3. Mutation Adapter

Mutation planning first invokes cargo-mutants list mode with JSON. The parser
maps each reported mutant's structured file and function span back to the
target `FunctionId`. A structurally valid candidate with `function: null` is a
recognized non-function candidate and cannot enter attributed mutation tasks,
but its reported name remains in the complete external inventory so an exact
relisting must exclude it rather than silently discard it before equality.
Cargo-mutants may render an
associated function as an owner-qualified display name; the adapter projects
that display to the final item identifier for target matching while retaining
package, file, function span, mutation span, and full candidate name as the
attribution authority. Unrelated listed functions are filtered, but a
candidate claiming a requested identity with a different function span fails
closed. Only mapped candidates enter the task.
The initial and global proof listings pass `--workspace`, so a root package's
default-member set cannot hide candidates owned by a member package. Each
target proof listing and execution instead passes the exact owning `--package`;
this narrows the tool without changing Cargo's default feature selection.

The global proof domain is closed as `Empty | Exact`. `Empty` is inhabited only
when the complete pinned workspace listing succeeds and exact structural
attribution assigns zero candidates to every requested target; it starts no
global or target listing child. Each affected target still produces its unit
task and optional property task, and those tasks terminate as
`not_applicable/no_generated_mutants` without an execution child. A zero target
function set remains the separate `empty_selection` run result. Any inability
to prove candidate absence remains a refusal.

Execution selection renders an anchored alternation (`^(?:...|...)$`) from the
validated candidate names, escaping ONLY the regex metacharacter set — blanket
escaping breaks selection because the engine reads sequences such as `\<` as
word-boundary assertions. The mandatory second list operation then proves the
projection selects exactly the intended set; this round-trip is what caught
the escaping hazard and it stays a hard requirement.
Candidate regexes are necessary but not sufficient because cargo-mutants
27.1.0 does not apply them to every candidate kind. Attribution therefore
retains each selected function's exact captured line span. The adapter writes
an invocation-owned synthetic unified diff whose inserted new-side lines are
exactly the union of those spans, using the descriptor-confined create-new
artifact boundary. Global proofs pass the global span diff; target proofs and
executions pass that target's span diff. Every non-empty proof or execution
command supplies both `--re` and `--in-diff`. Global and target relistings must
reproduce the complete reported count and structured candidate set; execution
reuses its target's proven file, regex, and owned diff.
The pinned real-tool witness demonstrates that regex-only selection leaks an
unrelated struct-field mutant and that the line-span intersection excludes
that out-of-span candidate. A separate same-line witness retains a non-function
candidate on a selected line and requires the equality proof to refuse it.
Captured source is shared once per file across projection spans. Rendering
builds a bounded diff document, checking each append before growth and stopping
on refusal. Artifact creation reserves the complete admitted input, then
commits aggregate accounting only as the owned descriptor accepts bytes. Any
unwritten reservation is refunded, and a write refusal retains the canonical
relative path plus its typed artifact cause.
The initial listing is deliberately workspace-wide and carries neither a file
nor a regex constraint. Global proof listings constrain the exact source files
and candidate regex plus function line spans across the workspace. Target proof
listings and executions constrain the exact owning package, source file,
candidate regex, and target line span. The line projection excludes candidates
outside selected lines; candidates sharing those lines still require exact
structured relisting equality.
For a public function, the task's matching unit or present property contract set is the
test filter. For a private function, all public contracts of the task's test
class in the containing module are the filter.

The result parser accounts for every planned mutant from
`mutants.out/outcomes.json` under an invocation-owned `--output` directory —
exit codes are lossy (3 with timeouts present, 2 missed-only, 0 clean) and
never decide verdicts. The outcome vocabulary is closed (`Success` baseline,
`CaughtMutant`, `MissedMutant`, `Timeout`, `Unviable`); anything else fails
closed. Test filters forward via `--test-tool nextest -- -E <filterset>`.
The planned unit and property tasks run the same mutant set, but their build
artifacts, output directories, reports, and verdicts remain isolated. Each
class independently requires zero missed mutants and zero unaccounted planned
mutants; one class cannot borrow the other's result, and no merged mutation
verdict exists.

The ratified policy: unviable mutants are accounted, non-gating, and
mandatorily reported (they measure the type's constructibility, not test
strength); timed-out mutants are a distinct outcome and FAIL (the verdict is
budget-dependent, so the adapter always passes an explicit 120-second
`--timeout` to make the budget deterministic). The original 10-second spike
budget was insufficient for a valid self-dogfood baseline that ran 44 tests
for a private function's module-wide public contract. The later 60-second
budget also became insufficient when the required serial self-dogfood baseline
ran 42 module-wide tests; 120 seconds is the smallest accepted current budget.
Each mutation test run also forwards `--max-fail=1:immediate` so the first
failing selected test terminates tests still running; a mutant that only hangs
still times out and fails.

The mutation adapter does not imply the coverage verdict. The combined
workflow preserves the distinct claims: it executes Coverage first, checks
input stability, then executes Mutation through the existing adapter. Its
phase outcomes contribute to one final workflow verdict.

## 11. Evidence, Failures, and Exit Status

### 11.1. JSONL

Every standalone planned stdout line is a self-contained schema-V13 object with at least:

- `schema_version`;
- `event`;
- `run_id`, defined as a deterministic digest of the repository snapshot,
  effective build configuration, captured Cargo configuration, source-lock,
  and inherited-environment identities, normalized target selection, mode,
  CLI options, and supported tool versions;
- `cargo_execution_inputs`, containing non-secret configuration-graph,
  source-lock, and inherited-environment fingerprints;
- stable task or run identity;
- repository `HEAD` and target-selection evidence;
- tool names and versions relevant to the event; and
- typed result or failure data.

Every planned-task failure object also carries what was checked and found, an
embedded structured target identity, its exact contract classes, the exact
relevant tool table, and the next useful corrective action required by IDEA.
The structured identity includes the canonical function `name` and a closed
`owner`: free, inherent with `type_path`, or trait with `trait_path` and
`type_path`. Schema V11 retains every supported generic type-path argument in
the trait path. Rendered target names remain presentation only.
An observed child retains its exact program and argument boundaries with
command state `attempted`; a refusal before the process boundary records
`not-observed` rather than a fabricated command. The deterministic `run_id`
correlates evidence; it is not a unique temporary-directory name and identical
invocations intentionally share it.

Schema V9 adds one closed `selection` object. A planned selection records
change, functions, or changed-functions kind; the original and normalized Git
selector when one is present; every original function query; every resolved
canonical function identity; and each query's selected or outside-change
disposition. Query order, duplicate equivalent spellings, and the command-line
`--` delimiter do not enter `run_id`. The normalized resolved query set does
enter it, including valid outside-change identities, so distinct empty
filtered requests remain distinguishable. A taskless `invocation_failure`
instead preserves the bounded raw selector and query list without claiming
resolution. Its three non-empty shapes use the same kind names; the
taskless-only `missing` kind records an invalid embedding request with neither
operand. The CLI rejects that shape before constructing a request and emits no
JSONL for it. V1 through V8 rendering remains byte-compatible and is available
only for legacy selector-backed compatibility fixtures.

Schema V10 adds explicit mutation applicability without changing the V9
selection object. A task with no generated candidates records state
`not_applicable` and
`mutation_applicability: { status, reason, candidate_count }`; an all-such run
records aggregate verdict `not_applicable`. V1 through V9 rendering remains
byte-compatible: their compatibility renderers project this state onto the
prior `passed` task with blank observation and explicit empty mutation evidence
and the prior `passed` aggregate verdict.

Schema V11 adds supported recursive nominal trait arguments to structured owner identity
without changing any non-colliding V1-through-V10 document. V7 through V10
project such an owner to the base trait path they historically carried; V11
retains the ordered generic type-path arguments. The versioned projection is
shared by run identity, normalized selection, task and target displays, nested
failure and refusal evidence, structured owner detail, and contract prefixes.
Canonical identity, task, and contract-scope sets
are ordered after this versioned projection. Before a legacy document is
composed, the renderer proves that the projection is injective over the
current task set. Two distinct current tasks that project to one legacy task
identity refuse the whole document before any event is emitted; their terminal
outcomes are never merged, deduplicated, or aggregated. Non-colliding
projection preserves the published V1-through-V10 run identity, task-event,
summary-entry, and contract-scope order. The normalized selection array retains
caller-query order.

Schema V13 adds `all-functions` to the closed selection kind. Its planned
selection contains separate canonically ordered `functions` and `exclusions`
arrays. Selected entries retain complete structured function identity and an
explicit selected disposition. Exclusions retain the same identity, an
excluded disposition, and `cfg-inactive` with its predicate. The taskless form
records only the exhaustive kind for valid requests and retains every
contradictory raw selector or query on an invalid request. V1 through V12
rendering remains frozen.

Schema V12 adds the `binary-entrypoint` contract visibility for admitted
standard root binary entrypoints. Both unit and property contracts are required
from integration-test binaries of the same package and target name, even when
the Rust signature has no explicit parameters. V1 through V11 refuse planned
reports containing binary-entrypoint targets before composing any event.
Standalone production runs emit V13; combined runs end with V14.

Legacy contract-prefix projection has a second, independent integrity rule.
Within each contract class, equal projected prefixes retain the frozen
V1-through-V10 canonicalization behavior: they become one ordered scope entry
whose test count remains explicit. After that equality quotient, the remaining
typed projected prefixes MUST form a strict antichain. The frozen carrier
`Ord` remains the published legacy wire order. Preflight uses a separate
lexicographic comparison of the module path followed by the flattened
`owner_path ++ contract` sequence. This makes every proper descendant interval
contiguous for an adjacent-pair proof without reordering safe sibling scopes
on the wire. If either distinct projection is a structural prefix of the
other, the ancestor would claim the descendant's tests; the renderer therefore
refuses the whole legacy document before composing its first event. The
invariant-bearing refusal derives the projected pair from both exact current
source prefixes and names the schema and class. V11 does not use this lossy
projection and retains its exact current prefixes.

An adapter cannot discard that observation during a later projection:
nextest listing retains it through inventory parsing and selection round-trip,
and mutation execution retains it through outcome parsing and accounting.
Either later refusal becomes an observed failed task with the attempted
command, never an observation-free runner refusal.

Task events may be emitted in completion order for streaming. The final
`run_summary` repeats terminal tasks in canonical plan order and is sufficient
for an embedding caller to determine the result without reconstructing timing.
Its task verdict is separate from four closed run-level results:

- `execution` is `completed` or `refused`;
- `postflight` is `stable` or `refused`;
- `cleanup` is `removed`, `retained`, or `unverified`; and
- `termination` is `completed`, `interrupted`, or `indeterminate`.

Execution, report-collection, postflight, and cleanup failures are additive.
No later phase rewrites an earlier result or replaces already collected task
outcomes. A retained cleanup state names only a revalidated invocation root;
an unverified state carries a path-free failure. Before planning, bounded
source proof instead emits one schema-V13 `invocation_failure` without a
fabricated run ID, task, outcome, or verdict. It records the exact pre-plan
stage. When a completed child is the source for a later parse or projection
refusal, it retains both the exact request and bounded child result. This rule
applies to metadata, workspace and compiler probes, tool-identity probes, and
inventory; it also applies to Git command, snapshot, resolution, normalization,
and source-read projections and to every completed initial, global, or target
cargo-mutants listing. Current-directory and invocation-root creation failures
occur before a root exists, so they emit the same taskless document with no
fabricated cleanup path and an empty retained-artifact set. Unknown schema
versions are rejected by consumers.

Owner inventory cancellation retains any earlier completed listings in an
optional `children` array of exact request/result pairs in issue order. The
cancelled request, cause, and before-start or reaped state remain distinct.
This is an additive diagnostic extension to V13, V14, and V15 refusal
documents; empty context preserves the earlier wire shape.
Closed object-schema consumers must admit this optional context.

A planned combined workflow emits each completed phase as its ordinary V13
task observations and run summary, in Coverage then Mutation order. Its final
line is a V14 `workflow_summary` containing ordered phase entries, their
run IDs and verdicts when completed, phase-tagged terminal task identities,
the combined verdict, input stability, and cleanup state. A skipped Mutation
phase has a reason of `coverage_failed`, `interrupted`, `input_drift`, or
`mutation_refused` and no Mutation run ID or fabricated task observations.
When Mutation setup refuses after Coverage passed, the completed Coverage
document remains, source-authored refusal evidence follows when available,
and the V14 workflow summary records the refusal class and detail. A combined
refusal before either phase emits one V14 `invocation_failure` with the raw
selection and `workflow: coverage-mutation`. Standalone V13 documents keep
their existing shape and meaning. Consumers MUST dispatch on each line's
`schema_version`.

Schema V13 retains V12's binary-entrypoint visibility, V11's generic owner identity,
V10's mutation applicability, V9's normalized selection evidence, and V8's
causal taskless evidence. An
ordinary refusal after one
or more completed metadata or probe children carries a non-empty ordered
`children` array of exact requests and bounded child results. A package-level
Cargo configuration disagreement keeps the first target probe and the
conflicting target probe in issue order.

Every source-read projection after a completed acquisition carries a non-empty
ordered `acquisitions` array, including the single-acquisition case. Each
element names the exact path and present-or-absent state and carries a
non-empty ordered `calls` array. Present source acquisition contains its
successful exact-path `ls-tree` call followed by its successful `cat-file`
call; proven absence contains only its successful listing. Every call retains
the logical Git invocation, artifact request, bounded child result, and
complete artifact byte count. Pre-acquisition Git command, snapshot,
resolution, and normalization refusals retain the singular `git_refusal`
shape. V1 through V7 rendering remains byte-compatible and must not be
interpreted as V8.

Child stdout and stderr are never copied unbounded into events. The observation
records an explicit truncation marker and a retained-artifact path when
diagnostic retention is enabled.

Skipped constructs are not JSONL events and do not change the run verdict.
Without `--verbose`, they add nothing to standard error. With `--verbose`, the
renderer emits one diagnostic per canonical `SkippedConstruct`, ordered by
path, side, byte range, and description. Each line identifies that path,
description, range, and current or historical side. The ordinary human summary
remains unchanged.

### 11.2. Failure Taxonomy

Failures are classified at minimum as:

- `usage`: invalid CLI combination or value;
- `repository`: missing repository, invalid `HEAD`, or input-state drift;
- `selector`: invalid, empty, or unsupported selector or function-query syntax;
- `discovery`: source read or parse failure, impossible hunk range, or
  ambiguous function mapping;
- `contract`: missing or colliding test scope;
- `verification`: failing test, uncovered item, or disallowed mutant outcome;
- `tooling`: missing tool, unsupported version/schema, spawn failure, or
  malformed external output; and
- `internal`: violated invariant in an already validated plan.

Stable broad exit codes distinguish these classes, while the JSONL object
carries precise variants. The exact numeric table is fixed with the first
schema version and then treated as compatibility surface.

## 12. Module Shape

The initial crate should keep policy independent of subprocesses:

```text
src/
  bin/
    rust-test-isolator.rs CLI wiring and top-level exit
  cli.rs                  clap types and usage validation
  model.rs                validated domain types
  pipeline.rs             phase composition
  git.rs                  repository and selector adapter
  cargo.rs                metadata and workspace adapter
  source.rs               parser-independent source model
  source/syn.rs           initial syn adapter
  contracts.rs            test convention and mapping
  plan.rs                 pure task expansion and ordering
  scheduler.rs            bounded execution state machine
  process.rs              owned child-process boundary
  adapters/nextest.rs     inventory and test execution
  adapters/coverage.rs    cargo-llvm-cov and LLVM JSON
  adapters/mutants.rs     cargo-mutants list and execution
  evidence.rs             versioned events and final summary
  failure.rs              typed failure taxonomy and exit mapping
```

The entry point lives under `src/bin/` rather than `src/main.rs` so the
coverage gate can exclude process entry points by path
(`src/bin/.*`) while holding every library module to the
zero-uncovered thresholds; the binary stays a thin wiring shim with
its logic in the library crate.

Likely foundational crates are Clap, Serde/serde_json, cargo_metadata, a Rust
syntax adapter, a temporary-directory crate, and a narrow regular-expression
crate at the cargo-mutants projection boundary. Dependencies are not approved
by this list; each is added only when a staged implementation needs it and its
API matches the proof spike.

## 13. Testing Architecture

### 13.1. Pure Tests

Table and property tests cover:

- range intersection and diff normalization;
- selector and function ordering;
- structured function identity and collisions;
- syntax-owned spans for supported Rust item forms;
- public and private contract mapping;
- exact inventory projection and round-trip validation;
- mode-to-task expansion;
- coverage location intersection in all four dimensions;
- mutant accounting; and
- scheduler state transitions under every event order.

Property tests assert idempotent function deduplication, canonical summary
ordering, bounded scheduling, and total mutant accounting.

### 13.2. Fixture Repositories

Deterministic scratch repositories cover clean ordinary, merge, and root
`HEAD` selection; tracked and untracked pending changes; explicit ranges with
present and omitted ends; the canonical empty-tree start; end aliases;
invalid, equal, non-ancestor, and other non-commit starts; non-`HEAD` ends;
renames; deletes; moves; and input drift. Rust fixtures include
free functions, inherent methods, trait implementations, generics, attributes,
nested modules, same-named methods, private helpers, macros, test-only hunks,
structs and fields, conventional and explicitly attributed source modules, and
other module-level constants or types. A struct-only diff proves successful
`empty_selection`; a mixed struct-and-function diff proves that only the
supported function becomes a target. The same fixtures prove default
skipped-diagnostic silence, deterministic verbose diagnostics, parse refusal,
and ambiguous-mapping refusal.

The fixture workspace adopts the exact `tests`/`proptests` convention. It
contains deliberate missing modules, empty modules, collisions, ignored tests,
uncovered lines/regions/branches, surviving mutants, and private helpers reached
through several public contracts.

### 13.3. Adapter Contract Tests

Checked-in bounded fixtures from each supported tool version exercise schema
parsers, while scratch-workspace integration tests exercise real commands.
The harness's fixture parsers are tolerant subset-mirrors — they retain the
verdict-bearing fields and let the exact version pin carry schema strictness;
the production adapters must instead model retained and ignored fields
explicitly and refuse unknown schema versions per IDEA Section 7.
Golden JSONL tests verify evidence compatibility. Fake process, filesystem,
clock, CPU-count, and child-control adapters deterministically cover failure,
cancellation, truncation, and postflight drift without sleeping.

At least one end-to-end dogfood test runs each complete mode against a pinned
fixture workspace. The target `git-split` repository is a later acceptance
consumer, not the only test fixture.

## 14. Reliability and Security

Repository content and child output are untrusted. The implementation uses no
extra shell, validates canonical paths before cleanup, bounds output and JSON
input, rejects unsupported schemas, and deletes only invocation-owned temporary
roots. External commands are recorded as argument arrays with secrets redacted.

A task may execute arbitrary repository build scripts and tests with the
caller's authority; documentation must state that trust boundary. The tool
does not sandbox Cargo.

Postflight compares `HEAD` and every recorded input to the preflight snapshot.
A mismatch overrides otherwise passing tasks because their evidence no longer
describes a stable invocation. Dirty initial state is valid; concurrent input
drift is not.

## 15. Ratified Proof-Spike Decisions

The following decisions retain their original pre-implementation risk order:

1. **Selector mechanics.** RATIFIED by the Stage 0.3 spike and Stage 2
   production fixtures: dirty and clean `HEAD` dispatch, checkout snapshot
   diffs including untracked additions, first-parent merge behavior, empty-tree
   root behavior, explicit endpoint tree diffs including the canonical
   empty-tree start, omitted and aliased ends, two-step strict-ancestor checks,
   empty-range refusal, renames, and deletes agree with the `fixture-harness`
   reference resolver. Production tests also
   distinguish `merge-base` operational failures from ancestry refusals and
   cover quoted paths, binary hunks, and a rename with modification.
2. **Source-adapter sufficiency.** RATIFIED by the Stage 0.4 spike:
   `syn` 3.0.3 plus Kleene cfg evaluation yields byte-exact owned spans,
   structured module/owner identity, and active/inactive/unknown results
   (Sections 7.1-7.2); no compiler-derived source map is required for the
   default mode.
3. **Non-targeting production changes.** RATIFIED as enumerated skips by the
   Stage 0.4 spike: structs and fields; macro definitions, invocations, and
   expansion-only items; module-level consts, statics, type aliases, types,
   trait definitions (default bodies included), trait aliases, uses, extern
   crates, foreign mods, inner attributes, and out-of-file module declarations;
   non-path impl self types; negative impls; and inactive or unknown functions.
   Each has a fixture proving the skip. Mixed diffs still target supported
   functions; all-skipped diffs produce `empty_selection`; neither dependency
   expansion nor a whole-crate fallback is permitted.
   Zero-width deletion points select any span whose boundary contains them
   (fail-safe over-selection); test-module detection is the exact
   `#[cfg(test)]` gate only.
4. **Method collisions.** RATIFIED as owner-qualified identity by the Stage
   0.4 spike and revised by Stage 11: canonical identity is (module path,
   owner, name), with display projections `mod::Type::name` and
   `mod::<Trait for Type>::name` proven distinct for same-named methods.
   Ordered bounded recursive nominal type-path arguments on the trait
   participate in owner identity and contract projection. Lifetime, const,
   associated-constraint, parenthesized, qualified-self, non-path, and
   non-final-segment generic shapes are non-targeting; implementing types
   distinguished only by generic arguments still collide and refuse as
   ambiguous. Cfg-exclusive twins verify through the sole
   not-provably-excluded carrier.
5. **Nextest exactness.** RATIFIED by the Stage 0.5 spike (Section 8.1):
   version-pinned schema, filter-match-based matching, mandatory
   `--ignore-default-filter`, ignored-test refusal, fail-closed mismatch
   reasons, and the projection round-trip against fixture workspaces. A real
   root-package fixture proves that filtered list and structured run must
   explicitly select a non-default member; both now use its exact `--package`.
6. **Coverage isolation.** RATIFIED by the Stage 0.5 spike (Section 10.2):
   command composition, disjoint per-task target and report paths proven
   under real concurrency, LLVM JSON mapping, and zero-count branch sides
   summing to the summary's uncovered count.
7. **Coverage toolchain.** RATIFIED by the Stage 0.5 spike:
   `nightly-2026-09-03` (cargo 1.100.0-nightly b2e9d5f9d and rustc
   1.100.0-nightly 2e2b193f8) for branch
   coverage, export schema 3.1.0 only, and the stable-fallback trap
   documented in Section 10.2. The preflight probe compares each tool's
   `--version` line including build metadata against the pinned table
   (cargo 1.98.1 797e8a9bc, cargo-nextest 0.9.122 14513ce84,
   cargo-llvm-cov 0.8.7, cargo-mutants 27.1.0, rustc 1.98.1 48a229cea,
   plus the coverage Cargo and rustc identities above);
   with no tool emitting schema versions, this table is the single schema
   gate.
8. **Generic functions.** RATIFIED by the Stage 0.4 spike: a generic
   function has one owned span; every verification claim is a source-level
   claim over the union of instantiations its tests exercise, and no
   per-monomorphization claim is exposed anywhere.
9. **Mutation selection.** RATIFIED by the Stage 0.5 spike (Section 10.3):
   structured span-in-function attribution, meta-set-only escaping proven by
   the mandatory second listing, nextest filterset forwarding, and total
   outcome accounting from `outcomes.json`. The root-package fixture proves
   workspace-wide discovery plus owning-package relisting and execution reach
   a non-default member. Exact command witnesses prove those boundaries add no
   feature-selection flags.
10. **Mutation policy.** RATIFIED by the Stage 0.5 spike (Section 10.3):
    unviable is accounted, non-gating, mandatorily reported; timeout is a
    distinct gating failure under an explicit deterministic `--timeout`.
11. **Workspace realization.** RATIFIED by the cross-adapter public-pipeline
    witness: one canonical dirty checkout whose changed function is enabled by
    a default Cargo feature passes default, coverage, and mutation modes under
    the same host target and test profile. Real Cargo metadata and nextest
    inventory feed all three runs; coverage is intercepted only at its report
    boundary, while mutation uses a deterministic cargo-mutants alias with a
    second package-owned binary target. The witness proves the owning package
    filters and mutation source file, refuses every feature/profile/target
    override flag, and evaluates a real host built-in cfg as active, the
    default feature as active, and an unsupported custom cfg as unknown.
    A separate real pinned cargo-llvm-cov/nextest witness executes both
    coverage classes and proves the `--cargo-profile test` forwarding
    boundary against an ordinary package.
12. **Snapshot mechanics.** RATIFIED by the Stage 0.3 spike: capture is a
    tree object written under an invocation-owned index (Section 6.1), proven
    deterministic, untracked-inclusive, ignored-exclusive, index-exclusive,
    and real-index-preserving; postflight drift detection over the recorded
    (`HEAD` OID, snapshot tree OID) pair is fixtured, including the
    index-only-staging non-drift corollary.
13. **Tool command identity.** RATIFIED by the V7 provenance repair: evidence
    records the logical program and ordered arguments, exact reported tool
    identity, explicit environment overrides, and the non-secret inherited-
    environment fingerprint. It does not claim a resolved executable pathname
    or digest. A physical-file identity would require a new schema plus PATH,
    symlink, replacement, and subcommand-resolution semantics; IDEA requires
    the recorded command boundary and exact version, not that larger claim.

No affected stage should be marked implemented merely because a happy-path
command worked once. Each spike ends in a captured fixture, a documented
decision, and a regression test.

## 16. References

- [Cargo test command](https://doc.rust-lang.org/cargo/commands/cargo-test.html)
- [cargo-nextest filtersets](https://nexte.st/docs/filtersets/)
- [cargo-nextest machine-readable test lists](https://nexte.st/docs/machine-readable/list/)
- [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov)
- [LLVM `llvm-cov` command](https://llvm.org/docs/CommandGuide/llvm-cov.html)
- [cargo-mutants filtering](https://mutants.rs/filter_mutants.html)
- [cargo-mutants list output](https://mutants.rs/list.html)
- [`syn` crate documentation](https://docs.rs/syn/latest/syn/)
