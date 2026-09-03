# Stage 11 Evidence Recovery

Status: G02 candidate. This report authenticates and classifies the located
evidence. It does not fill the G05 evidence matrix, repair a failed claim, or
claim Stage 11 delivery.

## Scope

The independently audited cleanup archive identifies 120 surviving top-level
evidence files for the three retained Stage 11 publication lanes:

- 17 files for external mutation candidate-set proof commit `27d49dc`;
- 62 files for global captured-span proof commit `5020aa7`;
- 41 files for target-span execution commit `92050f4` and documentation commit
  `d5066c0`.

`evidence-index.tsv` lists every one of those 120 files exactly once. It records
the source archive, member path, SHA-256, byte size, bound identity and run ID
when available, artifact kind, disposition, and reason. The inventory includes
passing, failed, interrupted, superseded, supporting, and uncredited artifacts.
It does not select only the convenient results.

The durable extraction used for this audit is
`/Users/dkubb/workspace/dkubb/rti-stage11-g02-evidence-20260903-mHP46I`.
That path is a recovery locator, not portable proof. The committed hashes and
the source tarball hashes below are the portable identity boundary.

## Source authentication

The 2026-09-03 archive was independently compared with the 120 live files
before cleanup: 17 + 62 + 41 files, zero byte mismatches. G02 re-extracted the
same three tarballs and independently hashed every member. The resulting 120
rows and counts reproduce the recovery audit.

| Source | SHA-256 | Result |
| --- | --- | --- |
| Candidate-proof evidence tarball | `ae7798af088fed2c4ce6679edbb94623e0cdd22ed3f71d43598eafaf626f6917` | 17 members extracted |
| Global-span evidence tarball | `d0385abff7ec8fb72e823a5475431e0fbfe263bf61b757d7eb7829d42fdb7f52` | 62 members extracted |
| Target-span/docs evidence tarball | `2b97d77b3b6a59781bf2cef088dd56519d9e0f54e3c82ceb5fe2c8118e266614` | 41 members extracted |
| Final archive index | `9ce304a0413bd4913135e8d405f01f01e91bafe0739e6beee7bb825b86429643` | branch/worktree locators parsed |
| Recovery supplement | `6ddab2fe1abdd5a5d1c6957ec1c4a48bd0ddfd2d7194c36bd7ba807c398fbed8` | recovery boundaries retained |
| Independent recovery audit | `cfe409628aa9cc43fb86433968a6be9d6b1110fb78072c64a84c0cd238a5759f` | PASS, zero recovery gaps |
| Queue execution record | `ba3e0c94e46a6c190cfa7b225f1c000584a84d8714ee48061772834f71a87f7d` | candidate/run chronology parsed |
| Candidate-proof checkpoint | `35c803564c224f3a20495cb932d7a6d4c4eeb4cf1287abd16da4a84b788732e2` | PR 22 identities authenticated |

The archive's broader recovery payload also re-hashed to its recorded values:
`raw-git-state.tar.gz` is
`6d3c3f7c338c2b2319f46b7368a3b2ad9c0dec4199e2a7a1b9cfb3f580a09195`,
`object-bundle.pack` is
`b1babc2547f959e3382d8a1dc472178e0b2be5d4ed9dca5960797447384d71fb`,
and `accepted-main.bundle` is
`a9171cf95feb9982213cc9c55da699001f1ed5000ca4c421a1f97d25d5fb9d7f`.
Those files prove recoverability and Git identity; they are not themselves
gate receipts.
The older 2026-09-01 archive contains no ignored-evidence tarballs and predates
the final retained heads, so it remains branch/worktree recovery provenance
rather than a duplicate evidence source.

G00 and G01 happened after the frozen historical endpoint and are therefore
not counted in the 120-file recovered payload. Their final external receipts
remain separately authenticated: G00 `ACCEPTED.md` is
`3b6eb29daa8e3202d43d84ebf2c5a963a204596c15c77e07b57c5a4bcf5553c0`
and final review is
`33b4278e200c406e3f31e984a7f25b6e0150915a716c07290cf3ec111bedd7a4`;
G01 `G01-ACCEPTED.md` is
`7f73df1b407db2a68b33692b60f1945525fd33c5552b00fcbe56e74bba8dcde9`
and final review is
`efb1e802ec51ac6e0eac4278520061eb3a8818486672aacbf849a1ea1b6d344b`.
Superseded candidate receipts remain in those external group directories and
are not reclassified as historical Stage 11 code evidence.

## Classification rules

The dispositions in `evidence-index.tsv` have deliberately narrow meanings:

- `accepted`: the artifact is bound to an exact retained identity and records
  a passing/stable gate, exact review, or exact-head hosted result. Later groups
  must still decide which claim cell, if any, it satisfies.
- `rejected`: the invocation or gate failed, was interrupted, had refused
  postflight, or used an invalid command. It is retained as negative evidence
  and supplies no PASS credit.
- `superseded`: the artifact passed or reviewed a candidate later replaced by
  a different tree. It remains historical evidence for that exact identity but
  cannot be relabelled as evidence for the replacement.
- `supporting`: the file supplies a focused check, coverage snapshot, draft, or
  other context but is not a standalone gate receipt.
- `uncredited`: the file is empty, unbound, or a draft patch and cannot establish
  an exact outcome.

The inventory contains 37 `accepted`, 12 `rejected`, 23 `superseded`, 37
`supporting`, and 11 `uncredited` files. These are artifact counts, not commit,
claim, test, or function counts.

## Exact accepted identities

The following evidence families have current exact bindings. Acceptance here
means only that the artifact itself is authentic and passed for the stated
identity.

| Identity | Authenticated local evidence | Hosted evidence |
| --- | --- | --- |
| `27d49dc9973a78faae046df51bcdf436a4ddefef` | Default `2794edaf...` 9/9; coverage `0c4e97a7...` 18/18; mutation `3dd30608...` 18/18; full gate; exact review | PR 22 run `33670539283` passed at the exact head |
| `5020aa789ac7856c301fc579b442b2cf65d06384` | Default `4d73d59b...` 21/21; coverage `72bb8909...` 42/42; mutation `6c1f51b3...` 42/42; focused default/coverage, full gate, exact review and evidence audit | PR 23 run `33696100588` passed at the exact head |
| `92050f40295ab2f9b9da51e3858872a38d70c5f3` | Default `b520f5a9...` 10/10; coverage `223815a3...` 20/20; mutation `7b1da03b...` 20/20; full gate and exact reviews | PR 24 run `33702278365` passed at the exact head |
| `d5066c0e7fb811e10830f93631de3d8364402494` | Default, coverage, and mutation reported stable zero-task `empty_selection`; full gate and exact reviews | PR 25 run `33703368985` passed at the exact head |
| `3d76cca1ef14bdb0f97d7794fa752f8e7a385bf5` | Foundation full gate only | no paired hosted-watch file in the payload |

GitHub was re-queried during G02. All four listed pull-request runs remain
`completed/success` and report the exact candidate SHA. PRs 22–25 remain merged
with heads `27d49dc`, `5020aa7`, `92050f4`, and `d5066c0`, respectively.
Post-merge main runs `33696930250` at `13f6470` and `33703970882` at `20632d1`
also remain successful. Hosted success does not replace isolated-mode evidence.

The checkpoint records binary hashes for the accepted code candidates, but the
executables themselves were deliberately excluded from the cleanup archive:
`c72056d571f0c20467823a726f16aef57fbafe94b93e49cb15b4572fdbddcdfe`
for `27d49dc`,
`8a3b30c24cc0f69b32ae6fbf36f529460952ad4367a80056a5dd9a655a7d3393`
for `5020aa7`, and
`00bf7b296e30519bb580ef6b196d508bdaa9590774d53e3b9c972bc9006ea9de`
for `92050f4`. G06 must qualify any rebuild before a later run can claim that
binary identity.

## Rejected and superseded evidence

All rejected files remain in the index. The principal failures are:

- candidate `1415423` default was interrupted with refused postflight;
- candidate `952eab1` coverage was deliberately interrupted for review fixes;
- the initial candidate-proof Clippy run found three errors;
- `c199a22` failed before planning because two targets lacked unit contracts;
- `ea9ef83` coverage was interrupted after missing property paths were found;
- `517c8a9` full and tail coverage exposed uncovered ownership/cancellation
  paths and refused postflight;
- `20cbc65` focused coverage exposed the completed-listing presentation gap;
- `global-span-rti-mutation-v4.log` used rejected `--mutation`; the accepted
  rerun used `--mutate` and is a separate file;
- suffix preparatory Clippy exceeded the line limit;
- `931396e` passed its isolated modes but its full coverage gate found one
  uncovered function/line and two regions.

The 23 superseded files remain tied to `952eab1`, `ea9ef83`, `517c8a9`,
`20cbc65`, or `931396e` where an exact binding exists. They do not qualify
their eventual replacements. Passing focused checks without a recoverable
exact identity are `supporting`, not silently upgraded to accepted.

## Missing and inaccessible evidence

The following gaps are explicit:

- generated executables and build caches were not archived; recorded binary
  hashes are provenance, not currently recoverable bytes;
- eight empty build logs contain no identity or output and receive no credit;
- three draft patches are preserved source context, not execution evidence;
- raw coverage summaries do not self-authenticate a commit and are supporting
  only when paired with an exact full-gate record;
- the already-missing `rti-span-factor-process` worktree retained its admin
  index and Git objects, but historical unstaged or untracked bytes that were
  absent before capture remain unknowable;
- the 120-file payload is concentrated on the final four retained publication
  atoms. It does not prove that every Rust-affecting row in the 124-commit G01
  range has every required own-tree receipt.

G05 must join these artifacts to exact commits, selectors, modes, and claims.
G06 must qualify reproducible binaries and environments. Missing cells then
flow through G07 and, if necessary, G08/G09. G02 is complete when this truthful
inventory is reviewed and merged, even though the acceptance claims remain
unratified.

## Reproduction

Verify the three tarballs, list their members, extract them into a new empty
directory, and compare each extracted member with `evidence-index.tsv`:

```sh
shasum -a 256 <ignored-evidence.tar.gz>
tar -tzf <ignored-evidence.tar.gz>
tar -xzf <ignored-evidence.tar.gz> -C <new-empty-directory>
shasum -a 256 <extracted-member>
stat -f %z <extracted-member>
```

For RTI JSONL logs, select the final `run_summary` event and compare `head`,
`run_id`, `mode`, `verdict`, `termination`, `postflight.state`, and
`task_count` with the index disposition. Then query the hosted runs and require
`completed/success` at the same exact head. Do not infer success from a file
name, an empty log, or a later passing tree.
