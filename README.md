# Rust Test Isolator

RTI checks whether the added or modified Rust functions in a Git diff can detect mutations. Run the command from the checkout you are editing. It uses that checkout and Cargo's build cache, applies one mutation at a time, then restores the original bytes. Finish editing before starting RTI.

```sh
rti
rti --json HEAD
rti --json main..feature
rti --json --function src/parser.rs parser::Parser::parse
```

With no revision or named function, RTI compares HEAD with the current working source. A commit selects its changes since its parent. An explicit range selects the difference between its two endpoints. In every case, the `working_tree` field identifies the on-disk source RTI exercised, including uncommitted edits. To certify an exact commit, run from its checkout and compare this field with `git rev-parse 'HEAD^{tree}'`.

Before editing a function, use `--function FILE QUALIFIED_NAME` to run its existing mutation checks even on a clean checkout. Supply the workspace-relative production file and the exact identity shown in RTI’s scope. The report records the explicit request in `scope_request` and the tested tree in `working_tree`. Exit 1 preserves a completed report with surviving mutants so you can revisit the evidence after a test backfill.

When adding a nominal type to an existing Rust file, RTI checks whether the new name could change the meaning of the parent source. If the parent uses macros or another source of generated names, capture its compiler evidence in the clean parent checkout **before editing**, then supply the printed receipt when checking the change in the same repository. Compiler capture currently supports one package with one library target. Use the same checkout and shell environment for both commands. RTI keeps a combined environment fingerprint in that worktree’s private Git directory. The evidence covers the observed expansion of deterministic macros. Macros that read clocks, randomness, or undeclared external files require independent evidence.

```sh
parent_receipt=$(rti --capture-parent)
# Make and commit the change.
RTI_PARENT_EVIDENCE="$parent_receipt" rti --json HEAD
```

The mutation runner reuses Cargo’s target directory under the checkout. If Cargo is configured to build elsewhere, RTI keeps a warm subdirectory there for each checkout. The event log records the configured and effective paths.

### Reading a run

RTI checks the original before challenging it. A mutation can close when a Rust type rejects it or Verus rejects a proof obligation. For a mutation that reaches tests, RTI builds its selected test target once. It runs the named boundary unit suite and property suite independently and concurrently. Each stops after its first attributable failure, and both must kill that mutation. A reviewed equivalence claim in `.rti-equivalents.toml` can also close through its named lint. Adding or editing a claim requires that lint to reject the substitution. RTI rejects the claim if a baseline-passing test fails on the mutant. If the mutant is rejected before tests or the named lint does not reject it, RTI reports an incomplete run. Removing a claim makes RTI reassess the same mutation.

RTI confirms a compiler type error against the selected source file. If compiler path remapping hides that file, or the error points inside a macro expansion, RTI can report the run incomplete.

| Exit | Meaning |
| --- | --- |
| 0 | Every selected mutation closed, or the selected declarations passed their applicable project checks. |
| 1 | RTI completed the check and at least one mutation survived. The report identifies which evidence is missing for each survivor. |
| 2 | The request was invalid, a required check remained incomplete, or an unexpected write superseded the run. The diagnostic gives the reason. |

The JSON report records function scope, working tree, per-mutant outcomes and the path to the JSON Lines event log under the checkout’s `target/rti/`, even when Cargo builds elsewhere. A tool failure can leave individually confirmed results in an incomplete run. An unexpected source edit supersedes the run. RTI preserves conflicting edits and reports any recovery record requiring inspection.

A selected private helper uses the named suites of the public functions in its module. A test module named directly for a private helper is an error. An empty diff and a selected function with zero generated mutants also return an error.

### Building RTI

RTI requires a Unix host. The qualification runs for this prototype use macOS on Apple silicon.

Use the toolchain in `rust-toolchain.toml`. Install Verus `0.2026.12.06.d8ac11a` and put the release directory containing `cargo-verus` and `verus` on your path. RTI uses `cargo-mutants` to discover ordinary Rust substitutions. The pinned Verus runner applies each selected mutation in place and calls RTI for verification. Install the versions used for qualification.

```sh
cargo install --locked --version 27.1.0 cargo-mutants
cargo install --locked --git https://github.com/dkubb/verus-mutants \
  --rev df4cddc0361e04a41eb5a7467206c3bccfdc2551 cargo-verus-mutants
```

Run `cargo install --locked --path .` from the RTI repository to put `rti` on your Cargo binary path. The command looks up `cargo-verus-mutants` on your path. Set `RTI_MUTANTS` to its absolute executable path to select a particular installation.

Run the development checks with the following commands.

```sh
cargo build --locked --bin rti
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-targets
cargo doc --locked --workspace --no-deps
cargo verus build --locked
```
