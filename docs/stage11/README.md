# Stage 11 Closure Progress

This ledger separates merged reports from satisfied acceptance claims. A report
can merge while recording missing, rejected, or blocked evidence.

Remaining work follows the [current-main policy](../STAGE_11_CLOSURE.md#current-work-policy--2026-09-05)
and canonical [development protocol](../../README.md#development). The rows
below preserve historical checkpoints, including then-pending G08a/G09 states;
they are not an instruction to resume the historical replay queue or credit its
missing cells. Current exhaustive qualification and final ledger reconciliation
remain unfinished.

| Group | Item(s) | Report status | Claim status | PR | Head | Merge | Evidence manifest | Blocked by |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| G00 | — | accepted | not a Stage 11 claim | [#26](https://github.com/dkubb/rust-test-isolator/pull/26) | `9f87437` | `676444b` | external accepted receipt | — |
| G01 | 01 | accepted | inventory complete | [#27](https://github.com/dkubb/rust-test-isolator/pull/27) | `8d629e8` | `244ab77` | `baseline.json`, `range.tsv`; external accepted receipt | — |
| G02 | 02 | accepted | inventory complete; evidence claims unratified | [#28](https://github.com/dkubb/rust-test-isolator/pull/28) | `aeaaeb7` | `dcabd24` | `02-evidence.md`, `evidence-index.tsv`; external accepted receipt | — |
| G03 | 03 | accepted | reconciliation complete; aggregate claims unratified | [#29](https://github.com/dkubb/rust-test-isolator/pull/29) | `71cfc55` | `4acc8c5` | `03-migration.md`, `migration-audit.tsv`, `provider-map.tsv`; external accepted receipt | — |
| G04 | 04 | accepted | claims and selectors planned; execution credit unratified | [#30](https://github.com/dkubb/rust-test-isolator/pull/30) | `33739c3` | `0fbfb20` | `04-claims.md`, `claim-matrix.tsv`, `selectors.json`; external accepted receipt | — |
| G05 | 05 | accepted | 57 of 570 local cells accepted; 513 missing | [#31](https://github.com/dkubb/rust-test-isolator/pull/31) | `5cf5f28` | `ce01bb7` | `05-gaps.md`, `commit-evidence.tsv`, `replay-list.tsv`; external accepted receipt | — |
| G06 | 06 | accepted | two environments available; 92 replay rows mapped | [#32](https://github.com/dkubb/rust-test-isolator/pull/32) | `3765e73` | `6ae0b66` | `06-environments.md`, `environments.json`; external accepted receipt | — |
| G07 | 07 | accepted | 513 missing cells classified replayable; zero direct blockers | [#33](https://github.com/dkubb/rust-test-isolator/pull/33) | `4209406` | `bf7593b` | `07-blockers.md`, `blockers.tsv`; external accepted receipt | — |
| G08 | 08 | accepted | report accepted; claim reopened by first G09 selector refusal | [#34](https://github.com/dkubb/rust-test-isolator/pull/34) | `651decd` | `41a890c` | `08-repairs.md`, `repairs.tsv`; external accepted receipt | G08a |
| G08a | 08 | candidate | replace 276 refused RTI command endpoint spellings; no source change | pending | pending | pending | updated `07-blockers.md`, `08-repairs.md`, `blockers.tsv`, `repairs.tsv`; rejected G09 receipt | local gates, review, hosted CI |
| G09 | 09 | planned | first default attempt rejected before planning; zero new cells accepted | — | — | — | rejected G09-001 receipt | G08a |
| G10 | 10–12 | planned | planned | — | — | — | — | G03, G04, G05, G09 |
| G11 | 13–16 | planned | planned | — | — | — | — | G10 |

See [the closure plan](../STAGE_11_CLOSURE.md) for exit criteria, scheduling,
invalidation, and evidence rules.
