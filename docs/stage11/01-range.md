# Stage 11 Retained Range

Status: G01 accepted through PR 27 and merge `244ab77`. This report classifies
history; it does not claim that Stage 11 gates passed.

## Frozen identities

Accepted local and remote `main` were both
`20632d1be899adace763373f028f530449b932e2`, tree
`c1f5c9b6565218f7f2d08b88d5805b6c6818e337`, when execution began at
2026-09-03T16:57:23Z. Exact-head hosted CI run
[33703970882](https://github.com/dkubb/rust-test-isolator/actions/runs/33703970882)
had passed, and GitHub reported no open pull requests.

The fixed historical inventory envelope is
`ef5db1dd6ceae072db12d17f054475b485182282..20632d1be899adace763373f028f530449b932e2`.
Its start is exclusive, its end is inclusive, and `range.tsv` lists all 124
commits using `git rev-list --reverse --topo-order`. The G01 execution branch
started from the end commit. Those historical and execution identities are
separate in `baseline.json`; later report commits do not enlarge the envelope.

Before G01 publication, accepted G00 added only the repository PR template.
G01 took its one final base refresh onto merge
`676444b2337b29471b6401b24ec2e2bc0cd8fc28`, tree
`7bcb054ec7e9959a0328bb9357150fd946fb4936`, after exact-head and post-merge
CI passed. `baseline.json` records this publication base separately. The fixed
historical endpoint and its 124 entries remain unchanged.

G01 candidate `8d629e838d85d3266772a6eee3887e8293828a33` passed exact-head
CI run `33802918737`, independent review, and merged through PR 27 as
`244ab7745f3169385505cbadb360150d953166e2`. The merge tree exactly matched
the reviewed candidate tree. Post-merge main CI run `33803719176` passed.

## Classification

Every retained entry has one or more explicit classifications:

- `mechanism`: one of the seven retained Stage 11 mechanism anchors;
- `migration`: one of the 46 exact migration-ledger bindings;
- `support`: test infrastructure, CI, toolchain, fixture, or structural support;
- `hardening`: a non-ledger Rust correction or regression contract;
- `documentation`: a README or `docs/` change;
- `merge`: an integration commit, retained without counting its patch as a
  second source atom.

`rust_affecting` includes Rust sources, Rust fixtures, Cargo manifests,
toolchain/configuration files, and property-regression fixtures.
`qualification_affecting` additionally includes hosted-CI workflow changes.
Changed paths are the union of per-parent merge diffs where applicable.

All 124 entries remain in the inventory. None is excluded in G01. Later groups
may determine that a particular gate is inapplicable, already evidenced,
missing, rejected, or blocked, but they must do so per claim and identity rather
than deleting the entry from this range.

## Ledger verification

All 46 exact bindings in [STAGE_11_MIGRATION.md](../STAGE_11_MIGRATION.md) are
ancestors of the frozen end commit. Each recorded tree equals the Git object
tree for its commit. These structural checks authenticate identity only; they
do not prove that default, coverage, mutation, full-repository, review, or
hosted gates ran.

The ledger denominators remain 128 prefixes (66 unit and 62 property) and 412
legacy leaves (269 unit and 143 property). The separately observed 66 public
and 101 dependent-private mappings are not added to or substituted for those
counts. G02 must authenticate their source evidence and G03 must reconcile
them.

## Reproduction

From a repository containing the frozen objects:

```sh
git rev-list --reverse --topo-order \
  ef5db1dd6ceae072db12d17f054475b485182282..\
20632d1be899adace763373f028f530449b932e2
git show -s --format='%H%x09%T%x09%P%x09%s' <commit>
git diff-tree --no-commit-id --name-only -r -m <commit>
git merge-base --is-ancestor <ledger-commit> \
  20632d1be899adace763373f028f530449b932e2
```

Compare the ordered identities, trees, parents, subjects, and changed-path
unions with `range.tsv`. Before comparing the `parents` column, replace the
spaces emitted by `%P` with commas; the TSV uses commas so each field remains
free of spaces introduced solely as list separators. Compare machine-readable
baselines and denominators with `baseline.json`. The durable raw evidence
directory for this run is recorded there as a local recovery locator; that
path alone is not portable proof.
