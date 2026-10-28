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
- use a conventional subject type such as `feat:`, `fix:`, `refactor:`,
  `test:`, or `docs:`; recovered legacy history is not rewritten solely to
  restyle a subject;
- keep unit and property tests inline with the code under test, in
  `mod tests` and `mod proptests` blocks grouped by contract function;
- include the smallest test that proves its claim;
- avoid widening the accepted input surface beyond proven fixtures;
- update these documents when it ratifies or changes a decision; and
- run minimal change-specific checks before each small atomic first-pass commit,
  then full gates at the stripe boundary, following the
  [development protocol](../README.md#development).

That protocol governs targeted first-pass checks, scoped fixes and formatting,
frozen coverage/mutation, stripe completion, and verified evidence reuse. If
full gates fail, fold the repair into the introducing commit and run full gates
for it and every successor. Completing the exact current `just ci` recipe union
through the documented split commands satisfies the full gate without running
those recipes twice. Markdown-only first-pass commits require only mado.

Invalid or ambiguous evidence is represented as a typed refusal first. A
recognized valid construct outside function targeting is represented as an
explicit skip. A later commit may replace either outcome only with a proved
mapping and regression test.

Each stage ends in an executable acceptance witness. A passing unit test for an
adapter parser is not a substitute for a real-tool contract test, and a real-
tool happy path is not a substitute for pure edge-case coverage.

## Current Delivery Status

This table records implementation status, not merely the presence of a commit
subject or a passing unit test.

| Stage | Status | Current evidence |
| --- | --- | --- |
| 0 | Delivered | The original spikes, exact production tool-pin parity, Cargo-driven cfg probes, ambient-target override, test-profile witness, and real adapter CLIs are in the full gate. |
| 1 | Delivered | Validated identities, closed task states including observation-free refusal, failure classes, stable exits, additive run phases, V5 Cargo execution-input identities, V6 command context, V7 structured failure identity, and V8 causal pre-plan evidence are implemented and tested. |
| 2 | Delivered | Selector resolution and diff normalization replay the Stage 0 fixtures; the selected Cargo workspace, its configuration graph, lockfile, and compiler-visible target cfg sets are captured or reproduced and checked. |
| 3 | Delivered | Production Cargo/module indexing, cfg evaluation, hunk classification, historical mapping, deduplication, and explicit module paths are in the full gate. |
| 4 | Delivered | Exact inventory mapping covers public and private contracts, including optional-but-enforced properties for functions without runtime inputs. |
| 5 | Delivered | Default-mode planning, execution, scheduling, exact common tool pins, effective Cargo configuration, nextest confinement, structured run-result parsing, and V8 terminal evidence are implemented and tested. |
| 6 | Delivered | Coverage execution, exact common and mode-specific pins, verdicts, preserved setup and collection refusals, and additive postflight evidence are implemented and tested. |
| 7 | Delivered | Mutation execution, exact common and mode-specific pins, verdicts, preserved collection refusals, and additive postflight evidence are implemented and tested. |
| 8 | Delivered | Self-dogfood, consumer comparisons, exact compatibility enforcement, artifact confinement, and terminal-evidence reconciliation are implemented; the clean full gate and all three exact-head modes pass, and a fresh independent audit found no remaining acceptance gap. |
| 9 | Delivered | Bounded exact function queries, current-checkout direct selection, range intersection, schema-V9 evidence, and focused default, coverage, and mutation dogfood are implemented and tested. |
| 10 | Delivered | Exact zero-candidate mutation projections produce explicit schema-V10 `not_applicable/no_generated_mutants` evidence, retain one task per applicable contract class, start no mutation child, and remain distinct from both `empty_selection` and mutation success. |
| 11 | In progress | The owner-qualified mechanism, generic trait-argument identity, and equal/ancestor collision preflight are implemented. The migration ledger records all 128 mandatory prefixes and 412 legacy leaves as preserved; final exact aggregate self-dogfood of the Stage 11 mechanism, complete exact own-tree evidence for every Rust-affecting commit retained in the Stage 11 range, and an independent completeness audit remain. |
| 12 | Delivered | Legacy evidence composition proves task-identity projection is injective and refuses the complete document before emission when distinct current generic owners collapse under schemas V1 through V10. |
| 13 | Delivered | Nested generic trait arguments are retained as a bounded recursive nominal forest in source discovery, canonical function queries, owner-qualified contracts, and V11 evidence; legacy projection remains fail closed. |
| 14 | Delivered | Typed projection, strict-antichain refusal, and IDEA/ARCHITECTURE ratification are accepted incrementally as PRs #11 through #13 with exact-tree gates, independent review, and hosted CI; the earlier TDD atoms remain historical evidence only. |
| 15 | In progress | Combined Coverage then Mutation orchestration, a stable phase barrier, and schema-V14 workflow evidence are implemented locally; the frozen-range RTI invocation and full repository gates remain. |
| Reference/lifetime arguments | In progress | Implementation, Opus review follow-ups, and local qualification passed; PR #71 awaits hosted CI and approval. |

## Stage: Reference and Lifetime Trait Arguments

Status: Locally qualified after PR review; hosted CI and approval remain.
Depends on the delivered nominal-owner model and collision preflight (Stages
12–14). Extended owners use schema V15; this stage does not depend on
completion of unrelated execution workflows.

Goal: select methods such as `TryFrom<&str>` without changing valid consumer
APIs, while keeping owned namespaces stable and borrowed contracts explicit.

The implementation and review-follow-up qualification results are recorded in
[PR #71](https://github.com/dkubb/rust-test-isolator/pull/71). Opus review has no
remaining agreed suggestions. Hosted CI is blocked by an account billing issue;
local gates do not substitute for hosted verification.

Separate pre-existing follow-up: audit inline-module attribute changes. Review
noted that attributes outside the module identifier span can be classified as
ignorable; this is outside the impl-header selection repair.

The normative scope is IDEA's reference/lifetime extension and
ARCHITECTURE's projection rules. Tuples remain unsupported at every nesting
level. Do not add slices, arrays, const evaluation, qualified-self paths,
associated constraints, function types, or lifetime equivalence machinery.

Implement the following dependency-ordered steps in small, gate-green commits.
Each capability includes its direct unit/property tests; split independent
behaviors where they can remain valid alone. Do not expose partially wired
selection merely to obtain smaller commits.

1. **Characterize the boundary.** Preserve current nominal identities,
   namespaces, budget limits, legacy evidence, and tuple exclusions with focused
   witnesses. Build compiling fixtures for shared/mutable references, explicit
   and elided lifetimes, top-level lifetime arguments, and nested forms. Keep
   today's unsupported outcomes as passing characterization tests until each
   capability changes them. This establishes the oracle for subsequent steps.
2. **Extend validated identity.** Depending on step 1, introduce the minimal
   type/reference and lifetime argument representation described in ARCHITECTURE.
   Extend canonical parsing, rendering, equality, ordering, and shared budgeting
   together. Verify round trips, malformed input, exact lifetime preservation,
   and the 16/17-node boundary. Retain nominal-only behavior byte for byte.
   Keep source discovery restricted until downstream consumers are ready.
3. **Extend contract projection.** Depending on step 2, add ordered `shared_ref`
   and `mut_ref` components for leading references. Preserve owned and nested
   nominal carrier projection. Exercise both unit/property prefixes, repeated
   references, skipped lifetime components, and collisions involving literal
   marker-named paths, nested arguments, and equal/ancestor prefixes. Refuse
   collisions before listing tests or starting children.
4. **Extend evidence.** Depending on step 2, allocate the next available schema
   version and carry the full identity through every structured owner coordinate.
   Test query, task, run, and refusal evidence. Frozen schemas refuse new owner
   shapes before writing any document; nominal-only compatibility remains
   unchanged. Schema support and its renderer tests form one coherent change.
5. **Enable source selection.** Depending on steps 3 and 4, connect source
   projection to the new identity across current/historical indexing, Git hunk
   selection, explicit function queries, deduplication, and task construction.
   Enable shared references, mutable references, and lifetime-bearing forms in
   separately complete capabilities where possible. Test changes to method
   bodies and reference/lifetime-bearing impl headers, plus changed/deleted
   historical owners. Unsupported tuples must not enter the target set.
6. **Qualify execution.** Depending on step 5, use real compiling consumer
   fixtures with owned, shared, and mutable implementations together. Prove the
   exact expected unit/property tests are scheduled, unrelated siblings are
   excluded, and default, coverage, and mutation adapters preserve ownership.
   Any unsupported external-tool representation must be an explicit refusal,
   never an empty selection or borrowed verification credit for a selected
   supported method. Repair adapter gaps before declaring the stage delivered.

Acceptance requires an end-to-end changed-commit witness for `TryFrom<&str>`
and `TryFrom<&mut Input>`, plus direct queries and range/query intersections.
Named, static, placeholder, and elided lifetime forms must have parser witnesses;
use compiling impl fixtures wherever Rust permits the specific form. Include
lifetime arguments on traits and nested nominal types. Prove lifetime spelling
is preserved rather than alpha-normalized. Assert exact prefixes from the
architecture table and unchanged existing owned prefixes.

Run focused tests for each changed behavior and the repository development
protocol's required full gates at completion. Record exact commit/tree evidence
and fresh default, coverage, and mutation acceptance results. A successful
`empty_selection` is not acceptance. Reuse gates only under the established
unchanged-patch rules. Update delivery status only after all acceptance evidence
is present; retain Stage 13's exclusions as historical delivered scope.

## Stage 15: Combined Coverage then Mutation

The agent-facing fast-feedback command is
`rust-test-isolator --coverage --mutate [<range>]`. With no selection, every
workflow uses `HEAD`; function-only and all-functions selections remain
unchanged. One invocation resolves and
validates the selection once, captures one input snapshot, runs Coverage, and
starts Mutation only after Coverage passes and the phase barrier confirms the
inputs remain stable. Default mode is not part of this workflow. The final
exit status covers both phases, postflight, and cleanup. A skipped Mutation
phase is explicit in the final evidence.

Acceptance requires the four CLI states to remain closed, existing standalone
behavior to remain compatible, phase-order and failure-path tests to pass,
one final V14 workflow summary with exact task reconciliation, a successful
combined RTI run over the fixed commit range, and the full repository gate.
Run the combined invocation before the full gates so a Coverage failure stops
the more expensive Mutation phase and supplies focused repair evidence.

Delivery checkpoint: on 2026-08-19, `just ci` passed from clean `main` at
`19b3231`. The metadata-only rewrap at `275364e` retained the exact gated tree
`512e8b7`. That gate proves formatting, linting, tests, doctests,
zero-uncovered library coverage, dependency policy, documentation checks, and
cleanliness. A fresh independent IDEA-to-ARCHITECTURE-to-PLAN audit at
`275364e` found no remaining Stage 0 through 8 acceptance gap. The earlier
`7de76a5` closure replay remains the exact-head witness for all three modes:
default and coverage ran with `--jobs 1`, and mutation passed all 56 planned
tasks.

Stage 9 delivery checkpoint: on 2026-08-22, every commit in the reconstructed
Stage 9 range passed `just ci`, and the reconstruction retained the exact
pre-rewrite tree `78bcabdf14d9e623418b32a456c57a68ba4620c6`. At the completed
implementation checkpoint, the direct, partial-intersection, and empty-
intersection selections each passed focused default, coverage, and mutation
dogfood with `--jobs 2`; cargo-mutants remained explicitly capped at one inner
job. A clean full gate and fresh independent IDEA-to-ARCHITECTURE-to-PLAN
audits at the final documentation checkpoint found no remaining Stage 9
acceptance gap.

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
present and omitted ends, the canonical empty-tree start, end aliases,
strict-ancestor validation, renames, deletes, moves, empty ranges, untracked
additions, and input drift. Record the exact Git argument vectors and expected
normalized hunks.

Acceptance:

- every selector form has a fixture and expected before/after snapshots;
- dirty `HEAD`, first-parent ordinary and merge commits, empty-tree roots,
  explicit endpoint tree diffs from commits or the canonical empty tree, and
  strict-start ancestry match IDEA exactly;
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
  latter two are recognized skips;
- `cfg(test)` remains inactive for production discovery even though contract
  binaries use the test profile;
- non-targeting production ranges are enumerated as skips;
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

Use small fixture workspaces and checked-in bounded outputs. Prove:

- nextest's machine-readable list schema and exact package/binary/test
  selection, including default filters, ignored tests, zero matches, and a
  root package whose default-member set hides a selected workspace member;
- cargo-llvm-cov plus nextest command composition, independent profile paths,
  LLVM JSON files/functions/lines/regions/branches, and zero-count branches;
- the nightly and versions needed for branch coverage; and
- cargo-mutants list JSON attribution, exact candidate projection, forwarded
  test filters, result artifacts, caught/surviving/unviable/timeout states, and
  workspace discovery plus owning-package relist/execution for a member hidden
  by the root default-member set.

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

Delivered capabilities, implemented as smaller gate-green commits:

1. `Model repository and selector identity`
2. `Model Rust function and contract identity`
3. `Model verification tasks and terminal states`
4. `Define versioned JSONL evidence`
5. `Define stable failure classes and exits`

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

Delivered capabilities, implemented as smaller gate-green commits:

1. `Read and verify repository snapshots`
2. `Resolve one Git selector`
3. `Normalize diff paths and hunks`
4. `Reject input drift at postflight`

Implement the ratified Stage 0 semantics with an argument-vector Git adapter.
Preserve rename metadata and original selector evidence. Keep snapshot choice,
range validation, and diff normalization independent of subprocesses.

Acceptance:

- all Stage 0 Git fixtures pass through the production adapter;
- equivalent selector spellings normalize identically;
- invalid, unsupported, identity-empty, non-ancestor, non-canonical tree, and
  non-`HEAD`-ended ranges fail before source discovery;
- dirty and clean `HEAD` dispatch, first-parent merge behavior, empty-tree root
  and explicit-range behavior, end peeling, and endpoint tree diffs use the
  ratified semantics;
- dirty tracked and untracked inputs are accepted and captured;
- changed postflight inputs have a distinct stale-input failure; and
- child commands cannot mutate the recorded source state unnoticed.

## Stage 3: Discover Changed Rust Functions

Goal: classify every selected production Rust hunk as one or more unique
current `FunctionId` targets, a recognized non-targeting skip, or a typed
failure for invalid or ambiguous evidence before verification.

Delivered capabilities, implemented as smaller gate-green commits:

1. `Index Cargo packages and source modules`
2. `Index supported Rust function spans`
3. `Evaluate Rust configuration activity`
4. `Classify changed Rust hunks`
5. `Map historical functions into current source`
6. `Deduplicate changed function targets`

Acceptance:

- every supported free function and method fixture maps to its exact current
  identity and owned span;
- attributes, signatures, and bodies all select the function;
- inactive and unknown cfg-gated functions are skipped before test inventory;
- one hunk may select several functions without loss, and a mixed
  struct-and-function diff selects only the supported function;
- test-only, non-Rust, and semantically inert Rust changes have explicit
  ignored classifications;
- structs and fields, macros, other recognized non-targeting items, and deleted
  functions are skipped, with an all-skipped diff producing the honest
  `empty_selection` result;
- valid function, owner, and module identities outside the supported exact
  test-naming model's grammar or bounds are skipped without losing supported
  siblings or stopping descendant module discovery, including raw, non-ASCII,
  overlong, and overdeep identities;
- source read and parse failures, impossible hunk ranges, moved-ambiguous
  functions, and owner-ambiguous functions have typed failures;
- skipped diagnostics are silent by default and deterministic on standard
  error under `--verbose`, without changing JSONL or verdicts;
- discovery neither expands dependencies through rust-analyzer nor falls back
  to whole-crate verification; and
- several hunks touching one function produce one target with full provenance.

## Stage 4: Inventory and Map Test Contracts

Goal: construct an exact non-empty unit `ContractSet` and any applicable
non-empty property `ContractSet` for every target before tests run.

Delivered capabilities, implemented as smaller gate-green commits:

1. `Parse the pinned nextest inventory`
2. `Map public function contract modules`
3. `Map private functions through public contracts`
4. `Validate exact nextest selection projections`
5. `Report missing and colliding contracts`

Acceptance:

- package, binary, and exact test identity are retained;
- every public target requires at least one unit test;
- a receiver or value parameter requires at least one property test, while a
  function with neither may omit the property class;
- authored optional property tests remain selected and enforced;
- public targets select only their own exact owner-qualified contracts; a
  sibling public contract cannot provide default, coverage, or mutation
  credit;
- private targets select contract sets owned by eligible production-active
  public provider functions in their source module and never invent a private
  contract module;
- when a private target is reachable only through genuine production
  entrypoints or public interfaces outside the eligible scope in a supported
  production configuration, the owner refactors it so an eligible production
  public contract in the same Cargo target and logical module reaches it and
  authors that provider's exact contract;
- before removing a private target, the owner proves it unreachable through
  every genuine production entrypoint and public interface in every supported
  production configuration, including other logical modules;
- widening private visibility merely for RTI eligibility, a test-only public
  API, or a direct private contract is never a repair;
- same-named ambiguous methods refuse;
- default and ignored filters cannot silently remove a required test; and
- zero matches is detected before execution.

## Stage 5: Deliver Default Test Isolation

Goal: ship the smallest useful end-to-end product: changed functions to scoped
unit and applicable property results.

Delivered capabilities, implemented as smaller gate-green commits:

1. `Plan default verification tasks`
2. `Run bounded nextest tasks and account pinned structured results`
3. `Aggregate all default-mode failures`
4. `Cancel owned tasks on fail-fast`
5. `Emit the default-mode JSONL contract`

Implement a bounded scheduler with owned child handles, unique
permission-restricted temporary roots outside the repository, bounded capture,
deterministic terminal states, and canonical summaries. Every adapter receives
external build and report paths.

Acceptance:

- one task per changed function runs exactly its planned unit and any property
  tests;
- pass requires cargo-nextest 0.9.122 `libtest-json-plus` format `0.1` to
  account for every intended test and suite; malformed, missing, duplicate,
  unexpected, truncated, skipped, or exit-inconsistent results fail closed;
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

Goal: prove each changed function independently under every applicable test
class with zero uncovered target items.

Delivered capabilities, implemented as smaller gate-green commits:

1. `Plan separate coverage-class tasks`
2. `Run isolated LLVM coverage profiles`
3. `Parse pinned LLVM coverage JSON`
4. `Intersect target functions with coverage items`
5. `Enforce zero uncovered coverage items`
6. `Report source-level generic coverage honestly`

Acceptance:

- one unit coverage task exists per target and one property task exists when a
  property contract set is present;
- each public-target task runs only the target's own exact owner-qualified
  contract set for that class; sibling public contracts cannot contribute
  coverage;
- each private-target task runs the mapper-proven eligible production-active
  same-module public contracts for that class, never a direct private-function
  contract;
- unit and property profiles, target directories, and reports never merge;
- functions, lines, regions, and branches are checked by absolute zero count;
- every uncovered item carries file, location, function, class, and count;
- percentages do not decide or describe the verdict;
- the pinned branch-coverage toolchain is checked before execution;
- concurrent coverage fixtures remain isolated; and
- generic functions are reported as source-level union, never per-instance
  proof.

## Stage 7: Add Function-Scoped Mutation

Goal: account for every mutant attributed to a changed function independently
under each permitted public contract scope.

Delivered capabilities, implemented as smaller gate-green commits:

1. `Add cargo-mutants candidate attribution`
2. `Add exact mutant selection projection`
3. `Add separate mutation-class tasks`
4. `Add isolated mutation contract filters`
5. `Add mutation outcome accounting`
6. `Add independent mutation-class verdicts`

Acceptance:

- list mode maps every candidate to one structured target or refuses it;
- one unit mutation task exists per target and one property task exists when a
  property contract set is present, with the same planned mutant set;
- unit and property build artifacts, output directories, reports, and verdicts
  never merge;
- each execution projection round-trips to exactly the planned mutant set;
- each synthetic span input is rendered within its local bound, then written
  through the descriptor-confined boundary within the aggregate budget,
  charging only accepted bytes and retaining typed write provenance;
- public targets use only their own matching unit or property contracts;
- private targets use eligible production-active same-module public contracts
  of the matching test class;
- every planned mutant has exactly one terminal outcome in each test class;
- every planned test class independently has zero survivors and zero
  unaccounted mutants;
- timeout and unviable outcomes follow the documented Stage 0 policy in each
  class; and
- mutation success makes no coverage claim.

## Stage 8: Harden and Dogfood

Goal: establish that the tool is useful in its intended trailblazer and
verification workflow without weakening its claim.

Proposed commits:

1. `Harden hostile input and output boundaries`
2. `Document installation and supported versions`
3. `Dogfood isolated tests in git-split`
4. `Dogfood isolated coverage in git-split`
5. `Dogfood isolated mutation in git-split`
6. `Publish the initial compatibility contract`

Dogfood begins read-only: compare plans and verdicts with manually scoped
commands. Adoption into another repository's gate is a separate reviewed
change after discrepancies are resolved.

Current dogfood evidence:

- On 2026-08-20, canonical empty-tree coverage self-dogfood first reached the
  strict pre-plan contract boundary with 1,494 unmapped production targets.
  Removing the test profile's false `cfg(test)` targets and repairing the
  first four deterministic contract failures reduced that backlog to 1,402 at
  `d107403`; each repair passed focused coverage, focused mutation, and clean
  `just ci`. The sweep is functioning as specified but cannot plan coverage
  tasks until every production target has usable unit and, where required,
  property contracts. The next exact failure is
  `adapters::coverage::<error::Error for Error>::source` without a property
  contract.
- On 2026-08-23, a fresh canonical empty-tree coverage sweep at `8016cdc`
  reported 1,390 targets before planning: 606 missing unit contracts, 350
  missing property contracts, 431 colliding name-only contract prefixes, and
  three private functions whose modules expose no public contract. Seven
  test-only function atoms added exact unit and property contracts for
  `Context::environment`, `Context::is_disjoint_from`,
  `Context::report_directory`, `Context::report_path`,
  `Context::target_directory`, `CoverageExecution::after_tree`, and
  `CoverageExecution::plan`. Each atom passed focused coverage, focused
  mutation, and clean `just ci`; the repeated sweep at `b4565f1` now reports
  1,383 targets: 600 missing unit contracts, 349 missing property contracts,
  the same 431 prefix collisions, and the same three empty private scopes.
  No production symbol was renamed or moved.
- The same 2026-08-23 loop then closed eight more targets:
  `Error::source`, `Display::fmt`, `CoverageExecution::input`,
  `CoverageRunner::reports`, `Error::class`, `Error::into_child_result`,
  `TaskReport::command`, and `TaskReport::path`. Each test-only atom passed
  focused coverage, focused mutation, and clean `just ci`. The repeated sweep
  at `7c718a6` reports 1,375 targets: 596 missing unit contracts, 345 missing
  property contracts, the same 431 prefix collisions, and the same three empty
  private scopes. The `fmt` atom renamed only its test contract module to the
  specified prefix; no production symbol was renamed or moved.
- On 2026-08-24, the canonical empty-tree coverage sweep at `9818fc6`
  reached the owner-qualified contract mapper and reported 1,495 targets before
  planning: 1,372 without usable unit contracts, 120 without usable property
  contracts, three empty private scopes, and zero namespace collisions. This
  is a contract-mapping measurement, not a coverage verdict. The count includes
  existing witnesses that still use the retired name-only method namespace, so
  each next target must be classified before editing: add genuinely absent
  coverage first; otherwise move the existing witness under its exact owner
  namespace and then prove it with focused coverage and mutation.
- On 2026-08-26, the canonical empty-tree coverage sweep at `e776384` passed
  the collision preflight after the redundant free `mutation_dispatch`
  projection was removed in favor of its existing `MutationDispatch` owner.
  The sweep then reported 1,301 targets before planning: 1,176 without usable
  unit contracts, 122 without usable property contracts, three empty private
  scopes, and zero namespace collisions.
- The first exact hardening target from that sweep, `Context::new`, retains all
  four existing unit leaves under `tests::context::new`. One generated
  property checks the equal, descendant, ancestor, and disjoint topology
  partitions for every input and preserves the accepted context. Focused
  default passed one task; focused coverage and mutation each passed both
  contract-class tasks.
- The repeated canonical sweep at `88a6401` reports 1,300 targets before
  planning: 1,175 without usable unit contracts, 122 without usable property
  contracts, three empty private scopes, and zero namespace collisions. Its
  next exact target, `CoverageExecution::from_snapshot`, retains all seven
  captured-source, path, topology, and span witnesses under the exact owner
  namespace. One generated property varies captured bytes, canonical roots,
  and plan concurrency while independently checking success, source absence
  and refusal, both derived-path limits, invalid topology, and stale target
  spans. Focused default passed one task; focused coverage and mutation each
  passed both contract-class tasks.
- The 2026-08-19 closure replay at `7de76a5` passes clean `just ci` and all
  three exact-head modes. Default and coverage ran serially with `--jobs 1`;
  mutation passed all 56 planned tasks after its focused evidence-schema replay
  caught all eight viable V6/V7 boundary mutants. Every successful run ended
  with completed termination, a clean postflight, and reset success logs.
- Default-mode self-dogfood over `04501b4^..63b80bb` passes end to end under
  the pinned Rust 1.97.0 toolchain. The repair added one runtime-input property
  contract, disambiguated the private module-directory helper, admitted Cargo's
  validated package-name dash, and added a property over that exact projection.
- Coverage self-dogfood over `04501b4^..32f755a` passes all 30 planned tasks
  with completed termination. The repair normalized lexical parent components
  in absolute LLVM source paths, routed private Cargo helpers through their
  module's public contract scopes, completed exact public-contract mappings,
  removed redundant selection validation already guaranteed by parsed names,
  and exercised the generated mixed-package refusal. The replay also confirmed
  that a combined example test is not evidence for three separately mapped
  public methods, and that a property class must execute every enforced region
  independently even when the unit class already covers it.
- Mutation self-dogfood over `04501b4^..3493fbe` passes all 44 planned tasks
  with completed termination. The repair skips structurally valid non-function
  cargo-mutants candidates, normalizes qualified function display names for
  attribution, filters unrelated candidates while refusing same-identity span
  drift, constrains listing and execution by source file as well as exact
  regex, and uses an explicit mutant timeout after the original 10-second
  budget rejected a valid module-wide private contract baseline. The budget is
  now 120 seconds because a required serial 42-test baseline exceeded the
  former 60-second limit. The replay also exposed that a private helper cannot invent its own contract
  module: its unit and property witnesses now live under the public
  `acquire_selections` contract and enter the helper's inherited module union.
- The workspace-realization witness reuses one canonical dirty checkout across
  default, coverage, and mutation public pipelines. Its changed function is
  enabled by a default Cargo feature; the runs retain the test profile, host
  target, owning package and source target, and contain no feature, profile, or
  target override. The same witness observes a host built-in cfg as active,
  the default feature cfg as active, and an unsupported custom cfg as unknown.
  Architecture open issue 11 is therefore ratified rather than deferred.
- A separate reviewable `git-split` consumer change adds sibling property
  contracts for resume, abort, retry, and start; disambiguates the private
  recovery-id helper; and enables a hermetic binary dispatch contract. At
  consumer checkpoint `e916ba8`, default mode over `7541430^..HEAD` passes all
  35 isolated tasks with completed termination and no retained artifacts.
- The same consumer checkpoint completes all 70 coverage tasks. Twenty-one
  pass and 49 fail with exact uncovered source evidence: 15 unit tasks expose
  existing example-test gaps and 34 property tasks expose narrow generated
  scopes, concentrated in `resume`. This is consumer coverage debt, not an
  unexplained target, contract, or tool difference.
- The mutation comparison also completes all 70 tasks. Fifty-eight pass and 12
  fail: three unit tasks and nine property tasks retain 25 mutants. The run
  reports 23 caught and 102 unviable task-class outcomes, with zero timed-out
  or unaccounted outcomes. Every survivor is bound to an exact function,
  class, source location, and mutation operator; the strict failure therefore
  agrees with the coverage diagnosis.
- `README.md` publishes the exact stable and coverage toolchains, Cargo-tool
  pins, supported report schema, schema-V11 document shapes, V1 through V10
  compatibility guarantees, stable exit table, mode claims, cleanup behavior,
  and trust boundary.

Post-delivery sequence:

1. Repeat the three real self-dogfood modes and one consumer comparison after
   any future behavior change that is not exercised by the existing witnesses.
2. Keep `git-split` gate adoption separate. If it adopts the strict modes,
   expand its unit and generated contracts until the recorded 70-task coverage
   and mutation comparisons pass; do not weaken this tool's class-independent
   claims to make adoption easier.
3. Treat every uncovered region and surviving mutant as a data-model finding
   before treating it as a test gap. Apply `state-space-minimization` and its
   formal calculus: state the invariant and distinguish the representable
   states from the contract-valid states. Prefer a constructive data type whose
   inhabitants are exactly the valid states, or the data structure that
   supports the required operations without intermediate conversions. Use a
   sealed smart constructor only when Rust cannot express the invariant
   constructively. Let the narrower representation delete defensive branches
   and mutation sites before adding tests. Use a `formal-design` round when
   more than one carrier or representation remains viable; skip it when
   reviewed semantics determine one mechanical simplification.
4. Classify each mutation against the valid state set. When the mutated form is
   equivalent for every valid input, adopt the narrower implementation or
   refactor the representation so the mutation cannot be generated. Add or
   strengthen a test only when a real contract-valid input distinguishes the
   original behavior from the mutant. Never introduce a test-only constructor
   or recreate an impossible state for coverage.
5. Continue preserving or adding unit and property contracts one function at a
   time. Move an existing legacy witness without changing its behavior. For
   genuinely uncovered valid behavior, add unit coverage first, then applicable
   property coverage. A function with neither a receiver nor a value parameter
   does not require an artificial property test; when such a property class is
   authored, it remains enforced. For each atom, run focused coverage, focused
   mutation, and clean `just ci`, then repeat the canonical empty-tree sweep to
   measure the remaining pre-plan backlog.
6. Use exact function queries to drive every newly mapped unit and property
   class to 100% isolated coverage without waiting for the full sweep to plan.
7. Completed: the owner-qualified grammar resolves idiomatic same-named
   methods without production renames. Equal or ancestor-related projected
   namespaces refuse before inventory or execution. Rename a production symbol
   only when its name is independently wrong.
8. Classify and repair the first exact target reported by the canonical
   empty-tree coverage sweep, then repeat the sweep to measure the remaining
   missing contracts, legacy paths, and empty private scopes.
9. Once the full empty-tree coverage sweep passes, begin the empty-tree
   mutation sweep in the same deterministic order.

The 2026-08-19 workspace, lockfile, and ambient-input repairs completed the former
configuration-input and artifact item. The pinned Cargo build selects one root
or nested workspace inside the Git repository; its relative identity and
lockfile bytes or absence are captured; and one owned lock is seeded or
generated for every later Cargo child. Those children run from the selected
workspace, freeze resolution directly or through their Cargo-driver interface,
and leave metadata and phase-specific targets below the invocation root.
Postflight rechecks the selected workspace's source lock, configuration graph,
and complete inherited child environment after the scrub policy. Their three
non-secret identities are required by `RepositorySnapshot`, V5-and-later
`run_id`, and every planned V5-and-later event. Cargo-driven rustc probes now
obtain the
compiler-visible cfg and resolved feature set under the same explicit host
target, test profile, and owned lock used by inventory and every verification
adapter. Package targets must agree. Mutation refuses cargo-mutants
configuration, lists workspace candidates with `--workspace`, and relists and
executes target candidates with the owning `--package`; nextest receives an
owned configuration/store in every mode;
inventory and default task relist/run pass `--workspace` to cargo-nextest; and
coverage suppresses instrumentation cfgs that would change source activity and
passes `--workspace` to cargo-llvm-cov so member-package contracts are built.
Schema V5 retains V4's sealed plan
and exact collected outcomes across setup and collection refusals, records
execution, postflight, cleanup, and termination independently, and fails
indeterminate termination closed. Indeterminate termination is the outer exit
projection, so it retains every sibling failure in JSON while always returning
the internal failure class.
Exact nextest filters now project the retained package, runner binary ID, and
fully qualified test name. The real fixture duplicates one name across two
packages and two binaries in one package, proving that package-only projection
is insufficient and the binary-qualified projection round-trips exactly.
Default execution now also opts into cargo-nextest's pinned
`libtest-json-plus` format `0.1`. Its bounded parser accounts for every intended
test lifecycle and package/target/kind suite summary, accepts interleaving and
repeated suite sessions, and admits outside-selection events only for exact
relisted ignored mismatches that never execute. It refuses malformed, missing,
duplicate, unexpected, executed-filtered, overflowing, negative, truncated,
skipped-required, or exit-inconsistent results. Passing no longer follows from
a zero process exit alone.
Coverage now forwards the captured Cargo profile after cargo-llvm-cov's
`nextest` subcommand as `--cargo-profile test`. A real pinned-tool witness
proves both coverage classes on an ordinary package and prevents regression to
top-level `--profile test`, which cargo-llvm-cov 0.8.7 translates into
nextest's unrelated configuration-profile selector.
Schema V6 retains the exact program and ordered arguments admitted by the
process boundary for observed task failures. Every planned-task failure now
states what was checked and found, its exact function and task class, the
relevant exact tool table, and the next useful corrective action. A refusal
before the process boundary records a `not-observed` command state instead of
inventing a command. V1 through V5 rendering remains byte-compatible.
Nextest list observations now survive inventory and round-trip refusals, and
cargo-mutants execution observations survive outcome parsing and accounting
refusals. Adapter and boundary tests prove both paths produce observed failed
tasks with their exact attempted commands.
Schema V7 embeds the structured target identity and exact contract-class set
inside each planned-task failure rather than requiring a consumer to infer
them from surrounding fields. The identity includes the canonical function
name and closed free, inherent, or trait owner representation, so same-named
methods never rely on a display string. It also closes the taskless pre-plan surface:
selector, repository, resolution, discovery, contract-mapping, planning,
metadata, probe, and mutation-listing refusals name their exact stage. A child
that completed before later metadata, workspace, compiler, exact-tool, or
inventory projection refused retains both its exact request and bounded result;
an unobserved child is never fabricated. Current-directory and invocation-root
creation refusals emit taskless evidence without inventing cleanup. Mutation
execution fixes cargo-mutants' inner limit at `--jobs 1`, independently of the
outer scheduler. Tool evidence deliberately records logical command boundaries,
exact reported identities, and the inherited-environment fingerprint rather
than claiming an unproved physical executable pathname.
Git command, snapshot, resolution, normalization, and source-read projections
now retain the exact completed child and artifact. Source absence requires a
successful root-anchored literal tree listing, and one typed per-tree/path
cache reuses the same present, absent, or refused result through later mode
preparation. Later module and discovery refusals retain every successful
source acquisition they jointly used, in causal order, including both
conventional candidates and recorded-claim provenance. Completed
cargo-mutants initial, global, and target listings
likewise retain their exact request and bounded artifact through failed exits,
parse refusals, and selection-projection refusals.
Schema V8 preserves every jointly causal completed pre-plan child without
changing V1 through V7 bytes. Ordinary post-child refusals use a non-empty
ordered `children` array, so a Cargo configuration disagreement retains both
target probes. Every post-acquisition source-read refusal uses a non-empty
ordered `acquisitions` array whose elements contain their exact non-empty
`calls`: present source retains listing then blob, while proven absence retains
only its listing. Pre-acquisition Git refusals keep their singular shape.

Acceptance:

- malformed Git data, paths, tool JSON, oversized output, signals, and child
  failures have bounded typed results;
- cleanup removes only invocation-owned paths and reports every retained path;
- no child tool writes build or verification artifacts inside the repository;
- all three modes have end-to-end fixture witnesses;
- `git-split` comparisons find no unexplained target, test, coverage, or
  mutant differences;
- installation pins or checks every correctness-relevant tool version; and
- documentation states precisely what each mode proves and does not prove.

## Stage 9: Compose Exact Function Selection

Goal: let a caller directly verify exact current functions and optionally
intersect them with one ordinary Git selector without widening either operand.

Delivered commits:

1. `docs: specify composable function selection`
2. `feat: add validated function queries`
3. `feat: add canonical function query sets`
4. `feat: add composable target selections`
5. `feat: inventory current functions`
6. `feat: resolve current function queries`
7. `feat: compose function selection`
8. `feat: record function selection evidence`
9. `refactor: share Cargo discovery inputs`
10. `feat: add pipeline function selection`
11. `feat: expose function selectors`
12. `fix: bound parsed function queries`
13. `feat: add streaming function query ingress`
14. `fix: reject unbounded embedded requests`
15. `test: exercise partial function intersections`
16. `test: exercise invocation root refusals`
17. `docs: document bounded function selection`
18. `refactor: disambiguate selection parser contracts`
19. `test: exercise selection refusal contracts`
20. `test: exercise streaming query ingress`
21. `test: exercise function query parsing`
22. `test: exercise canonical function query sets`
23. `test: exercise target selection algebra`
24. `test: exercise bounded function query lists`
25. `test: characterize current discovery refusals`
26. `test: exercise current discovery refusal state space`
27. `test: exercise current resolver state space`

Acceptance:

- `--function` is repeatable and at least one function or positional selector
  is required;
- selector-only commands preserve their existing plans, evidence semantics,
  and exit status;
- function-only commands resolve exact supported functions from the captured
  current checkout;
- combined commands compute changed targets intersected with resolved
  canonical function identities;
- missing, inactive, unsupported, and ambiguous queries refuse, while a valid
  query outside the Git change produces an explicit zero-task
  `empty_selection`;
- the optional `--` delimiter is semantically invisible;
- schema V9 records normalized selection and per-query disposition while V1
  through V8 compatibility fixtures remain byte-identical; and
- direct, partial-intersection, and empty-intersection witnesses pass focused
  default, coverage, and mutation checks before the clean full gate.

## Stage 10: Represent Mutation Non-Applicability

Goal: accept a selected supported Rust function for which the pinned
cargo-mutants version generates no candidate without inventing production
branches, reporting an empty function selection, or claiming mutation success.

Status: Delivered.

Target commit:

1. `fix: represent mutation non-applicability`

Acceptance:

- a complete pinned workspace listing and exact structural attribution are the
  only authority that may prove zero generated mutants;
- zero selected functions remain `empty_selection`, while selected functions
  with no candidates retain their unit task and optional property task as
  `not_applicable/no_generated_mutants`;
- no global, target, or execution child starts for an all-empty candidate
  projection, and no ordinary mutation evidence or coverage claim is emitted;
- all-non-applicable mutation runs have aggregate verdict `not_applicable`;
  mixed passed and non-applicable mutation runs have aggregate verdict
  `passed`;
- stable non-applicability exits zero, while input drift and every unproven
  absence still fail closed;
- schema V10 records structured applicability and V1 through V9 compatibility
  fixtures remain byte-identical; and
- deterministic all-empty and mixed tests, a real cargo-mutants iterator-method
  fixture, exact downstream replay, focused coverage and mutation, and the
  clean full gate all pass.

Focused downstream witness on 2026-08-23:

- the clean target remained at
  `a163bed4383b7a9d2fc3a5a6650c2bc6e94b1d4f`, tree
  `86688503cf779c2dbf4e70d632b8ded8bfe637ac`;
- this command exited zero:

  ```sh
  /Users/dkubb/workspace/dkubb/rust-test-isolator/target/debug/rust-test-isolator --mutate --jobs 1 -- HEAD^..HEAD
  ```
- the run retained exactly the unit and property tasks for
  `dag::Dag::nodes`, both `not_applicable/no_generated_mutants`, with aggregate
  verdict `not_applicable`; and
- no mutation execution child started. This is a focused single-commit witness,
  not the complete downstream per-commit replay.

## Stage 11: Qualify Public Contract Namespaces

Goal: let idiomatic same-named functions retain distinct exact contracts while
refusing every namespace projection that could let one function's tests prove
another function.

Status: In progress.

The [Stage 11 closure plan](STAGE_11_CLOSURE.md) organizes the remaining work
into 11 PR groups in dependency order, with planned branches, merge boundaries,
prerequisites, direct dependents, downstream reach, and exact evidence outputs.
Original items 01–09 normally land separately; 10–12 form one qualification PR,
and 13–16 form one delivery PR. Repairs may split into independently green PRs.
Use that execution schedule for closure; the mechanism and migration lists
below record implementation history, not the outstanding PR sequence.
Execution also discovered and completed G00, PR 26's repository-local pull
request template. G00 is a publication prerequisite, not another Stage 11
acceptance item or a change to the 11 closure groups.

Mechanism commits:

1. `Add owner-qualified contract namespace contract`
2. `feat: add owner-qualified contract namespaces`
3. `fix: distinguish disjoint mutation candidates`
4. `fix: refuse overlapping contract namespaces`
5. `feat: distinguish generic trait owners`
6. `fix: constrain global mutation proofs to captured source spans`
7. `fix: retain target span projections through mutation execution`

Acceptance:

- free functions map to `tests::<function>::<test-name>`;
- inherent functions map to
  `tests::<type-path>::<function>::<test-name>`;
- trait-associated functions map to
  `tests::<type-path>::<trait-path>::<function>::<carrier-paths>::<test-name>`,
  with one shared segment when the final trait component equals the function;
- supported top-level type-path argument carriers follow the function in
  source order, so `<From<process::Error> for Error>::from` maps to
  `tests::error::from::process::error::<test-name>`;
- property contracts mirror the same structure below `proptests`;
- type and trait path components use snake-case Rust module spelling and retain
  real `::` boundaries, while function and test names remain exact and
  case-sensitive;
- exactly one test-function leaf follows every projected prefix;
- every selected target's relevant public-contract scope is projected before
  test inventory or mutation listing, and equal or ancestor-related prefixes
  report every conflicting source function and prefix before a runner;
- direct function selection cannot hide an unselected collision in the same
  relevant scope;
- same-named methods on distinct non-colliding owners map independently, while
  owners such as `Url` and `URL` refuse after both project to `url`;
- schema V11 retains supported generic trait arguments in structured owner
  evidence while V1 through V10 remain byte-compatible, with identity, task,
  and scope ordering and deduplication applied only after projection into the
  selected schema while selection queries retain caller order;
- no production function is renamed merely to satisfy the contract grammar;
- every non-empty mutation proof and execution intersects its exact candidate
  regex with an invocation-owned diff of selected captured function line spans;
  global and target relistings retain complete reported-count and structured
  candidate-set equality, and execution reuses its target's proven inputs;
- the pinned cargo-mutants 27.1.0 contract demonstrates the original
  regex-only leak of an unrelated struct-field candidate, its exclusion by the
  line projection, and the equality refusal for a same-line non-function
  candidate that the projection cannot exclude;
- every repository contract that mapped before Stage 11 remains usable after
  its existing unit and property witnesses move to the exact owner namespace;
  and
- exact self-coverage and self-mutation pass for the namespace delivery and
  for the disjoint-candidate attribution repair exposed by dogfooding, followed
  by the clean full repository gate.

Current migration checkpoint:

- the migrated source-file groups now qualify the `Key`, `Repo`, `Selector`,
  `Workspace`, coverage-adapter, `FunctionQuery::parse_query`,
  `SchemaVersion::{number,parse}`, and related trait contract namespaces;
- the [Stage 11 migration ledger](STAGE_11_MIGRATION.md) enumerates all 128
  mandatory legacy prefixes and 412 legacy test leaves, all of which remain
  usable under their exact owner paths;
- `Analysis::terminal` retains its existing unit and property witnesses under
  its exact owner path; focused default passed one task, and focused coverage
  and mutation each passed both contract-class tasks;
- `Selection::{global_proof,global_regex}` retain their existing unit and
  property witnesses under their exact owner paths; each focused default run
  passed one task, and each focused coverage and mutation run passed both
  contract-class tasks;
- `TargetSelections::require_executor` retains its existing unit and property
  witnesses under its exact owner path; focused default passed one task, and
  focused coverage and mutation each passed both contract-class tasks;
- `TaskReport::human` retains its existing unit and property witnesses under
  its exact owner path; focused default passed one task, and focused coverage
  and mutation each passed both contract-class tasks;
- `ModuleIndex::from_sources` retains all 38 existing unit and 50 existing
  property leaves under its exact owner path; focused default passed one task,
  and focused coverage and mutation each passed both contract-class tasks;
- selection `Error::{class,remedy}` retain their existing unit and property
  witnesses under exact owner paths; focused default passed both functions,
  and focused coverage and mutation each passed all four contract-class tasks;
- selection `<fmt::Display for Error>::fmt` retains its existing unit and
  property witnesses under its full trait-owner path; focused default passed
  one task, and focused coverage and mutation each passed both contract-class
  tasks;
- discovery `<fmt::Display for Error>::fmt` retains its existing unit and
  property witnesses under its full trait-owner path; focused default passed
  one task, and focused coverage and mutation each passed both contract-class
  tasks;
- `PlanlessChildStage::child_planless_stage` retains its existing unit and
  property witnesses under its exact owner path; focused default passed one
  task, and focused coverage and mutation each passed both contract-class
  tasks;
- `PlanlessFailure::child_refusal` retains its existing unit and property
  witnesses under its exact owner path; focused default passed one task, and
  focused coverage and mutation each passed both contract-class tasks;
- `PlanlessGitStage::planless` retains its existing unit and property
  witnesses under its exact owner path; focused default passed one task, and
  focused coverage and mutation each passed both contract-class tasks;
- `Run::events` retains all 48 existing unit and two existing property leaves
  under its exact owner path; focused default passed one task, and focused
  coverage and mutation each passed both contract-class tasks;
- `ExitStatus::of` retains all nine existing unit and its existing property
  leaf under its exact owner path; focused default passed one task, and focused
  coverage and mutation each passed both contract-class tasks;
- model-selection `<error::Error for Error>::source` retains its existing unit
  and property witnesses under its full trait-owner path; focused default
  passed one task, and focused coverage and mutation each passed both
  contract-class tasks;
- model-selection `<fmt::Display for Error>::fmt` retains its existing unit and
  property witnesses under its full trait-owner path; focused default passed
  one task, and focused coverage and mutation each passed both contract-class
  tasks;
- `FunctionQueries::parse_queries` retains all five existing unit and five
  existing property leaves under its exact owner path; focused default passed
  one task, and focused coverage and mutation each passed both contract-class
  tasks;
- `FunctionQueryIngress::new` retains its existing unit leaf under its exact
  owner path; because it has no receiver or value parameter and authors no
  property contract, focused default, coverage, and mutation each passed the
  single applicable unit task;
- `FunctionQueryIngress::accept` retains all five existing unit and five
  existing property leaves under its exact owner path; focused default passed
  one task, and focused coverage and mutation each passed both contract-class
  tasks;
- `TargetSelection::parse_selection` retains all four existing unit and three
  existing property leaves under its exact owner path; focused default passed
  one task, and focused coverage and mutation each passed both contract-class
  tasks;
- `Dispatch::dispatch_name` retains its existing unit and property leaves under
  its exact owner path; focused default passed one task, and focused coverage
  and mutation each passed both contract-class tasks;
- `Dispatch::before_snapshot` retains all five existing unit leaves and its
  existing property leaf under the same exact owner path; focused default
  passed one task, and focused coverage and mutation each passed both
  contract-class tasks;
- `Dispatch::after_snapshot` retains both existing unit leaves and its existing
  property leaf under the same exact owner path; focused default passed one
  task, and focused coverage and mutation each passed both contract-class
  tasks;
- `Dispatch::head` retains all five existing unit leaves and its existing
  property leaf under the same exact owner path; focused default passed one
  task, and focused coverage and mutation each passed both contract-class
  tasks;
- `Dispatch::follows` retains both existing unit leaves and its existing
  property leaf under the same exact owner path; focused default passed one
  task, and focused coverage and mutation each passed both contract-class
  tasks;
- `ResolvedChange::compose` retains all five existing unit leaves and its
  existing property leaf under its exact owner path; focused default passed
  one task, and focused coverage and mutation each passed both contract-class
  tasks;
- `AggregateVerdict::verdict_name` retains its existing unit and property
  leaves under its exact owner path; focused default passed one task, and
  focused coverage and mutation each passed both contract-class tasks;
- `RunSummary::from_outcomes` retains all 20 existing unit leaves and its
  existing property leaf under its exact owner path; focused default passed
  one task, and focused coverage and mutation each passed both contract-class
  tasks;
- `RunSummary::first_failure_class` retains its existing unit and property
  leaves under the same exact owner path; focused default passed one task, and
  focused coverage and mutation each passed both contract-class tasks;
- `RunSummary::verdict` retains its existing unit and property leaves under the
  same exact owner path; focused default passed one task, and focused coverage
  and mutation each passed both contract-class tasks;
- `TaskState::task_state_name` retains its existing unit and property leaves
  under its exact owner path; focused default passed one task, and focused
  coverage and mutation each passed both contract-class tasks;
- `TerminalState::state_name` retains its existing unit and property leaves
  under its exact owner path; focused default passed one task, and focused
  coverage and mutation each passed both contract-class tasks;
- `TerminalState::terminal_coverage_claim` retains its existing unit and
  property leaves under the same exact owner path; focused default passed one
  task, and focused coverage and mutation each passed both contract-class
  tasks;
- `TerminalState::terminal_mutation_evidence` retains its existing unit and
  property leaves under the same exact owner path; focused default passed one
  task, and focused coverage and mutation each passed both contract-class
  tasks;
- `Lines::byte_range` retains all ten existing unit leaves and both existing
  property leaves under its exact owner path; one empty-text regression and a
  generated coordinate-model property repair the internal sentinel leaking
  into nonzero line ranges and close the previously uncovered fallible-input
  surface without changing the frozen legacy denominator; focused default
  passed one task, and focused coverage and mutation each passed both
  contract-class tasks;
- `CurrentFunctions::resolve` retains all 12 existing unit and four existing
  property leaves under its exact owner path; focused default passed one task,
  and focused coverage and mutation each passed both contract-class tasks;
- `CurrentFunctions::module_functions` retains its existing unit and property
  witnesses under the same exact owner path; focused default passed one task,
  and focused coverage and mutation each passed both contract-class tasks;
- discovery `Error::class` retains its existing unit and property witnesses
  under its exact owner path; focused default passed one task, and focused
  coverage and mutation each passed both contract-class tasks;
- discovery `Error::into_source_projection` retains all four existing unit
  leaves and its property witness under the same exact owner path; focused
  default passed one task, and focused coverage and mutation each passed both
  contract-class tasks;
- discovery `<error::Error for Error>::source` retains its existing unit and
  property witnesses under its full trait-owner path; focused default passed
  one task, and focused coverage and mutation each passed both contract-class
  tasks;
- On 2026-08-26, the clean Symbiote Simple branch
  `dkubb/fix/rti-owner-qualified-test-layout` at exact base `8367607`, head
  `30fcb7d`, and tree `e8e4159` moved only existing unit and property modules
  beneath their `Invocation` owner. Published RTI `0685d88`, tree `cff31fc`,
  binary SHA-256 `45e6d73bcc5410417348a582a20a7ea1f5b6a5b2794bf1e8edf5fee10239f1da`,
  independently passed the exact `8367607^..HEAD` consumer range: default
  passed three tasks, coverage passed six, and mutation satisfied six tasks:
  four passed and two were `not_applicable/no_generated_mutants`; its aggregate
  verdict was `passed`. Both repositories retained exact clean postflights. At
  that checkpoint, the branch was pushed but not merged and no pull request
  existed;
- dogfooding added two real `Repo::init` failure witnesses and strengthened the
  `Selector::parse` property family until both coverage classes and mutation
  passed independently;
- all 18 coverage-adapter methods in the frozen Stage 11 legacy migration
  denominator pass focused coverage and mutation, and every committed
  migration atom passes the clean full gate; and
- `impl From<process::Error> for Error` and
  `impl From<selection::Error> for Error` now retain distinct canonical
  identities and exact `::`-only contract namespaces.

## Stage 12: Refuse Lossy Legacy Owner Projection

Goal: prevent compatibility rendering from merging distinct current task
outcomes after an older schema erases generic trait-owner arguments.

Status: Delivered.

Acceptance:

- schemas V1 through V10 project the complete current task set before
  composing any event;
- two distinct current task identities that project to one legacy task
  identity produce a typed refusal naming the schema, both current tasks, and
  the shared projected task;
- no task observation or summary is emitted for a refused document;
- schemas V1 through V10 remain byte-compatible for every non-colliding
  document;
- schema V11 retains each supported generic owner and remains injective for
  the same task set; and
- exact unit and property witnesses cover every legacy schema using the
  already-supported pair `<From<process::Error> for Error>::from` and
  `<From<selection::Error> for Error>::from`.

This stage changes neither trait parsing nor the supported owner domain. The
separate nested-generic trait-owner stage depends on this refusal so expanding
the V11 identity domain cannot make legacy evidence silently lossy.

## Stage 13: Retain Nested Generic Trait Owners

Goal: identify public trait methods whose trait arguments contain nested
nominal generic paths without substituting caller or private-helper credit.

Status: Delivered.

Acceptance:

- the supported trait-argument grammar is an ordered recursive nominal forest
  whose generic arguments attach only to each path's final segment;
- model parsing consumes one aggregate 16-node budget before each retained
  child allocation, while source projection validates the complete forest into
  a typed carrier before rendering that bounded carrier without further
  refusal states;
- source discovery, `FunctionQuery`, `FunctionKey`, contract projection, task
  identity, run identity, and every V11 structured owner coordinate retain the
  exact recursive owner;
- `<TryFrom<Dag<NestedWorkflow<T>>> for Workflow>::try_from` maps to
  `tests::workflow::try_from::dag`, and
  `<TryFrom<RawWorkflow<T>> for Workflow>::try_from` maps to
  `tests::workflow::try_from::raw_workflow`, with property
  contracts mirrored below `proptests`;
- lifetime, syntactically explicit const, associated-constraint,
  parenthesized, qualified-self, reference, tuple and other non-path arguments,
  plus generics on non-final path segments, remain explicitly non-targeting;
- parser-only discovery treats a bare single-segment argument whose spelling
  matches an impl const parameter or a const item declared in the current or an
  enclosing inline module as non-targeting namespace ambiguity, even when a
  same-spelled type exists and rustc would resolve that program to the type;
- other bare paths inhabit the nominal source grammar without claiming that
  parser-only discovery resolved their semantic namespace;
- recursive structures that flatten to the same contract prefix refuse during
  collision preflight before inventory or execution;
- V1 through V10 erase the entire recursive forest only after proving the
  projected task set injective, so a collision refuses the whole document;
  and
- exact owner-qualified unit/property witnesses, full repository gates, and
  default, coverage, and mutation self-dogfood pass on the committed tree.

## Stage 14: Refuse Legacy Contract Prefix Widening

Goal: keep frozen legacy contract scopes from claiming a descendant current
scope after generic-owner projection.

Status: Delivered incrementally on `main`.

Accepted incremental mainline evidence:

- typed projection commit
  `f8c870876522560913cb0ea137ba02369f2ac9d5`, tree
  `e2fa44ff6f5a18b1226555b5563f7047e44aef89`, parent
  `e5c803f9781af6af3b9e007fa8f7bd275453a70c`; `just ci` passed 2,917
  tests and 2,581 coverage tests with zero uncovered functions, lines, or
  regions; default run `881a3cff7b70017de9f1a2bfa93ba615` passed 4/4,
  coverage run `3c422d179013955c1645c4aafda70675` passed 8/8, and
  mutation run `b76d214bf71db71f34a2e94bbc89ebd4` passed 8/8 with two
  caught mutants, 18 compiler-unviable candidates, and zero survivors,
  timeouts, or unaccounted outcomes; evidence-manifest SHA-256
  `69d590aa1c7634feda1c78734be5964e2ac9476321250d5dcb76a8ba5b56ff16`
  and independent-review SHA-256
  `8e07ce001b1730ecf22e01cacf0e8abc8a291003fd7fa6df3b660d605d0f5771`
  record PASS; PR #11 exact-head CI and push-to-main CI both passed;
- strict-antichain commit
  `f780165d441cdf8e7813dd623d1aa11dd9c8fee6`, tree
  `00c0870349de5b8331265116ae901e83a25595ad`, parent
  `f8c870876522560913cb0ea137ba02369f2ac9d5`; `just ci` passed 2,936
  tests and 2,592 coverage tests with zero uncovered functions, lines, or
  regions; default run `536f54cea05901c08fc9a8fe072af9ab` passed 10/10,
  coverage run `65221045df2538d3eb3f9e93efd3be87` passed 20/20, and
  mutation run `d1fa711e64d024c38a6c431aaab0b5a8` accounted for all 20
  tasks: 18 passed, two were explicit
  `not_applicable/no_generated_mutants`, 18 mutants were caught, 30 were
  compiler-unviable, and there were zero survivors, timeouts, or unaccounted
  outcomes; evidence-manifest SHA-256
  `56a3d1fc301ac17927f936ffc99e0e22160f5e1bda4de85bfd08644ced5b8ad3`
  and independent-review SHA-256
  `54316d3aaadf171aabb355c0c1223fa5dd1637dce11876fed4e5136292229aae`
  record PASS; PR #12 exact-head CI and push-to-main CI both passed; and
- ratified IDEA/ARCHITECTURE commit
  `6eef80d2e312a990553322347f05f41fe1b7f61c`, tree
  `23cd7f4cd1bd6f9ae69635df031857f177893e9e`, parent
  `f780165d441cdf8e7813dd623d1aa11dd9c8fee6`; `just ci` passed 2,936
  tests and 2,592 coverage tests with zero uncovered functions, lines, or
  regions; default run `dc6dd622d7c7e66e9318087f4656912d`, coverage run
  `70320b9d73b2fdaa2ac6faeb57e2121f`, and mutation run
  `cb0cab030b7e34500da00a29bb4da6f4` each recorded stable explicit
  `empty_selection` with zero function-verification credit; evidence-manifest
  SHA-256
  `76c5f48f38ef81e2ece8b8442567cea5d62930824d2c79dc1955e75a33b0c922`
  and independent-review SHA-256
  `44a1c1a013a9fd064e092dcd1181def3b2ab04f158344cdd45f8faeccdce6f50`
  record PASS; PR #13 exact-head CI and push-to-main CI both passed.

An immutable rejected candidate remains historical evidence only:

- rejected Green `0f86e3888424d01e75bafd6bee12cde6cd2cf954`, tree
  `ebbdda2cc6fa2222baebba76d229374191493831`, passed `just ci` but exact
  default run `6aa9b728fdc1fc2623e4766e231209e7` exposed three failing public-owner
  tasks and fail-closed checkout drift after an older V7 property generated a
  strict legacy ancestor pair and wrote `proptest-regressions/evidence.txt`.
  It receives no acceptance credit. The retained strict-antichain commit
  minimizes that property's representable state to safe siblings while the
  dedicated widening properties continue to prove refusal.

This PLAN-only successor cannot include its own commit or tree identity inside
its bytes. Its exact own-tree ordinary and explicit empty-selection gates,
independent review, hosted CI, final tree, and clean postflight belong in the
external delivery handoff. The three accepted identities above are ancestors
of authoritative RTI `main` and provide Stage 14 implementation acceptance.

The six-atom TDD sequence below is preserved as immutable historical
evidence. Atomic reconstruction supersedes it as the delivery history, so none
of those old commits or gates supplies current-tree acceptance credit.

Historical enabling carrier evidence:

- commit `b3376a67563af01d1024aa41744544af062bcd9a`, tree
  `4eb2ca6df8b38ee47dc420e163514a308550ba21`, parent
  `979ff132c9ad6f9edbcf725e50e521e9cd4f7cae`;
- Rust/Cargo 1.98.0 binary SHA-256
  `e1837e668d9c06069786b495fb1fb2aea48862e90eb2a8e2d61f71cc94217603`;
- `just ci` passed; default run
  `dcf4f35a1de139e2684331708991934f` passed 9/9, coverage run
  `93220033278861ecd26f9fdb0de01b84` passed 18/18, and mutation run
  `c1dde045950fd89ac6d00d3a94301e37` passed 18/18, each with stable
  postflight; and
- evidence manifest SHA-256
  `d46352caa6a95c0e847dc35504bed70f6308057c21813b6f77f0c46c3acf0cb2`
  and independent review PASS with zero findings or open questions.

The adjacent Red uses two distinct private tasks so legacy task-identity
collision cannot mask the contract-prefix defect. It varies both closed
contract classes and both current-prefix orderings, retains equality, sibling,
and V11 positive controls, and accepts only the exact typed missing refusal
from each evidence entrypoint. This is expected-failure evidence, not delivery
credit for the run-wide preflight.

Historical retained run-wide Red evidence:

- commit `52929eab6ea3fbd35db97e377c6a8f300dc9fb84`, tree
  `d250cb4a947dd5bf2a83f3f6c1744c01c2a07172`, parent
  `b3376a67563af01d1024aa41744544af062bcd9a`;
- Rust/Cargo 1.98.0 binary SHA-256
  `ee003188805b8d67a74527ce1b04b8f31d30c017873f8389fff22778d2e612d6`;
- `just ci` passed; default run
  `5b41d6e84d7877feafbe6febc997aaf1`, coverage run
  `5f2e5c8d70674faad8e78b4902514caa`, and mutation run
  `138c0838954bf7d53ceeb15656505c8c` each recorded stable explicit
  `empty_selection`; and
- evidence manifest SHA-256
  `1ee584185c70c9a03c7ea0a48c434936c10659afc84b7355fbcecad909d9795e`
  and independent review PASS with zero findings or open questions.

The comparator prerequisite keeps global `LegacyContractPrefix::Ord` frozen
for V1-through-V10 wire compatibility. Its final assertion instead requires a
preflight-only structural comparison to place a descendant beside its
ancestor even when a safe sibling would interpose under wire order. The Red
accommodation maps that missing comparison to frozen `Ord` and accepts only
the exact derived-order mismatch. A separate positive control retains the
published safe-sibling wire order.

Historical comparator Red evidence:

- commit `5c69a3a2dc1783a28a053e523ac25086da34648d`, tree
  `7eb1eb8fc31de72a357f73a8311f1d2974afa590`, parent
  `52929eab6ea3fbd35db97e377c6a8f300dc9fb84`;
- Rust/Cargo 1.98.0 binary SHA-256
  `6b2f78f7ad79b2ab3b5fb96259309e876b5acb4bab79e4a1ebb4b31a70c02e0e`;
- four-thread `just ci` passed all 2,910 tests and zero-uncovered coverage
  after two retained default-concurrency failures in an unrelated
  cancellation timing test whose exact focused rerun passed;
- default run `b5a15ecf7f6ad5458a451a2ded244286`, coverage run
  `b2e9e40396b949b59f9573c3e9163138`, and mutation run
  `a434410214c1b6f2d7d9bc30a59ac7d3` each recorded stable explicit
  `empty_selection`; and
- evidence manifest SHA-256
  `08f895124cd5327441537dd6e688d1baf7fe36edf1892456ed6f4c8d5d5f83a3`
  and independent review PASS with zero findings or open questions.

The adjacent Green adds only the preflight comparator, leaves global wire
ordering unchanged, and removes only the Red accommodation.

Historical comparator Green evidence:

- commit `2a9eb8b964a4bd0925dcbc92e0e38c3486c1336c`, tree
  `a4200e77752e8c837edaa2069589f34c6b58326b`, parent
  `5c69a3a2dc1783a28a053e523ac25086da34648d`;
- Rust/Cargo 1.98.0 binary SHA-256
  `10ef1e4e770d98fd842e086351f84dd619f3f503d0139c58f6556e4bd004a07b`;
- four-thread `just ci` passed all 2,910 tests and zero-uncovered coverage;
- default run `b56ed2c6d1734844d2ff09e861990d16` passed 1/1,
  coverage run `0857852c8047585aa5d170d8ad648cdf` passed 2/2, and mutation
  run `93b5b9015d9b0d58fece6a62f881bf05` passed 2/2 with zero survivors,
  timeouts, or unaccounted outcomes and one compiler-unviable replacement in
  each contract class; and
- final evidence manifest SHA-256
  `bf7c29509b9cfabdc60802dd316a7904b52ad0611d18d7425d515bbcc29a30cb`
  and independent review SHA-256
  `99c160142b10aa7be04ce7c6fe9a7eb818ae7b26ecfb058e7b0e032c70313b48`
  recorded PASS with zero findings or open questions.

The expanded run-wide Red enumerates every inhabited `TaskScope` and selected
contract-class pair, both evidence entrypoints, every legacy schema, and both
current-prefix orderings. Its separate three-key witness retains the strict
ancestor and descendant around the frozen-wire-order interposer, while V11
keeps all three exact current prefixes.

Historical expanded run-wide Red evidence:

- commit `5d62235905bbd259a35377fdc8a997bdcebdd0a3`, tree
  `8341afaf672038e3d964b11390d88dd3c31153d4`, parent
  `2a9eb8b964a4bd0925dcbc92e0e38c3486c1336c`;
- Rust/Cargo 1.98.0 binary SHA-256
  `430f909614d0205a988dcd8f283debdfb787914b8b137e0b8a6b093d3ce57a5d`;
- four-thread `just ci` passed all 2,914 tests and zero-uncovered coverage;
- default run `c0832ea9a137a3a0991eec92f0edc8af`, coverage run
  `4e9f394033d6ad61c4e23fd19a734e00`, and mutation run
  `a948ca3af15ff5ffb4307e84cd029f48` each recorded stable explicit
  `empty_selection`; and
- final evidence manifest SHA-256
  `2b91e0b6ceb02fa8ea4414f80f473c811b5827e77e31f61ad054c060eb9f34ac`
  and independent review SHA-256
  `ab8d87f34ca2c30f2a2d1fef8ac616475af6b0c71fbc6c3ef5e4aa77f0de0f79`
  recorded PASS with zero findings or open questions.

The historical pre-factor run-wide Green retained one typed equality quotient
per contract class.
Frozen `Ord` chooses one deterministic exact current representative for each
equal legacy projection, then the separate structural comparison makes every
proper descendant interval contiguous, so an adjacent pair witnesses any
ancestry. Only adjacent distinct representatives reach the one-direction
widening proof constructor. This removes reverse and equal branches from the
representable proof state, keeps task-identity collision first, and bypasses
the lossy preflight for V11. The implementation removes only the Red
accommodations.

Historical run-wide Green evidence:

- commit `c569d1bc41b66e1f986c069c97481d9a1e5e1ab1`, tree
  `98c2728173b987c3797d14e38f135d582a971161`, parent
  `5d62235905bbd259a35377fdc8a997bdcebdd0a3`;
- Rust/Cargo 1.98.0 binary SHA-256
  `4b980b97085aec19dc82fca86f8eaac8d8de5edfaebb68a290d982a81870b89e`;
- four-thread `just ci` passed all 2,914 tests and zero-uncovered coverage;
- default run `25ddeb1678e5ecf1369fc914a0540afb` passed 7/7, coverage
  run `b5070a988728ac4fa5a8a5dc2e9bf614` passed 14/14, and mutation run
  `bf5f9dd878ea9e5458673188703b2899` passed all 14 tasks: 12 passed and
  two were explicit `not_applicable/no_generated_mutants`; nine distinct
  mutants were caught, 15 were compiler-unviable, and there were zero
  survivors, timeouts, or unaccounted outcomes; and
- final evidence manifest SHA-256
  `d2d5bd16270f136c16162c9a44da62481851f5ba8d683a4c7e33b16c8eadc6ab`
  and independent review SHA-256
  `60566a657fc20a3a8e95e1b62f19e2ba1915835df4a256d94519730384301a33`
  recorded PASS with zero P0-P3 findings or open questions.

Two broader candidates are rejected and receive no acceptance credit. Green
`028e78bc4395f93214aafc948635ec4474e79144` failed property coverage and an
independent completeness review. Combined Red
`4f15c3f2d925a43c0dd56a35605a147b874a6272` passed its exact gates but mixed
the comparator and run-wide contracts and would have required changing frozen
global order. Comparator Green `b7430e4dfb11460ebf8112fe266fc64ea102ee43`
passed exact gates but its independent review found the Stage 14 delivery row
still called the implemented comparator pending; its rejected evidence
manifest is
`09dfb84b014cf678c29f39d1cac7436599f1fe19515008dc54e8b66d01c875f3`.
None of these identities remains in branch history.

Acceptance:

- current prefixes remain typed and exact in V11;
- V1 through V10 project each contract class independently and canonicalize
  equal prefixes before any ancestry proof, preserving the existing equal
  generic-owner compatibility behavior;
- the distinct projected prefixes form a strict antichain, so either strict
  ancestor direction refuses the whole legacy document before its first event;
- the invariant-bearing refusal names the schema and class, both current
  source prefixes, and the derived projected ancestor and descendant without
  replacing the separate legacy task-identity collision refusal;
- bounded structured cross-task witnesses cover both contract classes,
  equality canonicalization, structural siblings, and projected order that
  differs from current-prefix order; and
- exact owner-qualified unit/property witnesses, full repository gates, and
  default, coverage, and mutation self-dogfood pass on both current atomic
  code trees; historical enabling, Red, and Green trees remain evidence only.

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

That definition is satisfied. A fresh independent
IDEA-to-ARCHITECTURE-to-PLAN audit at `275364e` confirmed the reconciled V8
delivery and found no remaining Stage 0 through 8 acceptance gap. The clean
full gate and all three exact-head modes pass at the recorded 2026-08-19
checkpoints. Consumer adoption debt remains outside this repository and does
not weaken or expand the delivered product claims.

Stage 9 is a post-delivery extension and is not part of that historical
completion claim. It is now delivered: its schema-V9 compatibility witnesses,
three selection forms, focused self-dogfood, clean full gate, and fresh
IDEA-to-ARCHITECTURE-to-PLAN audits pass at the recorded 2026-08-22 delivery
checkpoint.

Stage 10 is a delivered post-delivery compatibility repair. Its schema-V10
applicability witnesses, frozen V9 projection, real cargo-mutants absence
fixture, focused exact Symbiote replay, full 62-task coverage and mutation
self-dogfood, clean full gate, and fresh IDEA-to-ARCHITECTURE-to-PLAN audit all
pass on the committed repair.

Stage 11 is not yet delivered. Its owner-qualified unit and property
namespaces, exact case-sensitive leaf matching, early equal-or-ancestor prefix
collision refusal, direct-selection witness, same-named owner fixture, focused
self-coverage, and focused self-mutation pass. The adoption audit found 66
formerly usable public mappings and 101 dependent private mappings that
required legacy contract-path migration. Stage 11 completes only after those
167 mappings are preserved, the clean full gate, exact aggregate mechanism
self-dogfood, complete exact own-tree evidence for every Rust-affecting commit
retained in the Stage 11 range, and an independent
IDEA-to-ARCHITECTURE-to-PLAN audit pass. Genuinely absent contracts and empty
private scopes are separate post-migration hardening debt; they do not gate
Stage 11 delivery. A missing class below an existing eligible
production-active public provider is repaired only beneath its exact
owner-qualified namespace; it is not an empty private scope. An empty private
scope means production discovery found no eligible production-active public
provider in the same Cargo target and logical module. That structural refusal
is not proof that the private function is dead code. If the function is
reachable only through genuine production entrypoints or public interfaces
outside the eligible scope in a supported production configuration, including
a child module's public interface or a binary entrypoint, the owner refactors
it so an eligible production public contract in the same Cargo target and
logical module reaches it and authors that provider's exact contract. Before
removing it, the owner proves it unreachable through every genuine production
entrypoint and public interface in every supported production configuration,
including other logical modules. Widening private visibility merely for RTI
eligibility, a direct private contract, or a test-only public API is not a
repair.

If an eligible provider can reach the function with a genuine production-valid
input but its current exact contract does not, the owner strengthens that
provider's exact contract to witness the reachable behavior.

The owner-credit additions to the Stage 4, Stage 6, and Stage 7 acceptance
lists are current Stage 11 requirements, not claims about the historical
`275364e` audit; Stage 11 closure must bind them to the implementation, exact
aggregate evidence, and an independent audit. The Stage 11 migration ledger
records the preserved subset of 128 prefixes and 412 leaves; the retained
range also includes mechanism, support, and post-ledger hardening commits whose
own-tree evidence remains part of Stage 11 acceptance. Exact aggregate
mechanism self-dogfood, complete exact own-tree evidence for that retained Rust
history, and the independent audit remain before Stage 11 delivery.
