# Rust Test Isolator

RTI checks whether the added or modified Rust functions in a Git diff achieve isolated per-function coverage and detect mutations. It works on plain Rust workspaces, non-Verus `verin::verus!` crates, and Verus-verified crates alike. Run the command from the checkout you are editing. With `--jobs 1` (or omitted), mutation testing reuses that checkout and Cargo's build cache, applies one mutation at a time, then restores the original bytes. With `--jobs N` (`N > 1`) and multiple mutants, RTI runs bounded parallel workers across isolated scratch clones and per-worker target directories while leaving the live checkout untouched. Finish editing before starting RTI.

```sh
rti
rti --fast
rti --no-coverage --no-mutate
rti --json HEAD
rti --json main..feature
rti --json main..
rti --function src/parser.rs parser::Parser::parse
rti --coverage --function src/foo.rs foo::a --function src/foo.rs foo::b --function src/bar.rs bar::c
rti --coverage --all-functions --jobs 4 --fail-fast
```

With no revision or named function, RTI compares `HEAD` with the current working source. A commit selects its changes since its parent. `A..B` compares two commits, and `A..` compares `A` against the captured working tree. In every case, the `working_tree` field identifies the on-disk source RTI exercised, including uncommitted edits. To certify an exact commit, run from its checkout and compare this field with `git rev-parse 'HEAD^{tree}'`.

Diff-scoped runs automatically skip integration tests, examples, benchmarks, build scripts, ineligible Cargo targets, standalone non-workspace packages (such as `xtask/`), and auxiliary non-Rust files, recording them in `skipped` (printed with `--verbose`) while still rejecting orphan Rust files inside `src/` and weakened `clippy.toml` rules.

Before editing a function, use `--function FILE QUALIFIED_NAME` to run its checks even on a clean checkout. Repeat `--function FILE QUALIFIED_NAME` in one invocation to batch multiple functions across files or targets so they share one mutation campaign and share baseline, Verus, and coverage builds per affected Cargo target (duplicate selectors fail closed). Generic whitespace is normalized automatically (for example `policy::SchedulerPolicy<R>::capacity` or unambiguous `policy::SchedulerPolicy::capacity`). Use `--all-functions` to audit every public and private production function across testable workspace targets. By default, RTI runs isolated 4-axis LLVM branch coverage (functions, lines, regions, branches) first and gates mutation testing behind 100% coverage passing (`--coverage --mutate`). Pass `--coverage` or `--no-mutate` for coverage only, `--mutate` or `--no-coverage` for mutation only, or `--fast` (equivalent to `--no-coverage --no-mutate`, and invalid when combined with `--coverage`, `--no-coverage`, `--mutate`, or `--no-mutate`) for a fast aggregate pass that builds affected test targets once and verifies that the selected functions' unit and property tests exist and pass.

### Test Layout

RTI enforces isolated unit and property suites for every public production function:

- Inline or out-of-line `#[cfg(test)] mod tests` and `#[cfg(test)] mod proptests` under each production module (`<mod>::tests::<owner>::*` and `<mod>::proptests::<owner>::*`).
- Standalone external black-box `[[test]]` targets named `unit` and `property` (for example `tests/unit/main.rs` + `tests/unit/<mod>.rs` and `tests/property/main.rs` + `tests/property/<mod>.rs`), matching either `<mod>::tests::<owner>::*` / `<mod>::proptests::<owner>::*` or `<mod>::<owner>::*` with zero `#[cfg(test)]` mounts in `src/`.

A selected private helper uses the named suites of the public functions in its module. A test module named directly for a private helper is an error.

When adding a nominal type to an existing Rust file, RTI checks whether the new name could change the meaning of the parent source. If the parent uses macros or another source of generated names, capture its compiler evidence in the clean parent checkout **before editing**, then supply the printed receipt when checking the change in the same repository. Compiler capture currently supports one package with one library target. Use the same checkout and shell environment for both commands. RTI keeps a combined environment fingerprint in that worktree’s private Git directory. The evidence covers the observed expansion of deterministic macros. Macros that read clocks, randomness, or undeclared external files require independent evidence.

```sh
parent_receipt=$(rti --capture-parent)
# Make and commit the change.
RTI_PARENT_EVIDENCE="$parent_receipt" rti --json HEAD
```

The mutation runner reuses Cargo’s target directory under the checkout. If Cargo is configured to build elsewhere, RTI keeps a warm subdirectory there for each checkout. The event log records the configured and effective paths.

### Reading a run

RTI checks the original before challenging it. A mutation can close when a Rust type rejects it or (for packages with `package.metadata.verus.verify = true`) Verus rejects a proof obligation. Verus verification bounds solver threads by default (`1` for single-function checks, up to `4` for module or crate verification), and `--jobs N` caps total concurrency via `RTI_VERUS_THREADS` without raising single-function checks. When `--jobs N` (`N > 1`) runs multiple mutants, RTI runs one shared baseline on the live checkout, validates each isolated worker clone's unmutated baseline before mutation, runs compilation and Verus verification concurrently across up to `min(N, mutants)` workers with `workers * per_worker_verus_threads <= N`, and serializes test-suite execution across workers to prevent shared-resource false kills; workspaces with external path dependencies, unavailable Cargo metadata, ancestor `.cargo/config` files, target-local or escaping Dylint libraries, absolute or escaping workspace symlinks, or SHA-256 equivalence policies automatically fall back to serial in-place execution. For a mutation that reaches tests, RTI builds its selected test target once. It runs the named boundary unit suite and property suite independently and concurrently with `PROPTEST_DISABLE_FAILURE_PERSISTENCE=1` so mutant failures never pollute the working tree. Each stops after its first attributable failure, and both must kill that mutation. Surviving mutants report resolved `file:line:column`, failing suite(s), ID, function, and `original => replacement` in both human summaries and JSON output. Trivial functions that yield zero viable mutation sites are recorded explicitly in `zero_mutant_functions` rather than failing the run.

A reviewed equivalence claim in `.rti-equivalents.toml` can also close through its named lint. Adding or editing a claim requires that lint to reject the substitution. RTI rejects the claim if a baseline-passing test fails on the mutant. If the mutant is rejected before tests or the named lint does not reject it, RTI reports an incomplete run. Removing a claim makes RTI reassess the same mutation.

Coverage runs use `nightly-2026-12-09` by default (override with `RTI_COVERAGE_TOOLCHAIN`) and default `PROPTEST_RNG_SEED=0` when unset for deterministic 4-axis branch coverage grading.

RTI confirms a compiler type error against the selected source file. If compiler path remapping hides that file, or the error points inside a macro expansion, RTI can report the run incomplete.

| Exit | Meaning |
| --- | --- |
| 0 | Every selected coverage, mutation, or aggregate test obligation passed, or the selected declarations/skipped diff passed. |
| 1 | RTI completed the check and at least one function remained uncovered, at least one mutation survived, or at least one selected test failed or suite was missing. |
| 2 | The request was invalid, a required check remained incomplete, or an unexpected write superseded the run. |

The JSON report records function scope, working tree, optional `coverage` rows, optional aggregate `tests` summary (`--no-coverage --no-mutate`), per-mutant outcomes with source locations, skipped files, zero-mutant functions, and the path to the JSON Lines event log under the checkout’s `target/rti/`, even when Cargo builds elsewhere. An unexpected source edit supersedes the run; RTI preserves conflicting edits and reports any recovery record requiring inspection.

### Building RTI

RTI requires a Unix host. The qualification runs use macOS on Apple silicon.

Use the toolchain in `rust-toolchain.toml` (`1.100.1`). Install Verus `0.2026.12.20.7c69201` and put the release directory containing `cargo-verus` and `verus` on your path when verifying Verus crates. Mutation modes (`rti` default and `--mutate`/`--no-coverage`) use `cargo-mutants` and the pinned `cargo-verus-mutants` runner; coverage modes (`rti` default and `--coverage`/`--no-mutate`) require Cargo with an up-to-date `Cargo.lock` (`--locked`) and the pinned nightly toolchain with `llvm-tools-preview`. Fast test-only mode (`rti --fast` or `rti --no-coverage --no-mutate`) requires Cargo, an up-to-date `Cargo.lock` (`--locked`), the workspace toolchain, and foundation tools (`rustfmt`, `clippy`, `rustdoc`, and Verus) when workspace declarations change. On diff selections, any change to `.rti-equivalents.toml` requires `--mutate` (exits `2` otherwise). Set `RTI_TEST_TIMEOUT_SECS` to override the per-test timeout (default `60` seconds idle per test in fast/coverage modes; `10` seconds per test in mutation mode).

```sh
rustup toolchain install nightly-2026-12-09 --component llvm-tools-preview
cargo install --locked --version 27.1.0 cargo-mutants
cargo install --locked --git https://github.com/dkubb/verus-mutants \
  --rev df4cddc0361e04a41eb5a7467206c3bccfdc2551 cargo-verus-mutants
```

Run `cargo install --locked --path .` from the RTI repository to put `rti` on your Cargo binary path. The command looks up `cargo-verus-mutants` on your path (validated during preflight before coverage). Set `RTI_MUTANTS` to its absolute executable path to select a particular installation.

Run the development checks with the following commands.

```sh
cargo build --locked --bin rti
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-targets
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps --document-private-items
cargo-verus verify --lib
```
