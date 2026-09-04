# G07 Blocker Classification and Replay Queue

This report joins G05's exact missing-evidence cells to G06's qualified
environments. It classifies what is known now; it does not predict that an
unexecuted historical gate will pass. No replay or source repair receives
credit from this report.

## Joined inventory

The input replay list contains 92 exact commit/tree rows and 513 missing local
gate cells. `blockers.tsv` expands every cell once and binds it to its selector,
environment, action owner, reproducible command, cause, required artifact, and
blocked downstream items. Its SHA-256 is
`eaaba3b9e8d6a1d5aa8f4548f350f43759646cdb3f76a1e853d3e768b6912954`.

| Classification | Cells | Disposition |
| --- | ---: | --- |
| Missing authenticated local receipt | 474 | replayable |
| Hosted CI cannot prove an isolated mode | 39 | replayable |
| Incompatible or unavailable pin | 0 | none observed |
| Malformed candidate evidence | 0 | none credited as a gap receipt |
| Failing code | 0 | none observed by completed evidence |
| Coverage hole | 0 | none observed by completed evidence |
| Surviving mutant or timeout | 0 | none observed by completed evidence |
| Absent eligible private provider | 0 | none found by G03/G04 |
| Direct decision blocker | 0 | none required before replay |

All 513 cells are `replayable`; none is silently omitted or called passing.
The 474 first-class cells belong to 79 commits with no authenticated exact
local receipt. Thirteen other commits have accepted exact-head hosted CI for
formatting, Clippy, and the full gate, leaving 39 isolated default, coverage,
and mutation cells. Hosted CI remains nonlocal evidence and is never promoted
to isolated RTI credit.

## Environment and gate availability

All 92 replay rows map to an installed compatible environment:

| Environment | Replay commits | Missing cells |
| --- | ---: | ---: |
| `stage11-rust-1.97.1` | 83 | 480 |
| `stage11-rust-1.98.0` | 9 | 33 |

Every replay commit contains the same historical `justfile`, SHA-256
`8eb1f7e0a52c23e28df071d5ca887959ed033ac472cdf03df562eee90448dee3`,
with `fmt-check`, `lint`, and `ci` recipes. G06 verified both stable
toolchains, the shared nextest/coverage/mutation pins, and locked builds at
both environment boundaries. This establishes a runnable recipe, not a result
for an unexecuted gate.

## Reproducible work unit

Each TSV command expects a new checkout path with no whitespace, created and
bound before the command is copied:

```console
export RTI_REPLAY_CHECKOUT="$(mktemp -d /private/tmp/rti-stage11-replay-XXXXXX)"
git worktree add --detach "$RTI_REPLAY_CHECKOUT" "$commit"
```

The recorded command changes into that checkout first, verifies its exact
commit and tree, then runs the gate. Default, coverage, and mutation commands
build the verifier with the row's stable toolchain from inside the historical
checkout. Their receipts must also record the resulting binary hash. This
prevents Cargo from discovering configuration through the live checkout.

After the work unit is sealed, remove the registered worktree with
`git worktree remove "$RTI_REPLAY_CHECKOUT"`. A failed gate must preserve its
logs and receipt before cleanup. Never edit the historical checkout to make a
gate pass.

## Ordered queue

`priority` is deterministic: ascending historical ordinal, then default, fmt,
Clippy, coverage, mutation, and full CI for that commit. This produces:

- 92 default cells, always before a slower gate on the same commit;
- 79 formatting, 79 Clippy, and 79 full-CI cells;
- 92 coverage and 92 mutation cells;
- no more than four outer RTI jobs, with mutation's inner jobs fixed at one.

The ordering yields the earliest failing historical atom before later
dependents and preserves an incrementally accepted prefix. A failure stops
that commit before its later gates and reclassifies the exact cell as one of:
incompatible pin, failing code, coverage hole, surviving mutant, timeout,
malformed evidence, or direct decision blocker. It reopens G07 and activates
the smallest owning G08 repair or decision; it does not authorize changing the
historical tree, weakening preflight, or claiming later cells passed.

## Downstream disposition

Every row is owned by `G09-exact-own-tree-replay` and blocks item 09 plus its
downstream items 10-16 until an authenticated receipt fills the cell. G08 has
no observed code defect to repair at this checkpoint; its next milestone is a
reviewed no-repair disposition that remains conditional on G09 finding no
failure. G09 then executes this queue and updates the evidence matrix. Any
actual failure supersedes the no-repair disposition and routes back through
G07/G08 before replay continues.
