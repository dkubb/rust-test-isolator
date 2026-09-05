# Stage 11 Closure Plan

Stage 11 remains **In progress**.

## Current Work Policy — 2026-09-05

Current-main qualification supersedes the historical replay execution plan
below. Qualify every current public and private production function in the
workspace's active library and binary targets, including nondefault production
members, with independently reconciled source inventory and separate default,
coverage, and mutation evidence on one unchanged tree. Explicit test-support
exclusions require source/manifest evidence. Repair blockers through small
serial reviewed PRs, then reconcile closure documentation with accepted results.
Exhaustive selection and binary-entrypoint qualification are unfinished work,
not capabilities claimed by this notice.

Follow the canonical [development protocol](../README.md#development) for
gate order, provisional candidates, split full-gate recipes, and evidence reuse.
This notice governs remaining work wherever the historical sections below
describe a different execution order. Do not resume historical replay ordinals
or the 513 missing-cell campaign. Preserve incomplete historical receipts as
unverified; current success cannot retroactively mark them passed. Historical
G08a candidate and G09 dependency statements are checkpoint records, not the
current queue. Final closure reconciliation remains pending.

## Historical Execution Plan

This is the execution-order companion to [PLAN.md](PLAN.md), subordinate to
[IDEA.md](IDEA.md) and [ARCHITECTURE.md](ARCHITECTURE.md). It covers closure of
owner-qualified public contracts, not a new feature roadmap. Each outstanding
item lists its prerequisites, direct dependents, output, and completion gate.
The 2026-09-03 request authorizes this planning update; listing a repair or
publication step does not mean that step has run or that a new policy is adopted.

The [PR delivery sequence](#pr-delivery-sequence) is the operational work list:
11 Stage 11 PR groups, normally one original item per PR, with two explicitly
justified final groups. Execution also discovered one publication prerequisite,
G00, which is recorded separately from the original 16 stable acceptance
milestones. Branch names below are planned names unless an accepted identity is
shown; group IDs are not GitHub PR numbers.

## Verified Starting Point

The planning baseline is accepted main
`20632d1be899adace763373f028f530449b932e2`, tree
`c1f5c9b6565218f7f2d08b88d5805b6c6818e337`. The retained merge/cleanup queue is
complete: PRs 23–25 landed the final source-span code and documentation; main
CI run `33703970882` passed. At inspection, the sole local checkout was clean
on main, no open PR remained, and no active goal existed. These are dated
observations, not a substitute for revalidation at execution time.

During G01, the PR workflow required a repository-local template. G00 added the
reviewed template through PR 26 at candidate `9f874370975997b98f4c225f551640ea8674e58f`.
Exact-head CI run `33799922553` passed; merge
`676444b2337b29471b6401b24ec2e2bc0cd8fc28`, tree
`7bcb054ec7e9959a0328bb9357150fd946fb4936`, then passed main CI run
`33799939362`. This accepted operational prerequisite does not enlarge the
historical envelope or add a Stage 11 acceptance claim.

Known satisfied inputs:

- Stages 0–10 and 12–14 are recorded delivered. Their existing compatibility,
  nested-owner, legacy-projection, and prefix-refusal behavior must survive
  closure; they do not wait for Stage 11 to be relanded.
- [STAGE_11_MIGRATION.md](STAGE_11_MIGRATION.md) records all 128 mandatory
  prefixes and 412 legacy leaves preserved, with 46 exact commit/tree bindings.
  All 46 commits are ancestors of the planning baseline. Ancestry and ledger
  status do not independently establish that the required gates ran.
- The historical audit's 66 public mappings and 101 dependent private mappings
  are a different denominator from the 128 prefixes and 412 leaves. Reconcile
  both; do not add them or substitute one for the other.
- The latest qualified code atoms are `5020aa7` (global captured-span proof,
  PR23) and `92050f4` (target proof/execution, PR24); documentation atom `d5066c0`
  landed through PR25. Their reports are evidence candidates, not blanket
  proof for all historical Stage 11 commits or the aggregate mechanism.

### Historical Range and Mechanism Anchors

Use this conservative inventory envelope initially:
`ef5db1dd6ceae072db12d17f054475b485182282..20632d1be899adace763373f028f530449b932e2`.
It contains 124 commits including merges. The first endpoint is the parent of
the first Stage 11 contract commit. This is an inventory envelope, not a claim
that every one of the 124 commits needs an identical replay. Item 01 classifies
every entry before excluding any from Stage 11 acceptance.

| Mechanism | Accepted commit |
| --- | --- |
| Initial namespace contract | `5567ab1407dcda3b89e224486c96f096d217a5f3` |
| Owner-qualified namespaces | `c1d6188991a16c63df11049cffb74edc60b78c89` |
| Disjoint mutation attribution | `9818fc68364fb189f9f4c81861b1896fe82f9d5e` |
| Equal/ancestor namespace refusal | `2798197e66172503f399714dc49f02b1cb90add3` |
| Generic trait-owner identity | `ceab82d521e6394740cf73b58a796ccb0966fa03` |
| Global captured source spans | `5020aa789ac7856c301fc579b442b2cf65d06384` |
| Target projections through execution | `92050f40295ab2f9b9da51e3858872a38d70c5f3` |

The mechanism list alone is insufficient: include migration atoms, dependency
support, private-provider ownership changes, and post-ledger hardening retained
in the range. Account for merge integration trees separately from their source
atoms without double-counting the same patch as new work.

### Recovery Sources, Not Active Work Dependencies

Local evidence starting points, all outside removed worktrees:

- `/Users/dkubb/workspace/dkubb/rti-remaining-queue-execution.md`;
- `/Users/dkubb/workspace/dkubb/rti-cleanup-complete-2026-09-03.md`;
- `/Users/dkubb/workspace/dkubb/rust-test-isolator-branch-worktree-archive-2026-09-01`;
- `/Users/dkubb/workspace/dkubb/rust-test-isolator-branch-worktree-archive-2026-09-03`.

The latter archive's `index.tsv`, `README.md`, and `SUPPLEMENT.md` map original
paths to preserved histories, dirty states, and evidence tarballs. Dated backup
refs and reconstruction refs remain. Old absolute worktree paths in logs are
historical; the directories were deliberately removed. Generated executables
and build caches were not archived. Already-missing historical unstaged files
cannot be inferred from surviving indexes. Recover only necessary evidence or
isolated checkouts; never unpack raw Git metadata over the live repository.
Missing receipts or binary bytes are unknown/missing evidence, not success.

## Dependency and Priority Rules

An edge means an output is required, not merely that another item is convenient.
The graph below covers the currently known closure obligations. Audits may
discover new nodes; completeness of this plan is not a claim of omniscience.

1. Select only items whose prerequisites have accepted outputs. Independent
   ready items may proceed without waiting on one another's mutable worktrees.
2. Among equally weighted ready items, choose the largest number of **distinct
   transitive dependents** first. Count each descendant once, even if multiple
   paths reach it. This measures downstream reach, not immediate readiness.
3. Break equal reach by stable item ID. All listed items have equal scheduling
   weight initially; do not invent duration estimates or severity bonuses.
   A demonstrated blocking defect may change weights, with a recorded reason.
4. Recompute reach over unfinished nodes after a node is discharged, split, or
   added. Conditional work counts only when activated; do not inflate priority
   with hypothetical features or unapproved external consumers.
5. A failed gate reopens affected evidence and descendants; it is not a cyclic
   dependency edge. Preserve the rejected receipt, create a new attempt, and
   rerun exactly the outputs invalidated by the changed source/tree/toolchain.

The table is the resulting initial topological order. Numbers in prerequisite
and dependent columns are item IDs. Reach counts exclude the item itself and
out-of-scope downstream work. An audit/disposition is always required for 08;
code changes under it are conditional and may be discharged as unnecessary.

| ID | Outstanding item | Prerequisites | Direct dependents | Reach |
| --- | --- | --- | --- | ---: |
| 01 | Freeze identities and classify the retained range | None | 02, 03, 04, 06 | 15 |
| 02 | Recover and authenticate existing evidence | 01 | 05 | 11 |
| 03 | Reconcile migration and public/private mapping denominators | 01 | 05, 12 | 11 |
| 04 | Define the complete aggregate claim and selection matrix | 01 | 05, 10 | 11 |
| 05 | Build the exact-commit evidence and gap matrix | 02, 03, 04 | 07, 12 | 10 |
| 06 | Qualify reproducible replay environments and binaries | 01 | 07 | 10 |
| 07 | Classify gaps, refusals, and actionable blockers | 05, 06 | 08, 09 | 9 |
| 08 | Discharge or repair actual closure defects | 07 | 09 | 8 |
| 09 | Complete missing exact-own-tree commit evidence | 07, 08 | 10, 12 | 7 |
| 10 | Run exact aggregate default, coverage, and mutation | 04, 09 | 11, 12 | 6 |
| 11 | Run the clean full repository gate | 10 | 12 | 5 |
| 12 | Independently audit Stage 11 completeness | 03, 05, 09, 10, 11 | 13 | 4 |
| 13 | Ratify the closure documentation candidate | 12 | 14 | 3 |
| 14 | Qualify and independently review the final candidate | 13 | 15 | 2 |
| 15 | Publish, pass exact-head CI, and merge | 14 | 16 | 1 |
| 16 | Verify accepted main and record the closure receipt | 15 | None: terminal acceptance | 0 |

For example, 02, 03, 04, and 06 are all ready after 01. The first three have
reach 11 and precede 06 with reach 10; their equal reach is resolved by ID.
Once 02–04 finish, 05 and 06 tie at 10, so 05 comes first. The printed order
is a default serial schedule, not a fabricated edge from 05 to 06.

## PR Delivery Sequence

Work one group at a time: branch from accepted main, complete the group's
deliverable, qualify/review it, merge it, verify the merge, then start the next
ready group. Do not pre-create all branches or leave a long stack of mutable
prerequisites. G00 is the accepted operational prerequisite; G01–G11 are the
logical Stage 11 groups, not GitHub PR numbers. G01 through G07 and the G08
report are accepted. G08a is the current repair candidate after the first G09
attempt activated the documented reopening rule; G09–G11 remain planned.

Groups inherit the item graph. The prerequisite column lists all direct
cross-group edges, including redundant ancestry edges, so every item dependency
can be traced. Group reach counts use unique downstream groups, not item counts;
all group weights are equal initially. Use the same ready/reach/ID rule as for
items. The table is its initial serial order, not an extra dependency chain.

| Group | Item(s) | PR deliverable | Prerequisite groups | Direct dependent groups | Reach |
| --- | --- | --- | --- | --- | ---: |
| G00 | — | Add the repository pull request template | None | G01 | 11 |
| G01 | 01 | Freeze range and publish this closure plan | G00 | G02, G03, G04, G06 | 10 |
| G02 | 02 | Authenticated evidence inventory | G01 | G05 | 6 |
| G03 | 03 | Migration and provider-map reconciliation | G01 | G05, G10 | 6 |
| G04 | 04 | Aggregate claims and exact selector matrix | G01 | G05, G10 | 6 |
| G05 | 05 | Per-commit evidence/gap matrix | G02, G03, G04 | G07, G10 | 5 |
| G06 | 06 | Reproducible environment and binary inventory | G01 | G07 | 5 |
| G07 | 07 | Classified blockers and ordered repair queue | G05, G06 | G08, G09 | 4 |
| G08 | 08 | Closure defect disposition or individual repairs | G07 | G09 | 3 |
| G09 | 09 | Complete exact-own-tree replay receipts | G07, G08 | G10 | 2 |
| G10 | 10, 11, 12 | Aggregate qualification and completeness audit | G03, G04, G05, G09 | G11 | 1 |
| G11 | 13, 14, 15, 16 | Ratify Stage 11 delivery and verify acceptance | G10 | None: terminal acceptance | 0 |

### Planned Branches and Reviewable Diffs

Put small, portable reports and manifests under `docs/stage11/` as each group
is executed. Keep bulky/raw logs, binaries, machine-specific configuration,
and recovery payloads in the durable evidence directory described below.
Committed reports must identify those artifacts by hash, provenance, locator,
and recovery/verification instructions; a developer-local path alone is not a
portable proof. Do not commit credentials, sensitive environment contents, or
large generated artifacts. Link each completed report from a future
`docs/stage11/README.md` progress ledger.

| Group | Planned branch | Minimum substantive diff / merge boundary |
| --- | --- | --- |
| G00 | `dkubb/docs/add-pr-template` | Accepted as PR 26 / merge `676444b`; add visible Summary, Description, and Verification sections with optional Dependencies and manual-only Acceptance blocks. |
| G01 | `dkubb/docs/stage11-range` | Existing PLAN.md/closure-plan edits plus `01-range.md`, `range.tsv`, and `baseline.json`; classify the full historical envelope and record branch/run baselines separately. |
| G02 | `dkubb/docs/stage11-evidence-inventory` | `02-evidence.md` and `evidence-index.tsv`; authenticate located artifacts and explicitly list missing/rejected receipts. |
| G03 | `dkubb/docs/stage11-migration-audit` | `03-migration.md`, `migration-audit.tsv`, and `provider-map.tsv`; reconcile every legacy row and both mapping classes, with exact discrepancies if found. |
| G04 | `dkubb/docs/stage11-claim-matrix` | `04-claims.md`, `claim-matrix.tsv`, and `selectors.json`; bind every aggregate claim and selection gap to its source/witness. |
| G05 | `dkubb/docs/stage11-evidence-gaps` | `05-gaps.md` and `commit-evidence.tsv`; classify every required cell, without claiming missing or blocked cells passed. |
| G06 | `dkubb/docs/stage11-environments` | `06-environments.md` and `environments.json`; report the range-derived build/runtime capabilities, verified availability, and unavailable pins. |
| G07 | `dkubb/docs/stage11-blockers` | `07-blockers.md` and `blockers.tsv`; join replay/environment gaps and name exact conditional repair dependencies and decisions. |
| G08 | `dkubb/docs/stage11-repair-disposition` or `dkubb/fix/stage11-<owner>-<defect>` | If no repair is needed, publish a substantive audited disposition and `repairs.tsv`. Otherwise one owning repair plus its necessary tests per PR, updating the repair manifest after each accepted prefix. |
| G09 | `dkubb/docs/stage11-commit-evidence` | `09-commit-evidence.md`, completed matrix, and authenticated replay manifest. Never cherry-pick historical source merely to publish its evidence. |
| G10 | `dkubb/docs/stage11-aggregate-evidence` | `10-aggregate.md`, `11-full-gate.md`, `12-completeness.md`, selector/accounting manifests and hashes; qualify one frozen code tree and publish the independent completeness result. Stage 11 stays In progress. |
| G11 | `dkubb/docs/stage11-delivered` | Reconcile PLAN.md, closure plan, migration ledger and progress ledger with the audited delivery claim. Qualify/review this documentation candidate, pass hosted CI and merge; then write the external accepted-main receipt. |

Item descriptions below define the detailed output content and acceptance
criteria; the tables above define where those outputs land. These are real
documentation/audit PRs, not empty marker commits. A report can truthfully say
that evidence is missing while the report itself passes review and CI.

### PR Completion Versus Claim Completion

Use separate progress fields for `group`, `item`, `report_status`,
`claim_status`, `pr`, `head`, `merge`, `evidence_manifest`, and `blocked_by`.
Merging a correct inventory, environment report, or blocker list does not mean
all inventoried claims are satisfied. Items 01–07 finish when their defined
discovery/classification outputs are complete and independently reviewed;
identified defects feed G08 and missing receipts feed G09. No missing entry may
be concealed to make an audit report appear complete. A truthful known blocker
can be published; an unexplained omission cannot.

G08 is complete only after every activated in-scope repair has merged and been
verified, or a reviewed no-repair disposition is accepted. A required policy
decision can remain a published blocker, but it prevents completion of the
dependent claim and group. G09 requires accepted evidence for all required
cells; merging a partial evidence report is incremental progress, not completion.
G10 requires all three original milestones 10, 11 and 12 to pass. G11 is complete
only after milestone 16, not when a PR is opened or its Delivered text is drafted.

If G08 needs multiple repairs, materialize `G08a`, `G08b`, etc. with exact owner,
prerequisite PRs and affected claim IDs before implementation. Resolve one
independently green repair at a time; source and inseparable regression tests
stay together. Recompute downstream reach after adding edges. If G09's evidence
diff is too large, split it by coherent historical commit/owner subsets with
explicit coverage of the parent matrix. Do not batch unrelated code repairs
with replay reports. The nominal 11 Stage 11 groups, plus accepted G00, are not
a promised exact PR count.

### Why the Last Two Groups Combine Items

- **G10 combines 10–12:** aggregate modes, the normal full gate, and the
  independent completeness audit certify one frozen code candidate. Complete
  and record these milestones one at a time, then publish their evidence in one
  PR. Three report merges would add gate/review churn without adding independent
  behavior. A failing milestone stops G10; earlier accepted receipts remain
  useful only for the identities they actually verified.
- **G11 combines 13–16:** drafting closure, qualifying its candidate, merging it,
  and verifying the resulting main are successive phases of one PR. A merge
  action or a post-merge receipt is not a separate implementation change. Write
  the final `ACCEPTED.md` outside the candidate after merge and link it from the
  PR completion record when publishing the result. Do not create another PR
  merely to record its own merge SHA, which would repeat the same problem.

### Per-PR Gates and Immutable Evidence Boundaries

Every group has its own normal qualification and independent diff review before
merge; G10's completeness audit and G11's final acceptance are additional scope,
not permission to skip review of G01–G09. Follow the repository's actual gates
and exact-head hosted CI for documentation PRs too. Record default RTI first,
fmt/Clippy, isolated coverage/mutation dispositions, and the full gate on a clean
committed candidate. A documentation-only `empty_selection` is legitimate
reporting, not Rust acceptance. Any source/config/toolchain change triggers the
affected Rust gates and invalidates affected downstream evidence as specified
below. Never fabricate passing empty selections or weaken CI to land a report.

Keep three identities distinct:

1. **Historical envelope:** item 01's fixed original range; report merges do
   not move its endpoint. Append authorized new Rust-affecting repair atoms to
   a separate continuation manifest, retaining their own parents and gates.
2. **Qualified subject:** the exact code commit/tree, verifier binary and tools
   to which historical or aggregate receipts apply. G10 freezes this identity
   after the necessary code repairs and G09 results are accepted.
3. **Report publication:** the later commit that adds those receipts or changes
   delivery prose. It runs its own normal gates. A docs-only merge changes the
   Git tree; prove unchanged relevant code/config/tools to justify reuse, and
   leave reused results labelled with their original exact identities.

For G10, run 10–12 on the frozen subject, capture the artifacts externally,
then commit their portable summaries. Qualify and independently review this
report candidate, verifying unchanged relevant code/config/tools; this review
must also confirm that summaries faithfully represent the original audit.
Do not claim the newly added summaries existed in the tree that was tested.
The candidate's own gate/review/hosted outcomes live in external/PR receipts;
do not endlessly amend a report to insert its own new commit hash. G11 applies
the same identity separation and must not silently borrow stale evidence.

Start the next branch from the verified merged main of the previous completed
group. This incorporates normal serial report merges without continuously
rebasing historical audit targets. Within a PR, use one fixed base and at most
one final refresh; if an unexpected base or code change invalidates evidence,
requalify the affected claims before merging. Failed branches remain unmerged
while independent ready work may proceed; a dependent PR never consumes an
unaccepted mutable branch merely to keep the sequence moving.

## Item Outputs and Exit Criteria

### 01 — Fixed Identity and Range Manifest

Revalidate local/remote main and dirtiness before creating an isolated audit
workspace. Record the accepted base, source/tree identities, ordered commits,
parents, changed paths, and each entry's mechanism/migration/support/hardening/
documentation/merge classification. Resolve all seven mechanism anchors and
46 ledger bindings. Include Rust-affecting fixtures, build/configuration and
toolchain changes, not just `src/**/*.rs`. Explain exclusions individually.
Output `range.tsv` and `baseline.json`. Exit: no unclassified retained entry,
no assumed equivalence between rewritten commits, and one fixed comparison
base. Never rewrite already-merged history to manufacture passing evidence.

### 02 — Evidence Recovery

Use archive indexes and the execution record to locate logs, manifests,
reviews, hosted runs, and stable postflights. Verify hashes and exact identities
before reuse. Keep failed attempts, CLI errors such as the rejected
`--mutation` spelling, stale-tree results, and interrupted runs visibly rejected.
Output `evidence-index.tsv`, including inaccessible artifacts and why they are
not credited. A new build with a new binary hash does not inherit an old run's
binary identity. Exit: every located report is classified, not necessarily PASS.

### 03 — Preservation and Reachability Reconciliation

Check every frozen row against the exact owner-qualified current unit/property
inventory, preserving legacy leaves rather than merely matching totals. Track
the 66 public and 101 dependent private mapping observations separately and
identify their original source evidence. Account for 46 historical bindings
and current equivalent behavior, including `ceab82d`'s separately outstanding
mechanism evidence. For private functions, map the eligible production-active
same-module public providers and both contract classes where applicable.
Output `migration-audit.tsv` and `provider-map.tsv`. Exit: no unexplained lost
mapping/leaf, no direct-private or test-only-public shortcut, and every unknown
mapping explicitly blocks the relevant claim instead of being counted preserved.

### 04 — Aggregate Claims and Selectors

Produce `claim-matrix.tsv` and `selectors.json`: each claim names its source
owner, regression witnesses, exact selectors, modes, expected contract classes,
and dependent claims. Cover these already-required surfaces:

- namespace projection for free, inherent, trait, and generic/nested owners;
- exact case-sensitive leaves; equal/ancestor collision refusal before runners,
  including unselected collisions under direct selection;
- V11 owner identity and V1–V10 legacy projection, ordering and deduplication;
- public/private owner credit and provider reachability for default, coverage,
  and mutation, without broad private-contract exemptions;
- disjoint candidate attribution, complete counts/candidate equality, global
  captured-span proof, target proof, and execution's reuse of proven inputs;
- line-union limits, duplicate/reordered/overlapping spans, bounded input writes,
  artifact ownership and cleanup, cancellation, and retained refusal evidence;
- the real cargo-mutants struct-field leak/exclusion and same-line non-function
  equality refusal, plus explicit zero-candidate non-applicability.

Map these to the source discovery/model/contracts, evidence, mutation adapter,
process, repository-path, and pipeline owners; do not infer private reachability
from a similarly named public function. An aggregate parent-range selector can
miss intermediate edits or removed functions. Compare its selected set with the
claim matrix; add explicit current-function selections or historical own-tree
receipts for those gaps. Do not silently widen to every function in the project.
Exit: every Stage 11 acceptance bullet and retained mechanism has a planned
witness, or a concrete missing-witness blocker for 07.

### 05 — Exact Evidence Matrix

Join 01–04 by commit, tree, function/claim, selector and mode. Each required cell
is `accepted`, `missing`, `rejected`, or `blocked`, with the supporting receipt
or exact reason. Separate per-commit, migration, aggregate, full-gate, independent
review, and hosted-CI claims. A migration binding or green CI alone cannot fill
an isolated-mode cell. Documentation-only empty selection is not Rust coverage.
Output `commit-evidence.tsv` and the smallest replay list. Exit: every retained
Rust-affecting atom has an explicit disposition for all required gates; no
unaccounted commit and no automatic all-history rerun when valid receipts exist.

### 06 — Environment and Binary Qualification

Record the actual build and execution identities. Current pins are Rust/Cargo
1.98.1, nextest 0.9.122, llvm-cov 0.8.7, mutants 27.1.0, and coverage toolchain
nightly-2026-09-03; exact normalized identities are specified in README.md.
Historical own-tree runs must use that tree's compatible pins, not force the
current pins onto older commits. Derive the environment/capability inventory
from 01's range and its distinct toolchain contracts; 06 does not wait for 05's
minimal replay list. Distinguish verifier build tree/toolchain from the
repository-under-test tree/toolchain. Identify recoverable binaries and qualify
build recipes; where a binary must be rebuilt, hash it and record its executable
path and capabilities before accepting a run that uses it. Output
`environments.json`. Exit: every inventoried environment has a verified
availability/build disposition or a precise installation/compatibility blocker.
Item 07 matches the actual replay list to these environments. Missing toolchains
are not permission to change historical source or weaken preflight.

### 07 — Blocker Disposition and Conditional Work

Join 05's replay cells to 06's environment capabilities; a cell without a
compatible environment is blocked, not silently omitted. Output `blockers.tsv`
with exact owner, failed identity/claim, reproducible
command, cause, required artifact or decision, and blocked item IDs. Separate
missing logs, incompatible pins, genuinely failing code, coverage holes,
surviving mutants, malformed evidence, and absent eligible private providers.
Prioritize activated repairs with the same descendant rule after adding their
explicit edges to this graph. No observed defect is asserted merely because it
is anticipated here. Exit: every gap is replayable, repairable within scope, or
explicitly blocked awaiting a direct owner decision.

### 08 — Conditional Repair and Accepted Prefixes

If 07 finds no code defect, record that disposition without inventing a commit.
Otherwise repair the smallest owning atom on an isolated branch, preserve
baseline behavior and independent tests, and follow the gate order below.
Publish independently green prefixes when authorized; rebase/regate dependent
new work after prerequisite merges. Do not amend historical main commits.
Output `repairs.tsv`, linking rejected and replacement identities and invalidated
evidence. A current fix cannot retroactively make a failing historical own-tree
run pass. If the documented historical acceptance is impossible, stop that
claim for a direct policy decision; do not silently substitute current-tree
coverage. Exit: no unresolved in-scope repair, or explicit blocked status.

### 09 — Missing Commit Replays

Reuse only validated exact receipts; execute the remaining cells on each
commit's own clean tree. Record default RTI before expensive full tests, then
fmt/Clippy, isolated coverage, isolated mutation (`--mutate`), and `just ci`.
Where a gate is unavailable on a historical tree, record the actual historical
gate contract; any substitution must be explicitly justified and approved.
Output completed `commit-evidence.tsv`. Exit: all required cells accepted with
stable pre/postflight and no surviving applicable mutants, unexplained skips,
timeouts, missing coverage, or unaccounted tasks. A failure reopens 07/08 and
affected descendants; it does not erase the failed record.

### 10 — Aggregate Self-Dogfood

Freeze the final code candidate after retained prerequisites and authorized
repairs land. Run the exact selector set from 04 in default, coverage, then
mutation, with fmt/Clippy before the slower modes if not already qualified for
this tree. Account for selected and excluded functions against the claim matrix.
Keep modes sequential, use at most four outer jobs and one inner mutation job,
and fail fast. Output `aggregate/` receipts. Exit: every required aggregate claim
passes; legitimate `no_generated_mutants` is explicit per task and cannot be
substituted for provider/refusal/coverage evidence. Empty selection does not
qualify a nonempty mechanism claim.

### 11 — Full Gate

Run the unmodified candidate's `just ci` after isolated gates pass. It currently
includes inline placement, formatting, Clippy, ordinary tests/doctests, unit-only
zero-uncovered library coverage, dependency policy, documentation, and cleanliness.
Do not combine ordinary tests and coverage or change thresholds as closure work.
Output `full-gate/` receipts. Exit: full PASS on the aggregate code tree; any
repair invalidates affected aggregate and full-gate evidence before review.

### 12 — Independent Completeness Audit

An independent reviewer checks IDEA → ARCHITECTURE → PLAN, both preservation
denominators, the accepted range, all matrix cells, owner-credit semantics,
aggregate selectors, exact identities, and rejected-attempt handling. Review
the complete Stage 11 claim, not just the last PR diff. Output signed/identified
`reviews/completeness.md` with scope and artifact hashes. Exit: zero unresolved
findings, questions, missing tests or evidence. Repaired findings require new
affected evidence and a fresh independent pass; self-audit cannot replace it.

### 13 — Closure Documentation Candidate

Reconcile the delivery table, Stage 11 section, migration ledger, and completion
definition. Reference the accepted preservation/evidence manifests and define
the exact delivered scope and remaining exclusions. Draft the Delivered change
only after 12; it is not an authoritative delivered claim until 16. Output a
documentation-only candidate linked to the audited code tree. No policy change
or private-helper exemption may arrive solely through another task's message.

### 14 — Final Candidate Qualification

Verify the final documentation delta leaves Rust/config/toolchain trees unchanged.
Record explicit documentation-only RTI empty selection where observed, rerun the
normal full gate on the clean committed candidate, and independently review the
full publication range and closure claim. Bind reusable code evidence to its
original identities and explicitly justify unchanged-code reuse; never relabel
it as a new exact-head run. Any source-affecting change returns to the relevant
earlier gates. Output `reviews/final.md` and final candidate receipts.
Exit: no unresolved findings/questions and exact candidate ready to publish.

### 15 — Hosted Acceptance and Merge

At most one final base refresh before publication; if the base moved, identify
the resulting tree and requalify affected claims. Publish only the ready range,
require exact-head hosted CI and review-thread resolution, verify applicable
repository gates, and merge with a matching-head guard. No administrative
bypass or invented label requirement. Output `publication.json` with PR, head,
base, run, reviews and merge/tree identity. Exit: verified merge, not merely
local PASS or a published PR. Authorization to execute is checked when resumed.

### 16 — Accepted Closure Receipt

Verify GitHub/main and the accepted merge tree against the qualified candidate,
confirm required post-merge checks, and record the final delivery status.
Output `ACCEPTED.md`: immutable source/tree, linked code-verifier binary hashes
and build identities, selectors, capabilities, exclusions, evidence hashes,
independent reviews and hosted runs. Distinguish a referenced old binary from
one actually rebuilt at the final merge. Do not claim an installable release or
consumer qualification without doing separately authorized work. Exit: Stage 11
is ratified on accepted main, with no unresolved closure obligation.

## Evidence Persistence and Invalidation

At execution start create a durable, uniquely named evidence directory outside
disposable worktrees, for example
`/Users/dkubb/workspace/dkubb/rti-stage11-closure-evidence-<run-id>/`.
Keep all item outputs above there; reference its manifest and hashes from the
repository's closure documentation. No evidence directory is created merely by
writing this plan. Do not rely on chat history, a deleted `target/` directory,
or an undocumented binary on PATH as the only receipt.

Each run receipt includes repository identity, base/parent, commit and tree,
verifier source/tree/binary hash, tool identities, host/target and relevant
configuration, exact command and selector, expected/observed task counts,
run ID, outcome, log/manifest hashes, mutation outcome accounting, and clean
pre/postflight. Each review names reviewer identity, reviewed range, evidence
inputs, verdict and unresolved findings. Protect original artifacts from edits.

Missing evidence blocks only the claims that require it. Byte-identical code
reuse requires an explicit equivalence argument; equal subjects, branch names,
or a passing newer tree are insufficient. Preserve one fixed audited base;
record subsequent accepted repair heads and their effect on dependent receipts.
Do not continuously restart work because another task's mutable checkout moved.

## Known and Anticipated Downstream Work

These are dependents or boundaries, **not additional Stage 11 closure gates**.
They do not contribute to reach counts until directly authorized as real tasks.

| Dependent or boundary | Requires from this plan | Other prerequisite / disposition |
| --- | --- | --- |
| Stage 11 Delivered declaration | 12, 14, 15, 16 | Included above; final authority is accepted main, not draft prose. |
| Existing Stages 12–14 consumers of owner identity | 03, 04, 10, 12 | Regression preservation is in scope; already delivered code is not an outstanding merge. |
| Future Symbiote, Lean Mutate, or Outerface adoption | Immutable capability/evidence receipt from 16 if Stage 11 closure is required | Pin an exact consumer source/tree and qualify its own contracts/toolchain separately. Historical consumer runs prove only their recorded versions; no mutable-lane wait or implied automatic unblock. |
| Installable binary, packaging or release | Qualified source/build identities from 06 and 16 | Separate direct authorization, artifact retention/distribution and platform/release gates. No such work is started here. |
| Absent contracts or empty private-provider scopes outside the migration promise | Exact structural/reachability evidence from 03/07, when encountered | Separate hardening debt under PLAN.md's completion definition. Distinguish an in-scope lost mapping from genuinely absent preexisting contracts; never mark a required failed gate passed to defer it. |
| Private-helper non-applicability policy proposal | Direct owner decision plus IDEA/ARCHITECTURE reconciliation | Not adopted. A relayed message is not authority, and zero generated mutants is a different existing disposition. |
| MC/DC, per-monomorphization coverage, custom mutants, automatic test repair, stress/integration/cross-language work | A new idea-level decision | Remain deferred under PLAN.md; none is a hidden prerequisite for Stage 11. |

## Completion and Honest Blocking

Planning is complete when the graph and reverse edges agree, the order follows
the priority rule, every known acceptance obligation has an owner/output, and
unknowns have a discovery or decision item. Execution is complete only at 16.
Record newly discovered dependencies before undertaking them; state whether
each is confirmed by evidence or merely anticipated. Never assert that all
possible defects, external consumers, or future dependencies are already known.

If a required historical receipt cannot be recovered or reproduced, an accepted
contract cannot be reached under the specified rules, a prerequisite toolchain
cannot be obtained, or a needed change expands policy/scope, record the exact
blocked claim and ask the owner for the missing artifact or direct decision.
Continue independent ready work, but do not declare Stage 11 delivered by
weakening a gate, silently excluding a commit, or treating cleanup as acceptance.

## Planning Validation

The 2026-09-03 planning passes covered independent obligation discovery,
mechanical graph validation, independent full-plan review, and an independent
self-containment/steady-state review. The latter found one marginal dependency
ambiguity: environment inventory 06 must derive from range 01, rather than
implicitly require replay-list output 05. Item 07 now explicitly joins those
two outputs. This preserves the declared graph and independent ready work.

Mechanical checks verified all 16 IDs, known prerequisites, reciprocal direct
dependent links, unique descendant counts, absence of cycles, and the printed
ready-node priority ordering. Documentation lint and whitespace checks pass.
The subsequent PR-group refinement passed obligation-to-diff review, mechanical
contraction checks, independent graph/evidence review, and independent
self-containment review. All 16 items map exactly once to 11 groups; every
cross-group dependency and reverse edge, group reach count, and priority order
was verified. Both independent PR-sequence reviews returned zero findings or
questions. The reviews covered report-versus-claim completion and separate
tested-subject/publication identities, not just table formatting.
These checks qualify the plan, not Stage 11 execution. No tests, mutation runs,
closure receipts, issue-tracker tasks, releases, or active goals were created
as a side effect of this documentation-only planning update.

Execution subsequently discovered that the PR workflow could not load a local
template. The direct owner authorized copying the sibling pattern. Independent
review required RTI's established visible Verification section and narrowed
Acceptance to named human checks CI cannot automate. G00 passed exact-tree
local gates, independent final review, exact-head hosted CI, merge verification,
and post-merge main CI before G01 took its one final base refresh. G00 has one
direct dependent, G01, and therefore 11 distinct downstream groups; the original
16-item acceptance DAG and its reach counts are unchanged.
