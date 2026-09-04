# G08 Closure Repair Disposition

G07 found no observed source defect, incompatible environment, or decision
blocker. G08 therefore activates no repair and makes no source change. This is
a reviewed scheduling disposition, not evidence that any unexecuted historical
gate will pass.

## Inputs and scope

The disposition is bound to these accepted inputs:

- G07 merge `bf7593b07cf1fe16ae47ea4f1628bcf71ce1f13f`, tree
  `d82e3bb4fa827bc99ba701976ec21deaa55f8eac`;
- `blockers.tsv`, SHA-256
  `eaaba3b9e8d6a1d5aa8f4548f350f43759646cdb3f76a1e853d3e768b6912954`;
- 513 missing-log cells across 92 exact commit/tree rows, all classified
  replayable; and
- zero observed failing-code, coverage-hole, surviving-mutant, timeout,
  incompatible-pin, absent-provider, or direct-decision blockers.

The accepted G07 receipt is outside the repository at
`/Users/dkubb/workspace/dkubb/rti-stage11-g07-evidence-20260903-QKMamv/`
`G07-ACCEPTED.md`, SHA-256
`5df7b2da71f8b0b90d8af9008a307fd2e615cba5ad7770e15304712c51a49a2b`.
The path is a local evidence locator; the merge, tree, manifest hash, pull
request, and hosted runs in that receipt provide the portable identity.

## Audit questions

| Question | Answer | Consequence |
| --- | --- | --- |
| Is a known current source defect blocking replay? | No | Do not create a speculative repair. |
| Is a historical environment unavailable? | No | Replay with the G06-qualified environment. |
| Is a policy decision required before replay? | No | G09 may start after this disposition is accepted. |
| Does missing evidence prove a gate passed? | No | All 513 cells remain missing until G09 authenticates them. |
| Can a current repair retroactively pass a historical tree? | No | Preserve failures as exact-tree evidence and escalate the acceptance claim if necessary. |

## Disposition

At the original checkpoint, `repairs.tsv` contained one control row,
`G08-NONE`. Its `not-activated` status truthfully records that no repair branch,
rejected commit, replacement commit, test change, or evidence invalidation
existed then. It does not encode a synthetic repair atom.

G09 owns the next action: replay the ordered cells from `blockers.tsv` against
their exact historical commit and tree. It must run default RTI before the
slower gates for each commit, stop at the first failure on that commit, and
preserve the rejected receipt.

## Reopening rule

Any exact-own-tree G09 failure immediately supersedes `G08-NONE` for the
affected cell and reopens G07/G08. Classify the observed failure, determine its
smallest current owning atom, and either:

1. create one isolated repair branch with its necessary tests, then qualify,
   independently review, and merge it before replay continues; or
2. stop the affected historical acceptance claim for a direct policy decision
   when exact historical acceptance is impossible.

Never amend historical main, substitute current-tree evidence for a failing
historical tree, weaken preflight, or mark later cells accepted after a failed
prerequisite. After every activated repair, append a row to `repairs.tsv` that
links the rejected receipt, accepted replacement, affected cells, and all
invalidated downstream evidence.

## Exit decision

There is no unresolved in-scope repair at this checkpoint. G08 may be accepted
as a no-repair disposition, after independent review and its own delivery
gates. G09 remains blocked until that acceptance; its replay results retain
authority to reopen this disposition.

## Subsequent G08a activation

G09 exercised that authority on its first default cell. Historical RTI refused
the manifest's full-hash head endpoint before planning and requires literal
`HEAD`. The exact detached commit/tree preflight had already bound `HEAD`, and a
corrected proof run completed with stable postflight after changing only that
spelling.

`repairs.tsv` now appends `G08a-selector-spelling`. This is a 276-command
documentation repair across the default, coverage, and mutation cells, not a
Rust source repair and not retroactive G09 credit. The rejected attempt and all
later gates remain unaccepted. G09 resumes only after G08a is independently
reviewed, merged, and accepted on main.
