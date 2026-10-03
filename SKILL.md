---
name: rust-test-isolator
description: >-
  Get fast test results for changed Rust code. Prepare small atomic commits.
  Complete coverage on all commits before mutation tests.
---

# Rust Test Isolator

Use Rust Test Isolator (RTI) in these steps:

1. Write code that operates correctly.
2. Make the code more correct and easier to read.
3. Prepare small atomic commits.
4. Complete coverage on all commits.
5. Do mutation tests on all commits.

Complete each step independently.
[README.md](README.md) gives the RTI commands, tool versions, isolation, and evidence.
An acceptance gate is a repository check that must give satisfactory results.
Use the changed repository's gates. For RTI changes, use RTI repository gates.

## Write code that operates correctly

Write the code for the specified work.
Use fast tests without instrumentation for changed code.
Correct errors until the code does all specified work.
Do not do coverage or mutation tests here.

```console
rust-test-isolator HEAD --jobs 4 --fail-fast
```

With uncommitted changes, `HEAD` selects functions from tracked and non-ignored untracked changes against `HEAD`.
Without uncommitted changes, `HEAD` selects functions that the `HEAD` commit changed against its first parent.

To select specified functions with or without Git changes, give one `--function` option for each function.
No Git selector is necessary.
Use the canonical function names that README gives.
With a Git selector and `--function`, RTI selects only specified functions that the Git selector also selects.

Git ranges select committed changes but use checkout bytes.
They do not always select functions with uncommitted changes.
A commit is not necessary for these tests.

Without `--coverage` or `--mutate`, RTI does selected tests without instrumentation in isolated unit and property contract classes.
RTI has no unit-only flag.
For unit tests only, use the package's unit-test runner with the correct selection.
Identify the results from this runner as unit-only.
RTI does not do doctests.
If doctests are applicable, use the repository's doctest gate.

Try to get test results in approximately one minute.
Record setup, discovery compilation, and test execution times independently.
Before you change a test, find which part is slow.
No output during a build does not show that the tests are slow.
Make tests and code faster or easier to read.
Do not decrease scope, test coverage, defect detection, or timeout protection.

Before you continue, make sure that:

- The code does all specified work.
- The selected unit and property tests give satisfactory results.

## Make the code more correct and easier to read

Use the same fast tests.
Remove state that is not necessary.
Refactor code and tests in different changes.
The part without changes shows whether the changed part is correct.
Do not make the visibility of a private function wider only to let RTI select it.
Continue with completed code that is clear.

## Prepare atomic commits

Use `atomic-changes` for the smallest atomic commits.
An atomic commit contains one change that gives satisfactory gate results independently.
If applicable, use `git-factor` to divide commits.
Use `git-review` to examine the commits.

Where possible, put one public symbol and its tests in each commit.
Keep a private function with its first caller and the tests of the caller.
Put different transformation types in different commits.
Put dependencies before their dependents.

Large language models frequently stop with commits that are too large.
Before long verification, examine large symbols and related features for smaller commits.
If you cannot divide a commit at one point, this result shows only that you cannot divide it there.
Other smaller commits can be possible.
For larger commits, record where you tried to divide them and the dependency or gate that stopped you.

During this step, use fast tests without instrumentation for changed code.
Do fast applicable checks for each commit.
While you divide changes into commits, keep the Git tree that you want for the completed work.
Git trees for commits before the last commit can be different.

Before coverage, complete the linear commit sequence, messages, and dates.
Do not change refs outside the sequence.
Some `git fix-branch` versions can autosquash, rebase, and update other refs.
Use `git fix-branch` only for history changes that the user approved.
Do not use it as a verification step.

Before you start coverage or mutation, make sure that:

- The commits are small and give satisfactory gate results independently.
- There are no uncommitted changes or fixups to complete.

## Record evidence and complete coverage

Use a qualified verifier: RTI with satisfactory verification results and source/build provenance.
An absolute local path is permitted.
Keep its provenance record:

- Source revision, build inputs, and build artifact identity, or
- The installation record that you examined.

A binary hash does not show source provenance.
RTI has no `--version` command.
If you change RTI function selection, do verification of a local candidate outside the checkout before you use it.
Keep the global RTI installation on `origin/main`.

Use an examined capture runner that records identities, all attempts, exit status, and stdout and stderr.
Record stdout and stderr as RTI wrote them, with no changes.
Obey user and repository programming-language instructions.
The Python example is optional.
If you use different capture commands, keep this example's rebase flags and commit-sequence check.

For this example, put the evidence directory and capture runner outside the checkout.
Replace the paths with the qualified verifier and its provenance record.
The capture runner keeps attempts that have errors or that did not complete.
An RTI clone is not necessary.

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

After you start a new shell, set these exports to their initial paths.
Do not make a new capture runner or evidence directory.

```console
export RTI_VERIFIER=/absolute/path/to/rust-test-isolator
export RTI_PROVENANCE=/absolute/path/to/verifier-build-receipt.json
export RTI_EVIDENCE=/absolute/path/to/existing/rti-evidence.directory
export RTI_CAPTURE="$RTI_EVIDENCE/capture.py"
```

Replace `BASE` with the parent ref of the first atomic commit.
Save its SHA and the commit sequence one time.
Do not change the base SHA between coverage and mutation tests.

```console
rti_base=$(git rev-parse --verify 'BASE^{commit}')
printf '%s\n' "$rti_base" >"$RTI_EVIDENCE/base"
git rev-list --reverse "$rti_base..HEAD" >"$RTI_EVIDENCE/commits"
git rebase --no-force-rebase --no-fork-point --no-update-refs \
  --no-autosquash --no-autostash --reschedule-failed-exec \
  --exec 'python3 "$RTI_CAPTURE" coverage' "$rti_base"
```

This command replaces `rebase-verify`.
Before you use `rebase-verify`, make sure that its installed version has these properties:

- It disables fork-point.
- It does not change refs outside the commit sequence.
- It schedules failed execs again with a flag or `rebase.rescheduleFailedExec=true`.
- It does not change history, content, or metadata after a gate.
- It does not fetch after a gate.

Some versions do not have these properties.
A new base ref with the correct fork-point removes only the fork-point risk.
Keep verification and approved history changes in different steps.

After a failed exec, Git stops the rebase.
`--reschedule-failed-exec` tells Git to schedule the exec again.
Keep repair work and capture evidence.
Use fast tests for repairs.

A restack rebases commits onto changed dependencies.
If you repair a commit while the rebase is stopped, do these steps:

1. Make a fixup for the first commit in this sequence that contains the defect.
2. Complete the approved fixup/restack and metadata in a different step.
3. Keep a record of the initial commit sequence.
4. Write the new commit sequence to `$RTI_EVIDENCE/commits`.
5. Do coverage tests again for commits that the repair changed.

Use fixups that a reviewer can examine.
Do not use `git commit --amend` for content changes or `git fix-branch` during verification.
If it is safer to abort, abort the rebase before you restack.
When you continue the rebase, do not use `git rebase --skip` for a failed exec.

If the repair did not change a commit, make sure that its receipt mapping to the new commit is correct.
The mapping includes the tree, patch, and inputs.
Then use the receipt again.
Keep each receipt's recorded head.
A receipt with `started` is not completed, with or without output.

With a qualified verifier, exit 0 shows that all necessary tasks have satisfactory results or non-applicability that RTI recorded.
It also shows correct cleanup and captured inputs that did not change.
RTI exit 0 does not show a clean Git checkout.
The capture runner makes sure that the checkout is clean before and after RTI operates.

Coverage `passed` shows zero uncovered applicable functions, lines, regions, and branches for each necessary contract class.
Keep the JSONL output.
Without saved counters or reports, do not write that you did offline counter checks.
Record exclusions and non-applicability.

If you want uncovered-item counts for all contract classes, do not use `--fail-fast` for a diagnostic run.

If you move or remove tests, RTI can select a production function that did not change.
This can occur when a deletion point is at a boundary of the function.

`EMPTY` records an RTI `empty_selection` result: RTI did no function verification.
This result gives no verification of a Rust change or test-only regression.
For code outside selected production functions, use applicable gates.
After coverage, make sure that the sequence did not change.

## Complete coverage before mutation tests

If the user or repository gives a gate sequence, obey the gate sequence.
Without the instruction, complete applicable repository coverage and acceptance gates before mutation tests.
For RTI changes, use the development procedure in [README.md](README.md#development) for repository coverage.
Always complete coverage on all completed commits before mutation tests.

```console
rti_base=$(cat "$RTI_EVIDENCE/base")
git rev-list --reverse "$rti_base..HEAD" | diff - "$RTI_EVIDENCE/commits" &&
git rebase --no-force-rebase --no-fork-point --no-update-refs \
  --no-autosquash --no-autostash --reschedule-failed-exec \
  --exec 'python3 "$RTI_CAPTURE" mutate' "$rti_base"
```

Use the same qualified verifier, base SHA, and commit sequence.
RTI uses cargo-mutants for selected functions in isolated contract classes.
Keep the accurate count of all mutant results.

If all mutant results are `unviable`, record zero viable mutants and zero `caught` results.
This result does not show that the tests find changes in how the code operates.

The timeout for each mutant is 120 seconds.
Do not change it.
A timeout can show an unwanted program loop, slow test, or defect.
A timeout is not a `caught` result.

For each survivor, add assertions that find the mutant.
Put them in the first commit in this sequence that changes the mutated function.
Before mutation continues, do coverage tests again for changed commits.
Before you complete this step, make sure that:

- All applicable mutants have recorded results.
- There are no survivors, timeouts, or verification errors to repair.
- Records give reasons for non-applicability.

A combined `--coverage --mutate` command does not complete coverage on all commits before mutation tests.

## Examine and push the commits

Examine the commits and receipts independently.
Complete applicable hosted checks.
With the user's approval, push or merge the commits.
If completed evidence agrees with the commits, use it again.
Do not rename earlier receipts to show verification of a new head.

Record the command that you used.
Record a changed replay command in a different record.

After metadata-only changes, make sure that each receipt's mapping to the new commit is correct before you use it again.
Keep each receipt's recorded head.
Write completion receipts last.
Record the related source evidence.

An RTI exit that is not 0 shows an RTI failure.
Do not record an RTI failure or refusal as `EMPTY` or `N/A`.
Record `EMPTY` only for an RTI `empty_selection` result.
Record `N/A` only with recorded data that shows the non-applicability.

After you merge RTI, fetch `origin/main`.
Install the revision as the global RTI installation.
