---
name: rust-test-isolator
description: >-
  Run RTI for scoped mutation testing of changed Rust functions or one named
  function. Read proof, structural, unit and property verdicts and diagnose
  incomplete runs before preparing atomic commits.
compatibility: Unix checkout with Git, Cargo and the pinned RTI runner.
metadata:
  author: dkubb
  version: "2026-12-v1"
---

# Rust Test Isolator

## When to Activate

- Check Rust changes with RTI or investigate a surviving mutant.
- Capture a mutation baseline for an existing function before editing it.

## When Not to Use

- Use the project’s own checks for a full-suite run or integration fixtures
  that RTI cannot select.

## Inputs

- A Git checkout and its configured Rust toolchain.
- A revision, revision range, or workspace-relative file and qualified
  function name. Omit the selector to check working changes against HEAD.
- The RTI binary and compatible mutation runner. See [README.md](README.md)
  for the tool pins and Verus setup.

## Outputs

- A verdict, the tested Git tree, the selected functions and any mutant
  results. Use JSON output for exact evidence and the event log path.

## Utilities

- `rti --json` checks the current working diff against HEAD.
- `rti --json HEAD` selects the commit’s changes against its parent.
- `rti --json --function src/parser.rs parser::Parser::parse` checks one
  function, including before any edit. Trait impls use the token-stream form
  `module::<Type as Trait>::method` (with spaces around generic/reference
  tokens, e.g. `module::<Out < 'a > as From < & In < 'a > >>::from`).
- `rti --json main..feature` selects changes between the two revisions.
- `rti --capture-parent` records compiler evidence in the clean parent.
- `git rev-parse '<commit>^{tree}'` identifies the selected commit's tree.

## Process

1. Finish editing before invoking RTI. Wait for it to exit before writing
   again. RTI applies one mutation at a time in the checkout and restores it.
2. Use the repository’s unit and property test module names. A changed
   private helper uses the public functions’ suites in its module.
3. Read the exit and diagnostic. Exit 0 means the selected checks passed.
   Exit 1 identifies survivors. Exit 2 identifies an invalid, incomplete or
   superseded run. See the event log for the failed phase.
4. For a survivor, strengthen the type or Verus contract where it captures
   the intended behavior. For a test-based kill, each suite must catch the
   mutant independently. Put pre-existing coverage backfills in a separate
   commit before the behavior change.
5. When RTI requests parent compiler evidence, follow the README’s
   `--capture-parent` instructions in the exact clean parent checkout.

## Validation Checklist

- To check an exact revision, run in its clean checkout and confirm
  `working_tree` equals its Git tree. For a range, check the right-hand
  revision's tree.
- If an unexpected write interrupted the run, check the diagnostic, Git
  status and any recovery record before retrying.
- Cite the revision, command, exit and event log when reporting a limitation.
