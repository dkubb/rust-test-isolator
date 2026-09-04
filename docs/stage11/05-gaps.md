# Stage 11 Exact-Commit Evidence Gaps

Status: G05 candidate. This report classifies authenticated evidence; it does
not execute missing gates, qualify replay environments, or claim Stage 11
delivery.

## Result

The fixed G01 envelope contains 124 retained rows. The committed
[evidence matrix](commit-evidence.tsv) accounts for the 95 Rust-affecting,
non-merge atoms that require exact-own-tree local gates:

- 95 Rust-affecting non-merge atoms are matrix subjects;
- 9 Rust-affecting merge commits are integration carriers, not new source
  atoms;
- 20 non-Rust rows require no Rust own-tree cells, including one documentation
  merge; and
- those disjoint classifications account for all 124 retained rows.

Each atom has six required local cells: default RTI, formatting, Clippy,
coverage RTI, mutation RTI, and the full repository gate. Of 570 cells, 57 are
`accepted` and 513 are `missing`. No required cell is marked `rejected` or
`blocked`: the archived failures belong to superseded candidates outside the
retained atom set, while G06 has not yet established an environment blocker.

Only three atoms have complete authenticated local evidence:

| Ordinal | Commit | Default / coverage / mutation runs |
| ---: | --- | --- |
| 117 | `27d49dc` | `2794edaf` / `0c4e97a7` / `3dd30608` |
| 119 | `5020aa7` | `4d73d59b` / `72bb8909` / `6c1f51b3` |
| 121 | `92050f4` | `b520f5a9` / `223815a3` / `7b1da03b` |

The matrix cites each accepted local artifact by archive, member path,
SHA-256, and run ID where applicable. It uses the complete 21/21 and 42/42
global-span receipts for `5020aa7`, not its narrower repair-only checks.

## Hosted evidence boundary

GitHub retains exact successful CI runs for 16 atom heads: ordinals 87–92,
102, 105, 107, 109, 111, 113, 115, 117, 119, and 121. Their exact run IDs are
recorded in `hosted_ci_evidence`. Because the repository workflow separately
runs formatting, Clippy, tests, coverage, dependency audit, documentation lint,
and the clean-tree check, an exact successful hosted run fills that atom's
formatting, Clippy, and full-gate cells.

Hosted success does not fill default, isolated coverage, or isolated mutation
cells. Thirteen hosted heads therefore still lack those three isolated modes.
The three fully evidenced atoms above have both authenticated local receipts
and exact hosted success.

`independent_review_evidence` and `hosted_ci_evidence` are provenance columns,
not additional per-commit local gate requirements. Three retained atoms have
authenticated independent reviews and 16 have exact hosted CI. Stage 11 still
requires the later G10 completeness review and G11 delivery-head hosted CI;
those stage-wide claims remain missing rather than being multiplied into 95
retrospective per-atom publication requirements.

## Smallest replay list

The committed [replay list](replay-list.tsv) coalesces missing local cells by
exact commit and tree:

- 79 atoms lack all six local gates;
- 13 atoms have exact hosted formatting, Clippy, and full-gate evidence but
  lack default, coverage, and mutation RTI; and
- 3 atoms require no local replay.

The result is 92 unique commit/tree rows and 513 missing local cells. No two
subject atoms share a tree, so no row can be removed by exact-tree reuse. Each
selector is the atom's recorded first-parent-to-commit range. G09 must run
default RTI before the expensive gates, then formatting and Clippy, coverage,
mutation, and the full gate as listed. A later current-tree run cannot fill a
historical exact-own-tree cell.

This is minimal relative to authenticated evidence, not a direction to start
92 unqualified environments in parallel. G06 first identifies compatible
toolchains and binaries. G07 then changes an individual `missing` cell to
`blocked` only when a concrete environment or execution refusal is known.

## Rejected and superseded evidence

The G02 inventory retains 12 rejected and 23 superseded artifacts. Their
identities (`1415423`, `952eab1`, `ea9ef83`, `517c8a9`, `20cbc65`, `931396e`,
and related candidates) are not among the 95 retained atom heads. They remain
negative historical evidence and cannot be attached to a retained atom merely
because later code has similar content.

The documentation-only `d5066c0` receipts are also outside the Rust atom
matrix. Their stable zero-task selections are truthful documentation evidence,
not default, coverage, or mutation credit for `92050f4` or any other Rust tree.

## Stage-wide claim status

| Claim scope | Status | Boundary / next owner |
| --- | --- | --- |
| Fixed range and identities | `accepted` | G01 records all 124 rows. |
| Recovered artifact inventory | `accepted` | G02 authenticates artifacts, not their claim cells. |
| Migration and provider reconciliation | `accepted` | G03 proves structural preservation; execution modes remain separate. |
| Aggregate claims and selectors | `accepted` | G04 plans 29 claims and exact selectors without execution credit. |
| Per-commit local gates | `missing` | 57 of 570 accepted; 513 flow through G06–G09. |
| Aggregate default, coverage, mutation | `missing` | G10 freezes and executes one qualified code subject. |
| Frozen-subject full gate | `missing` | G10 follows successful aggregate modes. |
| Independent completeness review | `missing` | G10 audits the complete Stage 11 claim. |
| Delivery-head hosted CI and accepted main | `missing` | G11 publishes and verifies final delivery. |

## Reproduction

Join `range.tsv` rows where `rust_affecting=true` and `classifications` does
not contain `merge` to `evidence-index.tsv` by exact commit identity. Accept
only artifacts whose disposition is `accepted` and whose kind matches the
cell. Prefer the complete accepted run over a focused repair receipt. Then join
the repository's retained GitHub CI runs by exact `headSha`; require completed
success before using one for formatting, Clippy, full-gate, or hosted
provenance. Every unmatched required local cell is `missing` until an actual
run or G06 blocker supplies stronger evidence.

The generated files have these candidate hashes:

- `commit-evidence.tsv`:
  `9c4a40ded2172f24f52520c7f3d2210fbf3d9d52d2cb94802c6cffb4f8f8ac86`;
- `replay-list.tsv`:
  `ebf3fefc91ab945a4595b3bda0668b6d6587ffb8f8f281dfc3bed441d262f61d`.

G05 exits with every required atom/cell explicitly classified and no
unaccounted commit. It intentionally exits with missing evidence; G07–G09 own
the disposition and replay of those gaps.
