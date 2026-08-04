# Rust Test Isolator Implementation Plan

Status of This Memo

This plan decomposes [IDEA.md](IDEA.md) and
[ARCHITECTURE.md](ARCHITECTURE.md) into independently valid, gate-green stages.
It is subordinate to both documents. The repository is specification-only
until Stage 0 resolves the foundational external-tool and source-mapping risks.

## Planning Rules

Every implementation commit MUST:

- preserve a compiling and tested main branch;
- introduce one reviewable behavior or one enabling mechanism, and exactly
  one: a commit carrying two reasons to change is split before it is
  published;
- use a closed-set subject verb (Add, Remove, Fix, Move, Rename, Refactor,
  Change, Upgrade, Downgrade);
- keep unit and property tests inline with the code under test, in
  `mod tests` and `mod proptests` blocks grouped by contract function;
- include the smallest test that proves its claim;
- avoid widening the accepted input surface beyond proven fixtures;
- update these documents when it ratifies or changes a decision; and
- pass the repository's complete current gate before the next commit begins.

Unknown or ambiguous behavior is represented as a typed refusal first. A later
commit may replace that refusal only with a proved mapping and regression test.

Each stage ends in an executable acceptance witness. A passing unit test for an
adapter parser is not a substitute for a real-tool contract test, and a real-
tool happy path is not a substitute for pure edge-case coverage.

## Stage 0: Resolve the Constraint Wall

Goal: turn the architecture's high-risk assumptions into captured evidence and
ratified decisions before building the product around them.

### 0.1. Establish the Documentation Baseline

Delivered commits:

1. `Add Rust test isolator idea`
2. `Add Rust test isolator architecture`
3. `Add Rust test isolator implementation plan`
4. `Add Rust test isolator overview`

- Add `README.md` and the three-document authority hierarchy.
- Record every user decision from the design conversation.
- Keep custom mutation operators, repeat stress, MC/DC, integration tests, and
  deterministic simulation explicitly outside the product.
- List unresolved points as blockers rather than implementation promises.

Acceptance:

- document links resolve;
- IDEA, ARCHITECTURE, and PLAN agree on all three modes;
- every open issue has a proof spike or an explicit deferral; and
- Markdown and link checks pass.

### 0.2. Scaffold the Crate and Full Gate

Delivered commits:

1. `Add the strict Rust crate scaffold`
2. `Add the command-line surface`
3. `Add the typed not-implemented refusal`
4. `Add the complete repository gate`
5. `Add deterministic scratch Git repositories`
6. `Add deterministic Cargo package fixtures`

Create a strict Rust binary crate, `rust-toolchain.toml`, formatting and Clippy
policy, dependency/license auditing, documentation checks, unit/property test
support, coverage checks for this crate, and one `just ci` entry point. Use the
project's normal atomic dependency-add workflow.

The fixture harness creates scratch Git repositories and Cargo workspaces with
fixed author, timestamps, branches, and source bytes. Process and filesystem
fakes for deterministic failure tests are delivered with the external-tool
contract spikes (Stage 0.5), which first prove the real shapes the fakes must
imitate.

Acceptance:

- a clean clone can run the documented full gate;
- the gate leaves the worktree clean;
- fixtures reproduce object IDs and output ordering; and
- no product behavior exists beyond `--help` and a typed not-implemented exit.

### 0.3. Prove Git Selector Semantics

Delivered commits:

1. `Add an invocation-owned index spawner to the harness`
2. `Add deterministic Git selector scenarios`
3. `Add the captured Git probe vectors`
4. `Add the ratified Git selector mechanics`

Build an executable spike around real Git repositories for dirty and clean
`HEAD` selection, ordinary and merge commits, root commits, two-dot ranges with
present and omitted ends, end aliases, strict-ancestor validation, renames,
deletes, moves, empty ranges, untracked additions, and input drift. Record the
exact Git argument vectors and expected normalized hunks.

Acceptance:

- every selector form has a fixture and expected before/after snapshots;
- dirty `HEAD`, first-parent ordinary and merge commits, empty-tree roots,
  explicit endpoint tree diffs, and strict-start ancestry match IDEA exactly;
- tracked, untracked, ignored, and index-only fixtures distinguish execution
  inputs, selected changes, and invocation-owned outputs;
- no shell evaluates selectors; and
- unsupported forms have stable refusal examples.

### 0.4. Prove Rust Source Mapping

Delivered commits:

1. `Add deterministic Rust source fixtures`
2. `Add Rust configuration activity evaluation`
3. `Add supported function-span indexing`
4. `Add changed-range and owned-span intersection`
5. `Add historical-to-current function mapping`
6. `Add the ratified Rust source adapter`

Test `syn` against free functions, inherent methods, trait implementations,
generic signatures, attributes, where clauses, nested modules, same-named
methods, private helpers, macro inputs, test modules, and module-level items.
Compare byte spans to diff hunk ranges and historical/current mappings. Evaluate
own and ancestor `cfg`/`cfg_attr` predicates with built-in, default-feature,
inactive, and unsupported custom-configuration fixtures.

Acceptance:

- supported syntax has exact owned byte spans including attributes and body;
- active, inactive, and unknown configuration states are distinguished and the
  latter two refuse;
- unsupported and unowned production ranges are enumerated;
- method owner identity is unambiguous or refused;
- moves, deletes, and renames have explicit outcomes; and
- architecture either ratifies `syn` or names and proves a replacement.

### 0.5. Prove External Tool Contracts

Delivered commits:

1. `Add the external-tool fixture workspace`
2. `Add the nextest inventory and filter contracts`
3. `Add the LLVM coverage JSON contracts`
4. `Add the cargo-mutants selection contracts`
5. `Add the supported verification tool pins`

Use one small fixture workspace and checked-in bounded outputs. Prove:

- nextest's machine-readable list schema and exact package/binary/test
  selection, including default filters, ignored tests, and zero matches;
- cargo-llvm-cov plus nextest command composition, independent profile paths,
  LLVM JSON files/functions/lines/regions/branches, and zero-count branches;
- the nightly and versions needed for branch coverage; and
- cargo-mutants list JSON attribution, exact candidate projection, forwarded
  test filters, result artifacts, and caught/surviving/unviable/timeout states.

Every real-tool fixture redirects Cargo targets and reports to
invocation-owned directories outside the repository.

Acceptance:

- every accepted schema has a versioned parser fixture;
- every rendered filter is checked back against structured inventory;
- coverage tasks run concurrently without artifact sharing;
- every planned mutant maps to exactly one parsed outcome; and
- unviable and timeout policy is ratified.

Stage 0 exit criterion: every blocker needed for the default mode is resolved.
Coverage and mutation blockers may remain only if those modes stay explicitly
unimplemented and fail as such.

## Stage 1: Establish the Pure Core

Goal: encode identity, validated state, failure taxonomy, and evidence before
subprocess behavior.

Proposed commits:

1. `Add repository and selector identity types`
2. `Add Rust function and contract identity types`
3. `Add verification task and terminal state types`
4. `Add the versioned JSONL evidence schema`
5. `Add stable failure classes and exit codes`

Implement private constructors or validated wrappers for paths, object IDs,
source ranges, effective build configuration, cfg activity, functions,
non-empty contract sets, task IDs, job limits, and tool versions. Add canonical
ordering and serialization golden tests.

Acceptance:

- invalid states cannot be constructed through public APIs;
- function identity distinguishes target, module, owner, and item;
- task IDs are stable under equivalent selector spelling and inventory
  permutation;
- run IDs are deterministic digests rather than invocation-unique values;
- every terminal task state serializes in the initial schema;
- the final summary alone determines the aggregate verdict; and
- unknown evidence versions fail closed.

## Stage 2: Resolve the Selector into a Change Set

Goal: produce one deterministic, provenance-carrying set of Git hunks.

Proposed commits:

1. `Add verified repository snapshot reads`
2. `Add Git selector resolution`
3. `Add diff path and hunk normalization`
4. `Add postflight input drift rejection`

Implement the ratified Stage 0 semantics with an argument-vector Git adapter.
Preserve rename metadata and original selector evidence. Keep snapshot choice,
range validation, and diff normalization independent of subprocesses.

Acceptance:

- all Stage 0 Git fixtures pass through the production adapter;
- equivalent selector spellings normalize identically;
- invalid, unsupported, identity-empty, non-ancestor, and non-`HEAD`-ended
  ranges fail before source discovery;
- dirty and clean `HEAD` dispatch, first-parent merge behavior, empty-tree root
  behavior, end peeling, and endpoint tree diffs use the ratified semantics;
- dirty tracked and untracked inputs are accepted and captured;
- changed postflight inputs have a distinct stale-input failure; and
- child commands cannot mutate the recorded source state unnoticed.

## Stage 3: Discover Changed Rust Functions

Goal: map every selected production Rust hunk to a unique current
`FunctionId`, or refuse before verification.

Proposed commits:

1. `Add Cargo package and source module indexing`
2. `Add supported Rust function span indexing`
3. `Add cfg activity evaluation for indexed functions`
4. `Add changed Rust hunk classification`
5. `Add historical function mapping into current source`
6. `Add changed function target deduplication`

Acceptance:

- every supported free function and method fixture maps to its exact current
  identity and owned span;
- attributes, signatures, and bodies all select the function;
- inactive and unknown cfg-gated functions refuse before test inventory;
- one hunk may select several functions without loss;
- test-only, non-Rust, and semantically inert Rust changes have explicit
  classifications, including an honest empty-selection result;
- deleted, macro-generated, unowned, moved-ambiguous, and owner-ambiguous items
  fail closed; and
- several hunks touching one function produce one target with full provenance.

## Stage 4: Inventory and Map Test Contracts

Goal: construct exact non-empty unit and property `ContractSet` values for
every target before tests run.

Proposed commits:

1. `Add the pinned nextest inventory parser`
2. `Add public function contract module mapping`
3. `Add private function mapping through public contracts`
4. `Add exact nextest selection projection checks`
5. `Add missing and colliding contract reporting`

Acceptance:

- package, binary, and exact test identity are retained;
- every public target requires at least one unit and property test;
- private targets select public contract sets in their source module and never
  invent a private contract module;
- same-named ambiguous methods refuse;
- default and ignored filters cannot silently remove a required test; and
- zero matches is detected before execution.

## Stage 5: Deliver Default Test Isolation

Goal: ship the smallest useful end-to-end product: changed functions to scoped
unit and property results.

Proposed commits:

1. `Add default verification task planning`
2. `Add the bounded nextest task runner`
3. `Add default-mode failure aggregation`
4. `Add fail-fast cancellation of owned tasks`
5. `Add default-mode JSONL evidence emission`

Implement a bounded scheduler with owned child handles, unique
permission-restricted temporary roots outside the repository, bounded capture,
deterministic terminal states, and canonical summaries. Every adapter receives
external build and report paths.

Acceptance:

- one task per changed function runs exactly its planned unit and property
  tests;
- `--jobs` bounds admitted work and `--jobs 1` is serial;
- default parallelism uses available CPU count through an injectable adapter;
- aggregate mode reaches every task terminal state;
- fail-fast distinguishes failed, cancelled, and unstarted tasks;
- interrupt summaries list every retained invocation-owned artifact;
- scheduler tests use injected events rather than sleeps; and
- a scratch Git/Cargo workspace passes and fails end to end with JSONL only on
  stdout.

This is the first releasable milestone. It does not advertise coverage or
mutation support unless their stages are complete.

## Stage 6: Add Isolated Coverage

Goal: prove each changed function independently under unit tests and property
tests with zero uncovered target items.

Proposed commits:

1. `Add separate coverage-class task planning`
2. `Add isolated LLVM coverage profile runs`
3. `Add the pinned LLVM coverage JSON parser`
4. `Add target function coverage item intersection`
5. `Add the zero uncovered coverage item gate`
6. `Add source-level union reporting for generics`

Acceptance:

- exactly two coverage tasks exist per target;
- unit and property profiles, target directories, and reports never merge;
- functions, lines, regions, and branches are checked by absolute zero count;
- every uncovered item carries file, location, function, class, and count;
- percentages do not decide or describe the verdict;
- the pinned branch-coverage toolchain is checked before execution;
- concurrent coverage fixtures remain isolated; and
- generic functions are reported as source-level union, never per-instance
  proof.

## Stage 7: Add Function-Scoped Mutation

Goal: account for every mutant attributed to a changed function using only its
permitted public unit-contract scope.

Proposed commits:

1. `Add cargo-mutants candidate attribution`
2. `Add exact mutant selection projection`
3. `Add isolated unit contract filter forwarding`
4. `Add mutation outcome accounting`
5. `Add the ratified mutation policy gate`

Acceptance:

- list mode maps every candidate to one structured target or refuses it;
- the execution projection round-trips to exactly the planned mutant set;
- public targets use only their own unit contracts;
- private targets use same-module public unit contracts;
- every planned mutant has exactly one terminal outcome;
- survivors and unaccounted mutants fail;
- timeout and unviable outcomes follow the documented Stage 0 policy; and
- mutation success makes no coverage claim.

## Stage 8: Harden and Dogfood

Goal: establish that the tool is useful in its intended trailblazer and
verification workflow without weakening its claim.

Proposed commits:

1. `Add bounded typed results at hostile boundaries`
2. `Add installation and supported version docs`
3. `Add the git-precommit isolated test comparison`
4. `Add the git-precommit isolated coverage comparison`
5. `Add the git-precommit isolated mutation comparison`
6. `Add the initial compatibility contract`

Dogfood begins read-only: compare plans and verdicts with manually scoped
commands. Adoption into another repository's gate is a separate reviewed
change after discrepancies are resolved.

Acceptance:

- malformed Git data, paths, tool JSON, oversized output, signals, and child
  failures have bounded typed results;
- cleanup removes only invocation-owned paths and reports every retained path;
- no child tool writes build or verification artifacts inside the repository;
- all three modes have end-to-end fixture witnesses;
- `git-precommit` comparisons find no unexplained target, test, coverage, or
  mutant differences;
- installation pins or checks every correctness-relevant tool version; and
- documentation states precisely what each mode proves and does not prove.

## Deferred Work

The following require a new idea-level decision before implementation:

- MC/DC or another condition-independence metric;
- per-monomorphization coverage;
- custom mutation operators or expression-removal instrumentation;
- property-generator distribution measurement;
- automatic test generation or repair;
- repeat/determinism stress;
- integration or deterministic-simulation orchestration;
- cross-language targets; and
- automatic widening to full repository gates.

## Completion Definition

The initial product is complete when Stages 0 through 8 are green, the three
mode claims are supported by end-to-end fixtures, every architecture proof
spike is either ratified or explicitly deferred outside those claims, the full
gate leaves a clean checkout, and the documentation matches the shipped JSONL
and CLI compatibility surfaces.
