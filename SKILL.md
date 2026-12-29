---
name: rust-test-isolator
description: >-
  Run RTI for fast scoped test-only inner loops (`--fast` / `--no-coverage --no-mutate`),
  isolated 4-axis coverage (`--coverage`), and mutation testing (`--mutate`)
  of changed Rust functions, named functions, or all workspace functions
  across plain Rust, verin, and Verus crates. Read test, coverage, proof,
  structural, unit, and property verdicts before preparing atomic commits.
compatibility: Unix checkout with Git, Cargo, an up-to-date Cargo.lock, and mode-specific tools (nightly llvm-tools for coverage, cargo-verus-mutants/cargo-mutants for mutation, foundation tools for declaration changes).
metadata:
  author: dkubb
  version: "2026-12-v3"
---

# Rust Test Isolator

## When to Activate

- Run a fast inner-loop check of only the changed (or named) functions' unit and property tests (`rti --fast`) with zero LLVM coverage instrumentation or mutation overhead.
- Check Rust changes with isolated 4-axis coverage (`--coverage` / `--no-mutate`), mutation testing (`--mutate` / `--no-coverage`), or the full gate (bare `rti` = `--coverage --mutate`), or investigate an uncovered function or surviving mutant.
- Capture a mutation baseline for an existing function before editing it.
- Audit an entire workspace with `--all-functions`.

## When Not to Use

- Use the project’s own checks for full integration test suites or non-Rust build checks.

## Inputs

- A Git checkout and its configured Rust toolchain.
- A revision (`HEAD`), revision range (`A..B` or open-ended `A..`), one or more workspace-relative file and qualified function pairs (`--function FILE QUALIFIED_NAME`, repeatable to batch functions across files or targets in one run), or `--all-functions`. Omit the selector to check working changes against `HEAD`.
- The RTI binary, an up-to-date `Cargo.lock` (coverage, fast, and mutation builds use `--locked`), plus nightly `llvm-tools-preview` when coverage is enabled, a compatible mutation runner (`cargo-verus-mutants` or `RTI_MUTANTS`) when mutation is enabled, and foundation checks (`rustfmt`, `clippy`, `rustdoc`, Verus) when workspace declarations change. On diff selections, changes to `.rti-equivalents.toml` require `--mutate` (otherwise RTI exits `2`). `RTI_TEST_TIMEOUT_SECS` overrides the per-test timeout (default 60s idle per test in fast/coverage modes; 10s per test in mutation mode). See [README.md](README.md) for the tool pins and Verus setup.

## Outputs

- A verdict, the tested Git tree, the selected functions, optional `coverage` rows, optional aggregate `tests` summary (`--fast` / `--no-coverage --no-mutate`: `passed`, `unit_tests`, `property_tests`, `missing`, `failures`), skipped diff files (shown with `--verbose`), zero-mutant functions, and mutant results with resolved `file:line:column` and `original => replacement`. Use `--json` for machine-readable evidence and the event log path.

## Utilities

- **Fast inner loop (start here while iterating — test-only, no coverage/mutation):**
  - `rti --fast` (equivalent to `rti --no-coverage --no-mutate`; errors if combined with `--coverage`, `--no-coverage`, `--mutate`, or `--no-mutate`) builds each affected target once with the normal workspace toolchain (no nightly coverage instrumentation, no mutation builds) and runs only the selected functions' deduplicated unit and property tests in one aggregate pass, returning an aggregate pass/fail verdict (and flagging missing or `#[ignore]`d suites).
  - `rti --fast --fail-fast --jobs 4` stops on the first missing suite or failing test batch.
  - `rti --fast --function src/parser.rs parser::Parser::parse` runs only the unit and property tests for one function; repeat `--function FILE QUALIFIED_NAME` to batch multiple functions in one shared run.
- **Full gate and phase-selective modes (2×2 matrix):**
  - `rti` (or `rti --coverage --mutate`) runs isolated 4-axis coverage first and gates mutation testing on it.
  - `rti --coverage` (or `rti --no-mutate`, or `rti --coverage --no-mutate`) checks isolated 4-axis unit and property coverage only.
  - `rti --mutate` (or `rti --no-coverage`, or `rti --no-coverage --mutate`) checks mutation testing only.
- **Selectors & helpers:**
  - `rti --verbose HEAD` selects the commit’s changes against its parent and prints skipped non-production files.
  - `rti --function src/parser.rs parser::Parser::parse` checks one function, including before any edit. Repeat `--function FILE QUALIFIED_NAME` (e.g. `rti --coverage --function src/foo.rs foo::a --function src/foo.rs foo::b --function src/bar.rs bar::c`) to batch multiple functions across files or Cargo targets in one invocation with one mutation campaign and shared baseline, Verus, and coverage builds per affected Cargo target (duplicate selectors fail closed). Generic whitespace is normalized automatically (e.g. `policy::SchedulerPolicy<R>::capacity` or unambiguous `policy::SchedulerPolicy::capacity`, and `module::<Type as Trait>::method`).
  - `rti --coverage --all-functions --jobs 4 --fail-fast` audits every workspace function with bounded concurrency.
  - `rti --json main..feature` or `rti --json main..` selects changes across a commit range or from a base commit to the working tree.
  - `rti --capture-parent` records compiler evidence in the clean parent.
  - `git rev-parse '<commit>^{tree}'` identifies the selected commit's tree.

## Process

1. Finish editing before invoking RTI. Wait for it to exit before writing again. RTI supervises the checkout and (in mutation mode) applies one mutation at a time and restores it.
2. Follow the tiered cadence:
   - Iterate quickly with `rti --fast` (optionally `--fail-fast`) to verify that changed functions have both unit and property suites and all selected tests pass.
   - Verify 100% 4-axis branch/line/region/function coverage per suite with `rti --coverage`.
   - Run the full gate (`rti`) before finalizing commits to confirm zero mutation survivors.
3. Place unit and property tests either inline/out-of-line in `#[cfg(test)] mod tests` and `mod proptests`, or in standalone external `[[test]]` binaries (`tests/unit` and `tests/property`). A changed private helper uses the public functions’ suites in its module.
4. Read the exit and diagnostic. Exit 0 means the selected checks passed. Exit 1 identifies uncovered functions, surviving mutants, failing tests, or missing test suites. Exit 2 identifies an invalid, incomplete, or superseded run. See the event log for the failed phase.
5. For a survivor, strengthen the type or Verus contract where it captures the intended behavior. For a test-based kill, each suite must catch the mutant independently. Put pre-existing coverage backfills in a separate commit before the behavior change.
6. When RTI requests parent compiler evidence, follow the README’s `--capture-parent` instructions in the exact clean parent checkout.

## Validation Checklist

- To check an exact revision, run in its clean checkout and confirm `working_tree` equals its Git tree. For a range, check the right-hand revision's tree.
- If an unexpected write interrupted the run, check the diagnostic, Git status, and any recovery record before retrying.
- Cite the revision, command, exit, and event log when reporting a limitation.
