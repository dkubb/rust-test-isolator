# G06 Reproducible Environments and Binaries

This report qualifies the build and execution environments for the retained
Stage 11 range. It does not award replay credit. G09 must still build the
verifier from each repository-under-test commit's own tree, record that
binary's hash, and execute the missing gates on that same clean tree.

## Inventory boundary

The source inventory is the 124-row `range.tsv` fixed by G01, SHA-256
`f673ffaa7d4693b0e02a91a4d45f158403c264a3819aec2871b5dc1ac77798a2`.
For every row, the committed `rust-toolchain.toml`, `Cargo.toml`, and README
installation pins were read from that exact commit. They produce exactly two
distinct contracts:

| Environment | Ordinals | Range rows | Rust atoms | Replay rows | Stable contract |
| --- | ---: | ---: | ---: | ---: | --- |
| `stage11-rust-1.97.1` | 1–101 | 101 | 83 | 83 | Rust 1.97.1, Cargo 1.97.1, MSRV 1.97 |
| `stage11-rust-1.98.0` | 102–124 | 23 | 12 | 9 | Rust 1.98.0, Cargo 1.98.0, MSRV 1.98 |

Ordinal 102, commit `8b588bfc1ef8353a9596a5684fc830e089b61697`,
is the only stable-toolchain boundary. Every row pins nextest 0.9.122,
cargo-llvm-cov 0.8.7, cargo-mutants 27.1.0, and coverage toolchain
`nightly-2026-06-01`. The exact replay counts are derived from G05's
`replay-list.tsv`, SHA-256
`ebf3fefc91ab945a4595b3bda0668b6d6587ffb8f8f281dfc3bed441d262f61d`.

## Verified availability

The observed host is Darwin 25.6.0 on `aarch64`. Both stable toolchains and
the pinned coverage toolchain are installed with the exact normalized
identities required by the corresponding historical trees:

| Boundary | Verified identity |
| --- | --- |
| Rust 1.97.1 | `rustc 1.97.1 (8bab26f4f 2026-07-14)` |
| Cargo 1.97.1 | `cargo 1.97.1 (c980f4866 2026-06-30)` |
| Rust 1.98.0 | `rustc 1.98.0 (88d9e12ae 2026-08-18)` |
| Cargo 1.98.0 | `cargo 1.98.0 (797e8a9bc 2026-08-05)` |
| coverage Rust | `rustc 1.98.0-nightly (14210df0e 2026-05-31)` |
| coverage Cargo | `cargo 1.98.0-nightly (fbb61be30 2026-05-26)` |
| nextest | `cargo-nextest 0.9.122 (14513ce84 2026-01-14)` |
| coverage driver | `cargo-llvm-cov 0.8.7` |
| mutation driver | `cargo-mutants 27.1.0` |
| coverage LLVM | `LLVM 22.1.6-rust-1.98.0-nightly` |

The host tool binaries and pinned LLVM tools are present. Their paths and
host-specific SHA-256 values are recorded in `environments.json`; a future
host must reproduce the normalized identities, not these machine paths.
There is no missing installation or compatibility blocker for either
inventoried environment.

## Build and execution identity

The verifier build tree and the repository-under-test tree are the same commit
for an exact-own-tree replay. They are distinct fields in every receipt even
when their values agree. A current-main verifier, a boundary specimen, or a
binary from another historical commit cannot stand in for the subject commit.

For a replay row, use its exact commit and tree and select the environment from
its ordinal:

```console
git worktree add --detach "$checkout" "$commit"
test "$(git -C "$checkout" rev-parse HEAD)" = "$commit"
test "$(git -C "$checkout" rev-parse HEAD^{tree})" = "$tree"
(
  cd "$checkout"
  cargo +"$stable" build --release --locked
  shasum -a 256 target/release/rust-test-isolator
)
```

Record the executable path, hash, build commit/tree, stable identity, subject
commit/tree, and available modes before accepting any default, coverage, or
mutation run. The executable's `--help` must expose the default selector plus
`--coverage`, `--mutate`, `--jobs`, `--fail-fast`, and repeatable
`--function` capabilities expected by that tree.

## Qualified boundary specimens

The removed worktree archives deliberately excluded generated executables, so
no historical binary was accepted merely because an old report named a hash.
Four fresh, recoverable specimens were built with `--release --locked`, two at
each environment's lower and upper boundary. All builds succeeded and all four
help surfaces exposed default, coverage, and mutation modes:

| Ordinal | Commit | Toolchain | Binary SHA-256 |
| ---: | --- | --- | --- |
| 1 | `5567ab1407dcda3b89e224486c96f096d217a5f3` | 1.97.1 | `c4bc5dfb8f85ab2bd73f574e4b9490a4b6dc46d63725930cb8125f59bc7e4eac` |
| 101 | `e58bc9201f5d1442202713d77aebef348b52065a` | 1.97.1 | `afb9726a7d366545f5a932c9ba6398e1891eb767b8dc5b2d0a31292ca6863a08` |
| 102 | `8b588bfc1ef8353a9596a5684fc830e089b61697` | 1.98.0 | `32a0773fc19d0053e6eeacc826c9bd67577dea2e9ff94844298220ff548b9e04` |
| 124 | `20632d1be899adace763373f028f530449b932e2` | 1.98.0 | `6b88483b8d55b136cc74d4334f9b65cbb7e13e1a7df3359cee2719c74f1e0df5` |

The specimens are retained under
`/Users/dkubb/workspace/dkubb/rti-stage11-g06-evidence-20260903-sFVfeA/binaries/`.
They prove the two build recipes at both boundaries. They confer no execution
credit and do not prove that an unbuilt intermediate verifier is identical.

## G07 handoff

G07 can deterministically map all 92 replay rows to available environments:
83 use `stage11-rust-1.97.1` and nine use `stage11-rust-1.98.0`. No row is
environment-blocked at this stage. Any later build or preflight failure must be
recorded against that exact row and reclassified by G07/G08; it must not be
worked around by changing historical source or weakening the pin contract.
