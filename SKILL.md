---
name: rust-test-isolator
description: >-
  Run RTI for scoped coverage and mutation testing of changed Rust functions,
  one named function, or all workspace functions across plain Rust, verin,
  and Verus crates. Read coverage, proof, structural, unit, and property
  verdicts before preparing atomic commits.
compatibility: Unix checkout with Git, Cargo, nightly llvm-tools, and the pinned RTI runner.
metadata:
  author: dkubb
  version: "2026-12-v2"
---

# Rust Test Isolator

## When to Activate

- Check Rust changes with RTI (`--coverage`, `--mutate`, or `--coverage --mutate`) or investigate an uncovered function or surviving mutant.
- Capture a mutation baseline for an existing function before editing it.
- Audit an entire workspace with `--all-functions`.

## When Not to Use

- Use the project’s own checks for full integration test suites or non-Rust build checks.

## Inputs

- A Git checkout and its configured Rust toolchain.
- A revision (`HEAD`), revision range (`A..B` or open-ended `A..`), workspace-relative file and qualified function name (`--function FILE QUALIFIED_NAME`), or `--all-functions`. Omit the selector to check working changes against `HEAD`.
- The RTI binary and compatible mutation runner (`cargo-verus-mutants` or `RTI_MUTANTS`). See [README.md](README.md) for the tool pins and Verus setup.

## Outputs

- A verdict, the tested Git tree, the selected functions, optional coverage rows, skipped diff files (shown with `--verbose`), zero-mutant functions, and mutant results with resolved `file:line:column` and `original => replacement`. Use `--json` for machine-readable evidence and the event log path.

## Utilities

- `rti --coverage --mutate` checks the current working diff against `HEAD`.
- `rti --coverage --mutate --verbose HEAD` selects the commit’s changes against its parent and prints skipped non-production files.
- `rti --coverage --mutate --function src/parser.rs parser::Parser::parse` checks one function, including before any edit. Generic whitespace is normalized automatically (e.g. `policy::SchedulerPolicy<R>::capacity` or unambiguous `policy::SchedulerPolicy::capacity`, and `module::<Type as Trait>::method`).
- `rti --coverage --all-functions --jobs 4 --fail-fast` audits every workspace function with bounded concurrency.
- `rti --json main..feature` or `rti --json main..` selects changes across a commit range or from a base commit to the working tree.
- `rti --capture-parent` records compiler evidence in the clean parent.
- `git rev-parse '<commit>^{tree}'` identifies the selected commit's tree.

## Process

1. Finish editing before invoking RTI. Wait for it to exit before writing again. RTI applies one mutation at a time in the checkout and restores it.
2. Place unit and property tests either inline/out-of-line in `#[cfg(test)] mod tests` and `mod proptests`, or in standalone external `[[test]]` binaries (`tests/unit` and `tests/property`). A changed private helper uses the public functions’ suites in its module.
3. Read the exit and diagnostic. Exit 0 means the selected checks passed. Exit 1 identifies uncovered functions or surviving mutants. Exit 2 identifies an invalid, incomplete, or superseded run. See the event log for the failed phase.
4. For a survivor, strengthen the type or Verus contract where it captures the intended behavior. For a test-based kill, each suite must catch the mutant independently. Put pre-existing coverage backfills in a separate commit before the behavior change.
5. When RTI requests parent compiler evidence, follow the README’s `--capture-parent` instructions in the exact clean parent checkout.

## Validation Checklist

- To check an exact revision, run in its clean checkout and confirm `working_tree` equals its Git tree. For a range, check the right-hand revision's tree.
- If an unexpected write interrupted the run, check the diagnostic, Git status, and any recovery record before retrying.
- Cite the revision, command, exit, and event log when reporting a limitation.
