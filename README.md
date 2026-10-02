# Rust Test Isolator

Rust Test Isolator maps selected Git changes to the Rust functions they affect,
finds those functions' conventionally scoped unit and property tests, and runs
the smallest isolated verification tasks that preserve the selected mode's
claim.

It is a focused change verifier, not a replacement for a repository's full
test, coverage, mutation, integration, or simulation gates.

## Install

The compatibility contract is intentionally exact. Install the pinned stable
and branch-coverage toolchains, the supported Cargo tools, and then the binary
from this checkout:

```console
rustup toolchain install 1.98.1
rustup toolchain install nightly-2026-09-03 --component llvm-tools-preview
cargo +1.98.1 install --locked --version 0.9.122 cargo-nextest
cargo +1.98.1 install --locked --version 0.8.7 cargo-llvm-cov
cargo +1.98.1 install --locked --version 27.1.0 cargo-mutants
cargo +1.98.1 install --locked --path .
```

Preflight retains each tool's complete normalized first-line identity. The
planners compare those identities with the exact Stage 0 compatibility pins:

| Boundary | Required compatibility |
| --- | --- |
| every plan | `cargo 1.98.1 (797e8a9bc 2026-08-05)`, `rustc 1.98.1 (48a229cea 2026-09-01)`, and `cargo-nextest 0.9.122 (14513ce84 2026-01-14)` identities |
| coverage plan | normalized `cargo-llvm-cov 0.8.7`, `cargo 1.100.0-nightly (b2e9d5f9d 2026-09-02)`, and `rustc 1.100.0-nightly (2e2b193f8 2026-09-02)` identities |
| mutation plan | normalized `cargo-mutants 27.1.0` identity |
| coverage report parser | `llvm.coverage.json.export` schema version `3.1.0` |

The comparison includes normalized build metadata, so another build with the
same semantic version refuses. It does not compare irrelevant trailing lines or
whitespace from `--version` output.

## Use

Run the command from a Git checkout containing one Rust package or a Cargo
workspace:

```console
# Screen the current change with unit and property tests, stopping on failure.
rust-test-isolator HEAD --jobs 4 --fail-fast
```

For repository changes, follow the [development protocol](#development).
The following examples select different scopes; they are alternatives, not
successive acceptance steps for each commit:

```console

# Verify the current commit against its first parent with isolated coverage.
rust-test-isolator --coverage HEAD^1..HEAD

# Verify one exact current function without inventing a Git change.
rust-test-isolator --coverage --function evidence::render

# Verify the function only when it also belongs to the selected change.
rust-test-isolator --coverage --function evidence::render -- HEAD^1..HEAD

# Verify every active production function and account for exclusions.
rust-test-isolator --all-functions

# Verify the aggregate change from main through the current HEAD with mutation.
rust-test-isolator --mutate main..

# Resolve once, then run Coverage before Mutation over the same change.
rust-test-isolator --coverage --mutate HEAD^1..HEAD

# Select the committed endpoint as additions under ordinary discovery rules.
empty_tree=$(git mktree </dev/null)
rust-test-isolator --coverage "$empty_tree..HEAD"

# Run serially and cancel remaining work after the first decisive failure.
rust-test-isolator --jobs 1 --fail-fast HEAD

# Include deterministic skipped-construct diagnostics on standard error.
rust-test-isolator --verbose HEAD
```

With no positional selector, `--function`, or `--all-functions`, the CLI uses
`HEAD` in every workflow, including `--coverage --mutate`. An explicit
function-only or all-functions selection does not acquire an implicit range.
The selector accepts only `HEAD`, `<start>..<end>`, or `<start>..`. An omitted
end means `HEAD`; an explicit end must resolve to the current `HEAD`; and the
start must be a strict ancestor commit or Git's exact canonical empty-tree
object ID. At a root commit, use `HEAD`; `HEAD^1..HEAD` correctly refuses
because `HEAD^1` does not exist.

`--function` is repeatable. A short query is one exact owner-qualified current
function such as `evidence::render`; a fully qualified query is
`<package>/<kind>:<target>/<function>`, where `kind` is `lib` or `bin`.
The command accepts at most 256 function queries, at most 4,096 UTF-8 bytes per
query, and at most 65,536 UTF-8 bytes across all queries.
Missing, inactive, unsupported, or ambiguous queries refuse before planning.
Function-only selection targets the exact current functions. Combining queries
with a selector computes the intersection; valid queries outside the change are
recorded as `outside-change`, and an empty intersection succeeds explicitly
without running a verification task. `--` only separates options from the
optional positional selector and does not change selection semantics.

`--all-functions` cannot be combined with a selector or function query. It
uses the same canonical current-function catalog as exact queries, selects
every active supported function in every production workspace member, and
records cfg-inactive definitions as explicit exclusions. Unsupported identities,
undecidable cfg activity, duplicate active identities, malformed Cargo
metadata, missing contracts, and unusable private-provider
sets fail closed rather than shrinking the denominator.

`HEAD` means the current change:

- with pending tracked or non-ignored untracked changes, it compares the
  current checkout snapshot with `HEAD`;
- at a clean non-root `HEAD`, it compares `HEAD^1` with `HEAD`; and
- at a clean root commit, it compares Git's empty tree with `HEAD`.

For an explicit range, pending checkout changes do not widen the selected
target set, but verification still executes the current checkout bytes. A
dirty index, tracked worktree, or untracked and ignored paths are not
preflight errors. The command never cleans, stashes, resets, or checks out
another tree. An empty-tree range remains a supported change-selection sweep,
but it does not replace `--all-functions` for exhaustive qualification: range
discovery selects additions under ordinary discovery rules, while exhaustive
selection also records the current inventory and its exclusions. Inactive and
unsupported constructs still follow the skip rules, and missing private
providers can refuse range planning, including binary `main`. An empty-tree
sweep does not independently reconcile every source definition or certify
exhaustive closure.

## Verification Claims

Tests must follow the repository convention the tool can prove:

- unit tests live below `mod tests`;
- property tests live below `mod proptests`; and
- a free function uses `tests::<function>::<test-name>`, an inherent function
  uses `tests::<type-path>::<function>::<test-name>`, and a trait function uses
  `tests::<type-path>::<trait-base>::<function>::<carrier-paths>::<test-name>`;
  property tests mirror the same structure below `proptests`.

When the trait base's final component matches the function, they share one
module. Each top-level nominal argument's carrier path follows the function;
nested arguments remain only in exact structured identity. For example,
`<From<process::Error> for Error>::from` maps to
`tests::error::from::process::error::<test-name>`. Type, trait-base, and carrier
path components use snake-case Rust module spelling and retain their `::`
boundaries. Function names remain exact and case-sensitive. A contract has
exactly one test-name leaf. Discovery refuses before runner inventory if
distinct source functions project to equal namespaces or one namespace is a
structural ancestor of another, including when a direct function query
selected only one member of the collision.

Public functions use their own contract modules. Private functions are reached
only through public contracts in the same source module; the tool does not
invent a direct private-test surface.

Syntactically valid unsupported, inactive, and other non-targeting Rust
constructs are skipped silently by default. `--verbose` reports those skip
diagnostics without turning the constructs into targets or failures.

### Test

The default mode creates one task per changed function and runs the exact union
of its unit and property contract tests. Every filter names the retained
package, nextest binary ID, and fully qualified test name, so a duplicate name
in another binary cannot enter the run. The run then requests pinned
`libtest-json-plus` format `0.1`; every intended test lifecycle and every
intended suite summary must be complete and mutually consistent before the
task can pass. A missing, malformed, truncated, skipped, unexpected, or
exit-inconsistent result fails closed. Success therefore proves that every
selected test passed. It does not prove dynamic reachability of a private
function, coverage, mutation sensitivity, or behavior across several
components.

### Coverage

`--coverage` creates a separate task for each applicable unit or property
contract class of every changed function. Unit contracts always apply; an
ordinary public function requires properties for any receiver or runtime
parameter, including references. Without those inputs, authored properties still run, while absent
ones are not invented. Private targets use the applicable public classes in
their module; binary `main` always requires both process contract classes.

Each task owns a disjoint Cargo target directory, raw profile, and report;
profiles are never merged across targets or test classes. All Cargo
children in one invocation share one invocation-owned lockfile, so isolation
cannot split dependency resolution.

Each class must have zero uncovered target functions, lines, regions, and
branch sides. Verdicts and reports use absolute located uncovered items, never
percentages. Coverage is a source-level union over the monomorphizations that
the selected tests exercised; it does not claim that every monomorphization
was covered independently.

### Mutation

`--mutate` attributes cargo-mutants candidates to each changed function,
round-trips one exact target-specific mutant set, and runs separate tasks for
each applicable unit or property class against that same sealed set. Each class has its own exact test
filter, artifact root, and evidence; neither class may borrow an observation
from the other. Public targets use their own contract modules, while private
targets use same-module public contracts.

Each class must account for every planned mutant with zero surviving and zero
unaccounted mutants. Timed-out mutants fail. Unviable mutants are non-gating
but always reported. Mutation success makes no coverage claim and does not show
that a wider test suite would observe every interaction. The public `--jobs`
limit bounds outer mutation tasks; every cargo-mutants execution also receives
an explicit inner `--jobs 1` limit and an explicit 120-second test timeout.

When the complete pinned cargo-mutants listing and exact target attribution
prove that a selected function generated no candidate, its unit and optional
property tasks report `not_applicable` with reason `no_generated_mutants` and
start no mutation execution child. This is distinct from `empty_selection` and
from mutation success. An all-non-applicable mutation run exits zero when its
repository inputs remain stable; a mix of passed and non-applicable tasks has
aggregate verdict `passed`.

### Coverage then Mutation

`--coverage --mutate` resolves the selection and records the repository and
tool inputs once. RTI runs the complete Coverage phase first. It starts no
Mutation listing or task child unless Coverage passes and the recorded inputs
remain stable at the phase boundary. Interruption or input drift also stops
Mutation. Both phases share one invocation-owned artifact root and one final
process exit status.

A successful combined run prints one concise human summary to standard error.
Failure output retains the phase and task diagnostics and explicitly records
why Mutation was skipped: `coverage_failed`, `interrupted`, or `input_drift`.
Empty selections and proven Mutation non-applicability retain their distinct
meanings and can complete the workflow successfully.

## Output, Interruption, and Exit Status

After command-line parsing succeeds, standard output is reserved for JSONL.
Human progress, summaries, skipped-construct diagnostics, and refusal details
go to standard error.

Standalone workflows emit JSONL schema version `13`. A combined planned run
emits the existing V13 Coverage and Mutation phase documents, followed by one
V14 `workflow_summary` with ordered phase status, phase-tagged terminal tasks,
the workflow verdict, and cleanup state. When Mutation is skipped, its phase
entry names the reason and has no fabricated Mutation run or task outcomes.
A combined refusal before planning emits one V14 `invocation_failure` with
`workflow: coverage-mutation` rather than a standalone mode.
If Mutation setup refuses after Coverage passed, the document retains the V13
Coverage phase, adds the source-authored Mutation refusal when available, and
ends with a failed V14 workflow summary; no Mutation task is fabricated.
The schema number,
event names, field meanings, and exit-status table are compatibility surface.
Consumers must inspect `schema_version` and reject versions they do not
implement. Standalone V13 planned reports contain `task_observation` events
followed by `run_summary`; a source-proven refusal before planning emits one
`invocation_failure` event.

Every planned V13 event retains V5's `cargo_execution_inputs`: independent
non-secret fingerprints for the complete captured Cargo configuration graph,
selected workspace lock state and bytes, and inherited child environment after
the mandatory scrub policy. Those identities contribute to `run_id`. Raw
configuration, lock, and environment values are not published.

Once a plan exists, every planned task receives one terminal state and the
invocation emits one current-schema task event per task in canonical order,
followed by one canonical `run_summary`. A setup refusal that has no child
observation uses `refused`; it does not fabricate empty output. A later report-
collection refusal preserves the exact task outcomes already collected.

Every V13 planned-task failure states what was checked and found, embeds its
structured function identity and exact contract classes, retains the relevant
exact tool table, and gives the next useful corrective action. If a child
reached the process boundary, `command` retains its program and argument
boundaries with state `attempted`; a refusal before that boundary records state
`not-observed` instead of fabricating a command. The structured target includes
the canonical function `name` and a closed `owner` object: free, inherent with
`type_path`, or trait with `trait_path` and `type_path`. A V11 trait path
retains every supported generic type-path argument.
Nextest list observations remain attached through inventory parsing and exact
selection comparison. Cargo-mutants execution observations likewise remain
attached through outcome parsing and total accounting, so either post-child
refusal is an observed failed task rather than an observation-free refusal.
Completed Git children also remain attached through command, snapshot,
resolution, normalization, and source-read projection; a source path is absent
only after a successful exact-path tree listing proves absence. Completed
cargo-mutants initial, global, and target listings retain their exact bounded
artifact through exit, parse, and selection-projection refusals.

Every planned V13 event also carries one normalized `selection` object. Its
closed kind is `all-functions`, `change`, `functions`, or `changed-functions`.
An all-functions selection contains separate `functions` and `exclusions`
arrays with structured identities, dispositions, and exact exclusion reasons;
it never fabricates caller queries. A Git selector
retains its original spelling and normalized meaning, while every distinct
function query retains its exact active current target and final `selected` or
`outside-change` disposition. Query spelling does not change `run_id` after it
resolves to the same structured target and disposition.

The V13 summary retains V4's execution, postflight, cleanup, and termination
independently. Execution or report collection can be refused while postflight
still records stable or refused inputs; cleanup can be removed, retained, or
unverified without erasing either earlier result. Combined failures remain
siblings in the same terminal report. Indeterminate termination fails closed
with internal status.

An empty successful production selection emits only an explicit summary saying
that no function verification ran. A source-proven refusal before a plan exists
emits one schema-V13 `invocation_failure` instead: it has no fabricated run ID,
task, outcome, or verdict. It names the exact pre-plan stage; when a child
completed before a later refusal, it also retains the exact request and bounded
child result. Metadata, workspace, compiler, exact-tool, and inventory
projections all preserve that completed evidence. Current-directory and
invocation-root creation failures emit the same taskless document with an empty
retained-artifact set because no root existed. Its `selection` object preserves
the bounded raw target request without claiming resolution. Its non-empty
shapes use `all-functions`, `change`, `functions`, or `changed-functions`;
the taskless-only `missing` kind records an invalid
embedding request with neither operand. Command-line parsing rejects that
shape before constructing a request and emits no partial JSONL document.

Schema V11 retains every completed child that causally contributed to a later
taskless refusal. An ordinary completed-child refusal carries a non-empty
`children` array of exact request and bounded-result pairs in issue order; a
Cargo configuration disagreement therefore keeps both the first target probe
and the conflicting probe. A source-read projection after acquisition carries
a non-empty `acquisitions` array. Each acquisition names its path and present-
or-absent state and contains a non-empty `calls` array: present source has the
successful exact-path `ls-tree` call followed by `cat-file`, while proven
absence has only the successful listing. Unobserved seams never fabricate a
call. Non-colliding V1 through V10 rendering remains byte-compatible. If two
distinct current tasks project to one legacy identity, the complete legacy
document is refused with a typed collision before any event is composed. V7
through V10 project a supported generic trait owner to its base trait path,
while V11 retains its ordered arguments in run identity, selection, task and
target identity, failure detail, and contract prefixes. V1 through V9
compatibility renderers project proven candidate absence onto the prior
`passed` task with a blank observation and explicit empty mutation evidence.
Schema V12 adds `binary-entrypoint` to the contract visibility vocabulary.
A standard root binary `main` requires both unit and property process contracts
from integration-test binaries with the same package and target name. Its
parameter-free Rust signature does not remove the property-contract requirement.
V1 through V11 refuse reports containing such targets before emitting events.

Schema V13 adds exhaustive current-function selection and exclusion evidence
without changing any V1-through-V12 compatibility rendering.

Production standalone runs emit V13; combined runs end with V14. Consumers
must reject every version they do not implement.

Every non-colliding schema-sensitive identity, task, and contract-scope set is
canonically ordered after that projection. Legacy run IDs and task arrays
therefore retain their published order even when V11 generic arguments would
sort the source targets differently. A colliding projection is never silently
deduplicated. The `selection.queries` array continues to retain caller-query
order.

During an active CLI invocation, Ctrl-C requests cooperative interruption.
Cancellation before admission starts no child. An admitted child is stopped at
most once, constructively reaped, and joined with both output drains before its
typed cancellation evidence is returned. No incomplete listing or mutation
artifact is parsed, accounted, or judged. Repeated Ctrl-C notifications are
idempotent while the invocation owns the signal subscription. `--fail-fast`
uses the same cancellation boundary between tasks but remains an ordinary
Completed terminal cause; caller interruption renders Interrupted.

Exit zero means every required task was satisfied by a pass or proven mutation
non-applicability and the recorded checkout inputs remained stable. An explicit
empty selection also exits zero without claiming function verification. Stable
nonzero classes are:

| Code | Class | Meaning |
| ---: | --- | --- |
| 2 | `usage` | invalid command-line value or combination |
| 3 | `repository` | missing repository, invalid `HEAD`, input drift, or cleanup refusal |
| 4 | `selector` | invalid, empty, or unsupported selector or function-query syntax |
| 5 | `discovery` | source read, parse, or range failure; ambiguity; or unsafe historical mapping |
| 6 | `contract` | missing or colliding test scope |
| 7 | `verification` | failing test, uncovered item, or disallowed mutant outcome |
| 8 | `tooling` | missing or unsupported tool/schema, child, or tool output |
| 70 | `internal` | violated invariant in an already validated plan |

## Artifacts, Cleanup, and Trust

Each invocation owns one unique mode-0700 temporary root outside the repository;
task outputs are descendants of that root. Descriptor-backed mutation and
configured Git process artifacts use no-follow, descriptor-relative creation,
opening, and revalidation. Their artifact files are mode 0600, and diagnostic
pathnames never authorize a reopen or read.

Before any Cargo-aware discovery or verification child runs, the command
captures the complete inherited child environment after removing variables
that could redirect repository or build outputs. It derives Cargo home from
that same capture, checks the exact Cargo build identity, and uses that Cargo
to select a workspace
inside the Git repository with `cargo locate-project --workspace`. It records
that workspace relative to the repository and captures the selected workspace's
`Cargo.lock` as present bytes or explicit absence. A present lockfile is copied
mode 0600 into the invocation root without regeneration; the following metadata
probe and every dependency-resolving child validate it with `--locked`. An
absent lockfile is generated only in that root. Metadata, inventory, tool
probes, test, coverage, and mutation
children all run from the selected workspace and share that one lockfile
through `CARGO_RESOLVER_LOCKFILE_PATH`. Every dependency-resolving command
after preparation also carries `--locked`, directly or as its driver-specific
Cargo argument. Inventory and every verification task also select the captured
host target and `test` profile explicitly. Inventory selects each package
owning a selected function with `--package`; unrelated workspace members are
not compiled for discovery. Default test and coverage tasks select their exact
owning package too. Coverage forwards the profile to nextest as
`--cargo-profile test`; it does not use nextest's distinct `--profile`
configuration selector. Package scoping preserves every selected contract and
the default adapter's exact list/run round-trip.
The mutation adapter disables
cargo-mutants configuration and forwards the target and lock options through
its Cargo-argument interface. Initial and global mutation listings pass
`--workspace`; target relistings and executions pass the exact owning
`--package`. Discovery asks Cargo to drive rustc for every
production target under those same axes and uses the compiler-visible cfg and
feature set, except that the test profile's `cfg(test)` atom is removed before
production discovery so test-only helpers remain non-targeting; targets in one
package must agree. Every nextest use receives an
invocation-owned configuration and store, so repository or user nextest
settings cannot change the contract or create `target/nextest`. Coverage also
disables cargo-llvm-cov's added `coverage` cfgs. Postflight rechecks the
selected workspace's lockfile, every captured Cargo configuration source, and
the scrubbed inherited environment, so the command neither creates nor
silently updates the repository lockfile or continues after an ambient
execution input changes.

Coverage has a separate pathname boundary: its adapter creates target and report
directories by pathname and reads the JSON export from the reported path after the
child succeeds. Coverage task roots are disjoint, but the current implementation
does not claim descriptor authority or no-follow reopening for them. Unrelated
same-UID actors must remain quiescent from coverage directory preparation through
export reading.

Ordinary completion and every primary refusal make one explicit cleanup attempt
before terminal rendering.

Successful cleanup renders `cleanup.state` as `removed`. If cleanup refuses
and revalidation proves that the exact invocation root remains,
`cleanup.state` is `retained`, the cleanup object lists that one path, and
repository status precedes the cleanup diagnostic. Missing, replaced,
wrong-type, wrong-owner, wrong-mode, uninspectable, or unsupported retention
is never reported as a safe path: `cleanup.state` is `unverified`, its failure
is path-free, and repository status fails closed. Planned terminal evidence
still survives because it does not claim that an unverified path exists.
Primary-plus-cleanup and evidence-composition refusals preserve their exact
typed causes without retrying cleanup or fabricating a task observation.

The command is not a sandbox. Cargo, Git, and the external verification tools
compile, execute, and inspect repository content with the invoking user's
authority, just as the equivalent selected commands would. Repository content
is never interpolated through an extra shell. Evidence records each logical
program and ordered argument boundary, its exact reported version identity, and
the inherited-environment fingerprint that resolves it; it does not claim a
separately resolved executable pathname or file digest. Descriptor confinement
for mutation and Git artifacts proves opened object identity, not protection from
continuously racing unrelated same-UID namespace or content actors. Those actors
must remain quiescent while descriptor authority is established and through
immediate consumption of a retained reader.

## Project Documents

Read the current experimental project documents in authority order:

1. [docs/IDEA.md](docs/IDEA.md) defines current product intent, scope,
   invariants, and non-goals.
2. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) derives the concrete discovery,
   planning, execution, and reporting model.
3. [docs/PLAN.md](docs/PLAN.md) derives the gate-green implementation sequence.

For the current implementation, the earlier document is authoritative when
the documents conflict. The later document must be revised, or consumer
experience must justify an explicit change to the earlier decision.

## Development

Write working code, refine it, prepare atomic Git artifacts, complete coverage,
then run mutation testing. Keep these passes separate. Each pass ends with a
usable result; each check should make the next action clear.
The CLI sections above define RTI's tool pins, isolation, and evidence.
Use the repository acceptance gates below when developing RTI itself.

### Write working code

Implement the requested behavior with fast, uninstrumented feedback for touched
code. Fix failures after each useful step and iterate until feature complete.
Run neither coverage nor mutation during this pass.

```console
rust-test-isolator HEAD --jobs 4 --fail-fast
```

Dirty `HEAD` selects pending tracked and non-ignored untracked edits against
`HEAD`; clean `HEAD` selects the current commit against its first parent.
Repeat `--function` without a Git selector to check exact current owners across
accumulated edits. Explicit ranges select committed changes while executing
current checkout bytes, so they can miss newly edited owners. No commit is
needed for working-code feedback. Use README's canonical function names.

Default RTI runs the selected unit and property contracts without instrumentation.
There is no unit-only flag. For literal unit-only feedback, use the affected
package's exact unit-test runner and label that evidence accordingly. Default
RTI does not run doctests; use the repository's doctest gate when applicable.

Aim for feedback in about a minute. Separate setup, discovery compilation, and
test execution time before diagnosing a slow test. Quiet output during a build
does not mean the selected tests are slow. Simplify or optimize tests and code
without weakening their effectiveness, scope, or timeout protection.

Exit when the requested behavior works and the touched contracts pass; a green
test result alone does not establish feature completeness.

### Refine the implementation

Improve correctness, readability, and unnecessary state while retaining the
same fast feedback loop. Refactor code and tests separately so one remains the
oracle for the other. Do not widen private visibility merely to make a helper
RTI-selectable. Exit with feature complete code that is clear enough to review.

### Prepare atomic Git artifacts

Use `atomic-changes`, `git-factor` when useful, and `git-review` to extract and
review the smallest coherent transformations. Default to one independent public
symbol with its direct tests; keep a private helper with its first tested caller.
Separate transformation verbs and order dependencies before dependents.

LLMs often stop splitting too early. Search within large symbols and related
features before starting long verification. A failed cut proves that cut failed,
not that every finer split is impossible. For a retained larger atom, identify
the attempted boundary and the concrete dependency or gate it failed.

Use fast uninstrumented touched-code tests while splitting, plus inexpensive
checks relevant to each atom. Preserve the intended final tree. Finalize the
linear commits, messages, and dates before coverage; keep recovery and other
non-target refs intact. `git fix-branch` is not a metadata-only tool: legacy
versions can autosquash, rebase, and update other refs. Do not invoke it as an
implicit verification step.

Exit with small independently passing Git artifacts, no pending edits, and no
unfinished fixups. Do not run coverage or mutation before this outcome.

### Capture once, then stripe coverage

Use an already-qualified RTI executable, including an absolute local path.
Retain its source/build provenance receipt: source revision, build inputs and
artifact identity, or the verified installation record. A binary hash alone
does not establish source provenance; RTI has no `--version` command. When RTI
itself changes selection behavior, prove a local candidate outside the checkout;
keep the global installation on `origin/main`.

Set up one evidence directory and this reusable capture driver outside the
checkout. Replace the verifier and provenance paths with existing qualified
artifacts. It preserves every attempt, including failed and incomplete runs.
Embedding the driver lets a consumer use this document without cloning RTI.

```bash
export RTI_VERIFIER=/absolute/path/to/rust-test-isolator
export RTI_PROVENANCE=/absolute/path/to/verifier-build-receipt.json
export RTI_EVIDENCE=$(mktemp -d "${TMPDIR:-/tmp}/rti-evidence.XXXXXX")
export RTI_CAPTURE="$RTI_EVIDENCE/capture.py"
cat >"$RTI_CAPTURE" <<'PY'
import hashlib, json, os, pathlib, subprocess, sys, tempfile, time

def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()

def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

mode = sys.argv[1]
assert mode in {"coverage", "mutate"}
root = pathlib.Path(git("rev-parse", "--show-toplevel")).resolve()
evidence = pathlib.Path(os.environ["RTI_EVIDENCE"]).resolve()
assert root != evidence and root not in evidence.parents
assert not git("status", "--porcelain")
program = pathlib.Path(os.environ["RTI_VERIFIER"])
provenance = pathlib.Path(os.environ["RTI_PROVENANCE"])
assert program.is_absolute() and provenance.is_absolute()
head = git("rev-parse", "HEAD")
parent = git("rev-parse", "HEAD^1")
tree = git("rev-parse", "HEAD^{tree}")
attempt = pathlib.Path(tempfile.mkdtemp(prefix=f"{head[:12]}-{mode}-", dir=evidence))
command = [str(program), f"{parent}..HEAD", f"--{mode}", "--jobs", "4", "--fail-fast"]
record = dict(command=command, parent=parent, head=head, tree=tree,
              verifier_sha256=digest(program), provenance=str(provenance),
              provenance_sha256=digest(provenance), started_at=time.time(),
              state="started", exit=None)
receipt = attempt / "receipt.json"
receipt.write_text(json.dumps(record, indent=2) + "\n")
print(f"Starting {mode} {head[:12]}: {attempt}", file=sys.stderr)
start = time.monotonic()
with (attempt / "stdout.jsonl").open("wb") as out, (attempt / "stderr").open("wb") as err:
    result = subprocess.run(command, stdout=out, stderr=err)
record.update(state="completed", exit=result.returncode,
              ended_at=time.time(),
              wall_seconds=time.monotonic() - start,
              stdout_sha256=digest(attempt / "stdout.jsonl"),
              stderr_sha256=digest(attempt / "stderr"))
record["stable_checkout"] = (head == git("rev-parse", "HEAD") and
    tree == git("rev-parse", "HEAD^{tree}") and not git("status", "--porcelain"))
receipt.write_text(json.dumps(record, indent=2) + "\n")
print(f"Exit {result.returncode}: {receipt}", file=sys.stderr)
sys.exit(result.returncode or (0 if record["stable_checkout"] else 3))
PY
```

After a shell restart, restore these exports using the original paths. Resume
the existing evidence directory; do not recreate the driver or evidence.

```console
export RTI_VERIFIER=/absolute/path/to/rust-test-isolator
export RTI_PROVENANCE=/absolute/path/to/verifier-build-receipt.json
export RTI_EVIDENCE=/absolute/path/to/existing/rti-evidence.directory
export RTI_CAPTURE="$RTI_EVIDENCE/capture.py"
```

Resolve the parent of the first atomic commit once, replacing `BASE` with that
ref. Save its immutable SHA and reuse it for both passes; retain the ordered
commit list.

```console
rti_base=$(git rev-parse --verify 'BASE^{commit}')
printf '%s\n' "$rti_base" >"$RTI_EVIDENCE/base"
git rev-list --reverse "$rti_base..HEAD" >"$RTI_EVIDENCE/commits"
git rebase --no-force-rebase --no-fork-point --no-update-refs \
  --no-autosquash --no-autostash --reschedule-failed-exec \
  --exec 'python3 "$RTI_CAPTURE" coverage' "$rti_base"
```

This is the safe native fallback for `rebase-verify`. Use the helper instead
only when its installed version disables fork-point, preserves non-target refs,
reschedules failed execs (by flag or `rebase.rescheduleFailedExec=true`), and
performs no post-gate normalization or fetch. Legacy helpers do not meet
that contract. A dedicated fresh base ref whose fork-point equals its intended
SHA avoids one legacy hazard, but does not remove their other side effects.
Keep verification separate from authorized history normalization.

A failed exec pauses the rebase and is rescheduled by the explicit flag. Preserve
the attempt and repair work; use fast feedback for the owning change. After any
in-pause artifact repair, return to authorized artifact preparation: finish the
owning fixup/restack and metadata as a separate step, preserve the old sequence,
refresh `$RTI_EVIDENCE/commits`, then redo affected coverage. Use auditable
fixups, not content amends or implicit `git fix-branch`. Abort and restack when
that is the safer repair path; do not skip a failed exec on continuation.
Reuse unchanged prefix receipts through verified tree/patch/input mappings,
retaining the original checked head. A receipt still marked `started` is
incomplete, even if some output exists.

Qualified RTI exit 0 already certifies complete accounting, stable postflight,
and successful cleanup. Its passed coverage verdict implies zero uncovered
applicable functions, lines, regions, and branches in each required isolated
class. Preserve the actual JSONL; when counters or reports were not retained,
do not claim an independent offline counter check. Account for exclusions and
non-applicability. `EMPTY` means no function was verified and cannot qualify
a Rust behavior change, including a test-only regression. Use applicable
repository gates for surfaces outside RTI's selected production functions.
Check the recorded commit sequence remains unchanged after the pass.

### Complete coverage, then stripe mutation

Before mutation, finish the repository coverage and other acceptance gates
below that could require source or test repairs. Only proceed when the entire
per-commit coverage pass and these gates are green.

```console
rti_base=$(cat "$RTI_EVIDENCE/base")
git rev-list --reverse "$rti_base..HEAD" | diff - "$RTI_EVIDENCE/commits" &&
git rebase --no-force-rebase --no-fork-point --no-update-refs \
  --no-autosquash --no-autostash --reschedule-failed-exec \
  --exec 'python3 "$RTI_CAPTURE" mutate' "$rti_base"
```

The same qualified verifier, base, and finalized commit sequence must be used.
RTI invokes cargo-mutants for selected functions in isolated contract classes.
Preserve exact mutant accounting and the fixed 120-second per-run timeout. A
timeout may indicate an unintended loop, slow test, or implementation issue;
it is not evidence that a mutant was caught.

Repair survivors in the owning commit with effective assertions. Reestablish
coverage for every affected artifact before resuming mutation. Exit with every
applicable mutant accounted for and no unresolved survivor, timeout, or failed
verification. Keep justified non-applicability honest. A combined
`--coverage --mutate` invocation does not stripe coverage over the entire branch
before beginning mutation.

### Review and publish

Review the final artifacts and receipts independently, complete applicable
hosted checks, then publish or merge under the user's authorization. Reuse
complete matching evidence; never rename old receipts to claim a new head.
Keep the historical executed command separate from any normalized replay recipe.
Metadata-only rewrites can reuse original receipts with a separately verified
tree, patch, and input mapping; retain the originally checked head. Append
completion receipts last, citing matching source evidence and explicit `EMPTY`
or `N/A` where no Rust function verification ran.
After merging RTI itself, install exact current `origin/main` globally.

### RTI repository gates

For each atomic commit, fix its own first parent and use literal `HEAD` as the
endpoint for final RTI gates.

Run these RTI repository checks on the clean final tip. The placement, formatting,
and lint checks precede the coverage pass; the remaining checks complete
repository coverage before mutation can begin:

```console
just assert-inline-tests fmt-check lint
# Complete the per-commit RTI coverage pass described above.
just test deny docs-lint assert-clean
# Only then begin the per-commit RTI mutation pass described above.
```

Execute each step only after the preceding step succeeds.
Do not add successive focused, cumulative, or whole-tree campaigns to each
atom. Function queries are useful for failure diagnosis; a successful subset
does not qualify the complete change. Dirty `HEAD` selects working bytes;
explicit ranges select committed endpoints but execute current checkout bytes.

The two `just` commands complete the exact recipe union of `just ci`: inline
placement, formatting, Clippy, tests/doctests, repository coverage, dependency
auditing, Markdown lint, and cleanliness. `just test` runs unit coverage,
property coverage, integration tests, and doctests once each. Report this as **full local CI via
split recipes**. Literal `just ci` is an alternative, not an additional gate.
Recompute the union if the justfile or its aliases change. Unit tests run with
coverage and gate library functions, lines, and regions; property tests run
separately with coverage so they cannot hide a unit-test gap. The report scope
excludes binary sources and fixture-harness. Property tests are identified by
`::proptests::` across all test binaries; remaining Cargo integration-target
tests run without coverage, together with the inline
`pipeline::tests::run::real_pinned_coverage_accepts_the_test_cargo_profile`
integration witness, which cannot nest coverage invocations. All remaining
nextest tests belong to the unit
run. Doctests run separately. These disjoint groups replace a redundant full
nextest run; they do not replace isolated branch coverage. The complete
gate must pass from a clean clone and leave it clean.

Keep an external gate ledger with exact commands, input identities, start/end
times, exits, receipt hashes, and accepted/failed/not-run status. Save JSONL
and stderr for each RTI invocation. Qualified RTI exit 0 certifies terminal
accounting, stable postflight, and successful cleanup. Retain its actual
coverage claims and mutant accounting; do not claim an independent offline
counter check when counters or reports are absent. Preserve failures, skipped
Mutation, and justified non-applicability explicitly.

Reuse evidence only when revision or snapshot, selection, mode, relevant
configuration, environment, toolchain, verifier provenance, exit, and terminal
accounting match. A session/model change alone invalidates nothing. Changed
source, tests, Cargo/cfg inputs, or reconstructed parent/tree invalidate final
tree-bound coverage/mutation receipts. On unchanged inputs, repeat only a failed
or incomplete gate after resolving its cause. Never relabel old receipts as a
new head. Do not clean caches or rebuild between modes.

For a Markdown-only commit, run only `just docs-lint` (mado) before
committing. Do not run Cargo, README contract tests, RTI, or formatting gates
merely because Markdown changed. Run executable documentation contract tests
when the content they assert changes. An empty RTI selection means no function
verification ran; it cannot qualify a Rust behavior change. Hosted Gates still
run.

Obtain independent code and evidence review, exact-head hosted Gates, and zero
unresolved findings before merging. Review can start on the frozen diff after
check-only linting while instrumented gates run; finalize it when evidence is
complete. A repaired tree needs fresh-context review. After merging, verify
retention and exact-main hosted CI; unchanged qualified source/config inputs
do not require another local campaign. Final exhaustive qualification remains
a separate milestone requiring all three modes on one unchanged qualified tree.

Required development tools beyond the verification pins are `just`,
`cargo-deny`, `mado`, `python3`, and Git supporting the documented rebase flags.
The optional `skill rebase-verify` helper must have the safe behavior described
above; legacy versions can update other refs or normalize after
gates. `git fix-branch` is not required for the verification passes.
