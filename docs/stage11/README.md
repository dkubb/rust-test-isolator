# Stage 11 Closure Progress

This ledger separates merged reports from satisfied acceptance claims. A report
can merge while recording missing, rejected, or blocked evidence.

| Group | Item(s) | Report status | Claim status | PR | Head | Merge | Evidence manifest | Blocked by |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| G00 | — | accepted | not a Stage 11 claim | [#26](https://github.com/dkubb/rust-test-isolator/pull/26) | `9f87437` | `676444b` | external accepted receipt | — |
| G01 | 01 | candidate | candidate | pending | pending | pending | `baseline.json`, `range.tsv` | refreshed local gates, review, hosted CI |
| G02 | 02 | planned | planned | — | — | — | — | G01 |
| G03 | 03 | planned | planned | — | — | — | — | G01 |
| G04 | 04 | planned | planned | — | — | — | — | G01 |
| G05 | 05 | planned | planned | — | — | — | — | G02, G03, G04 |
| G06 | 06 | planned | planned | — | — | — | — | G01 |
| G07 | 07 | planned | planned | — | — | — | — | G05, G06 |
| G08 | 08 | planned | planned | — | — | — | — | G07 |
| G09 | 09 | planned | planned | — | — | — | — | G07, G08 |
| G10 | 10–12 | planned | planned | — | — | — | — | G03, G04, G05, G09 |
| G11 | 13–16 | planned | planned | — | — | — | — | G10 |

See [the closure plan](../STAGE_11_CLOSURE.md) for exit criteria, scheduling,
invalidation, and evidence rules.
