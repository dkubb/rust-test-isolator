# Stage 11 Aggregate Claims and Selectors

Status: G04 candidate. This report plans the exact claim-to-owner and
claim-to-selector joins. It does not award execution credit, repair missing
own-tree evidence, or declare Stage 11 delivered.

## Result

The committed [claim matrix](claim-matrix.tsv) decomposes Stage 11 acceptance
into 29 atomic claims. Every claim names:

- the production owner responsible for the mechanism;
- exact unit or property regression witnesses;
- one or more selectors from [the selector manifest](selectors.json);
- the required default, coverage, mutation, or full-gate modes;
- the expected contract classes; and
- claims that depend on its result.

All Stage 11 acceptance bullets and the retained candidate-proof, global-span,
and target-span mechanisms have a planned witness. There is no G04
missing-witness blocker. This means only that the plan is complete: G05 must
classify every evidence cell, and G07-G09 must replay or repair missing and
rejected cells before G10 can qualify one frozen tree.

## Selector layers

The selector manifest uses three non-interchangeable layers:

1. `S-*` selectors directly name current production functions. They keep the
   run narrow and preserve exact structured owner identity.
2. `H-*` selectors bind a retained mechanism commit, tree, and parent-to-commit
   range. They are the only planned selectors allowed to claim that historical
   commit's own-tree behavior.
3. `A-CURRENT` is a current preview of the complete parent envelope from
   `ef5db1d` through accepted G03 main `4acc8c5`. G10 must replace its end with
   the exact frozen qualification subject. Aggregate success cannot repair a
   missing historical own-tree cell.

The execution contract is at most four outer RTI jobs and one mutation inner
job. Each Rust-affecting replay runs default first, before the full repository
gate, so the changed code fails fast. Coverage and mutation follow only after
formatting and Clippy are clean. The manifest lists mode flags separately from
selector arguments so one exact selected set can be compared across modes.

## Aggregate-gap comparison

The parent envelope is necessary but not sufficient. A Git range can omit a
function that existed only on an intermediate tree, a removed implementation,
or a current owner whose supporting edit lies outside the range. The matrix
therefore requires all of the following comparisons:

- every mechanism commit has an `H-*` own-tree selector;
- every current mechanism owner occurs in at least one `S-*` selector;
- all 54 preserved migration rows, 66 public observations, and 101
  dependent-private observations enter `S-MIGRATION` through hashable committed
  manifests; and
- `A-CURRENT` is compared with the union of the current and historical
  selections, never treated as that union by assumption.

`S-MIGRATION` expands 67 exact current public targets from
`migration-audit.tsv` and all 101 dependent-private current targets from the
preserved mapping rows in `provider-map.tsv`. Its deterministic split, sort,
and exact-deduplication rule yields 168 targets and is part of the selector
identity. Selecting a private target makes RTI obtain credit through the exact
eligible provider set recorded by G03; the selector does not directly target
all 210 providers or turn their unrelated missing contracts into Stage 11
hardening work. It does not infer reachability from test names or a similarly
named public function, and it does not select every function in the repository.

At G10, the accounting manifest must report four sets: selected by both the
aggregate and explicit selectors, aggregate-only, explicit-current-only, and
historical-only. Any unexplained aggregate-only entry or any required claim
without explicit-current or historical coverage blocks qualification.

## Ownership coverage

The matrix assigns the required surfaces to their concrete layers:

- discovery, structured function identity, contract projection, and mapping
  own namespace and provider claims C01-C15;
- evidence owns schema projection and retained refusal claims C10-C11 and C24;
- the mutation adapter and planner own attribution, equality, span proof,
  execution reuse, cargo-mutants, and non-applicability claims C16-C27;
- process and repository-path owners bind bounded writes and invocation-owned
  artifacts in C22-C23; and
- the pipeline owns collision timing, provider execution, cancellation,
  cleanup, and aggregate qualification in C07-C09, C13-C15, C23-C24, and C29.

Private coverage is intentionally provider-based. `S-PROVIDERS` validates the
mapping mechanism; `S-MIGRATION` selects the exact private targets and binds
their eligible provider relationships through G03's provider map. A direct
private contract, test-only public function, cross-module public function, or
same-named function is not accepted as a substitute.

## Invalidation and next boundary

The planning-base head and tree in `selectors.json` bind the production state
from which this snapshot was authored.
Any renamed owner, altered provider membership, rewritten historical commit,
changed manifest content, or G10 repair invalidates the affected selector and
requires a new exact identity. Documentation-only commits after this snapshot
do not change current production selection, but G10 must still record its exact
subject and prove that assertion rather than inheriting it silently.

G05 may now join G01-G04 by commit, tree, claim, selector, mode, and evidence
receipt. A planned row becomes `accepted` only with exact matching evidence;
otherwise it remains `missing`, `rejected`, or `blocked` and flows to G07.
