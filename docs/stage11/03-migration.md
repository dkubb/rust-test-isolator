# Stage 11 Migration and Provider Reconciliation

Status: G03 candidate. This report reconciles the frozen migration ledger and
the historical public/private mapping observations. It does not discharge the
aggregate mechanism gates, per-commit evidence matrix, or Stage 11 acceptance.

## Result

The audit found no unexplained lost migration leaf or mapping:

- all 54 frozen ledger entries across the 43 numbered families reproduce the
  mandatory 66 unit prefixes with 269 leaves and 62 property prefixes with 143
  leaves;
- all 46 exact binding commits are present, producing 55 commit-to-entry
  associations because some commits discharge several entries and row 14 has
  two binding commits;
- the historical mapper regression contains exactly 167 unique observations:
  66 public mappings and 101 dependent-private mappings;
- all 167 observations are absent from the current exhaustive unmapped set;
- all 101 private observations resolve through one of five exact
  production-active, same-target, same-module public-provider sets; and
- both current contract classes are non-empty for every private provider set.
  Property contracts are required because every set contains at least one
  production public provider with explicit inputs.

The committed [migration audit](migration-audit.tsv) contains one row per
frozen ledger entry. The [provider map](provider-map.tsv) contains all 167
mapping observations plus normalized historical and current members for the
five private provider sets. An `unknown` status would block the affected
preservation claim; neither table contains one.

## Evidence boundary

Three detached exact-tree inventories were reconstructed. Each command used
the commit's own binary and selected the empty tree through `HEAD` in coverage
mode with two outer jobs:

```text
rust-test-isolator --coverage --jobs 2 -- 4b825dc642cb6eb9a060e54bf8d69288fbee4904..HEAD
```

The command intentionally fails closed during whole-invocation contract
mapping. Its first JSONL event retains the exact nextest inventory, while the
human report lists every unmapped production target. No verification task ran,
so these are structural inventory observations, not passing coverage gates.

| Label | Commit | Tree | Toolchain | Tests | Reported / unique unmapped | Raw-log SHA-256 |
| --- | --- | --- | --- | ---: | ---: | --- |
| `pre-7c718a6-empty-tree` | `7c718a6e6a6afa6a5f5ecd6a86a08ad46f982a25` | `50bc076d0ec7be97ad306810177ea5dd2f8908e4` | Rust/Cargo 1.97.1 | 2,702 | 1,375 / 1,373 | `ac7a54e91b70f7006c2c82820f2de288ce3fa1b3742ca2491de713c8571d1879` |
| `v11-9818fc6-empty-tree` | `9818fc68364fb189f9f4c81861b1896fe82f9d5e` | `9270055793f1bb935c2960be90798c124d224853` | Rust/Cargo 1.97.1 | 2,735 | 1,495 / 1,493 | `022e4d5e480df08e92cdbe3f063c6338f0368f03977f47ba4ec9cddf52555046` |
| `current-dcabd240-empty-tree` | `dcabd240a1975a88a4d98ca62197a732f272fd12` | `21f2e4b75d2545afc37efc7f374de84ed9213c3` | Rust/Cargo 1.98.0 | 3,052 | 1,053 / 1,051 | `b0bc4c8661a056f1e649765a39c1053f50664f85f697f04a96174965b18ba1da` |

The two-count difference in every unmapped inventory is target-qualified
duplication of `coverage::<fmt::Display for Error>::fmt` and
`coverage::Branch::uncovered_sides`. Set comparison uses unique structured
renderings consistently; it does not hide a denominator change.

The exact set difference `v11 - pre` is the 167-observation historical
regression. The ledger-derived public target set intersects it in exactly 66
entries; the other 101 are the dependent-private observations. The reverse
difference contains 47 targets changed or removed between snapshots and is not
counted as migration preservation evidence. Intersecting the 167 with the
current unmapped set is empty. The current inventory still reports 1,053
unrelated mapping failures, so this result cannot be cited as an aggregate
all-function PASS.

The current production catalog was projected through RTI's `ModuleIndex`,
cfg-activity evaluation, and `discover::current::inventory` at accepted main.
It includes Cargo target, module, qualified function, visibility,
explicit-input status, and exact unit/property projections. Its SHA-256 is
`bf8c2b3f4944e4dd9c32b6d09dd2b5f76595bf857997ef404fb6cac778687506`;
the metadata input SHA-256 is
`42e7f541093d5e7686cd8af3e994071d888e51a1fe5d64677650c123c30fc819`.
Only records classified `public` by that production catalog enter a private
provider set. Test names are consulted only after eligibility is fixed, so a
test-only public helper cannot become a provider.

## Frozen-leaf reconciliation

For every ledger function, the audit enumerates pre-migration leaves below its
legacy name-only prefix and current leaves below its exact owner-qualified
prefix. It compares within the same function and class, not merely by totals.
Fifty-one entries retain every legacy leaf name directly. Three explained
semantic replacements remain preserved:

- row 2 replaces `refuses_every_standalone_revision` with
  `classifies_head_and_every_generated_standalone_revision`, retaining the
  non-`HEAD` refusal while accepting `HEAD`; two new malformed-range property
  witnesses strengthen the same parser contract;
- row 11 splits the shared `From` unit witness into typed process-error and
  selection-error witnesses. Its property leaf remains under both typed
  projections. The frozen denominator remains one unit plus one property leaf,
  while the current inventory contains two of each; and
- row 20b replaces the former generic-trait-owner collision refusal with
  `resolves_generic_trait_owners_independently`, the intended behavior of the
  later generic identity mechanism.

Those replacements are named in `migration-audit.tsv`; they are not accepted
by equal counts alone. Current leaf counts may exceed the frozen denominator
because later witnesses do not enlarge historical scope.

## Binding boundary

Every ledger entry has its exact commit binding. Rows 11, 28, and 34 bind to
`ceab82d521e6394740cf73b58a796ccb0966fa03`, but this reconciliation does not
convert that binding or current behavior into mechanism-gate credit. G05 must
classify the missing exact-own-tree cells; G07–G09 must replay or repair them
before G10 can make an aggregate claim.

## Provider-map interpretation

`provider-map.tsv` is normalized to avoid repeating large module provider sets:

- `record_kind=mapping` records 66 public and 101 dependent-private
  observations. Public mappings name their own provider. Private mappings
  reference a `provider_set_id`.
- `record_kind=historical-provider` enumerates every unit prefix printed by the
  V11 refusal. The set count and ordered SHA-256 appear in
  `historical_evidence`.
- `record_kind=current-provider` enumerates every current production-active
  public function in the same Cargo target and module, with its unit/property
  projections and current leaf counts.

Private mapping selects the union of eligible public providers' prefixes. An
individual provider may have zero leaves while the validated same-module union
is non-empty; the table records per-provider counts and mapping records contain
union counts. No private target prefix is used as evidence, and no function
discovered only inside `tests` or `proptests` enters the provider catalog.

| Provider set | Private mappings | Historical providers | Current providers | Current unit/property union leaves |
| --- | ---: | ---: | ---: | ---: |
| `S-rust-test-isolator-cargo` | 20 | 20 | 20 | 38 / 50 |
| `S-rust-test-isolator-evidence` | 75 | 55 | 59 | 86 / 22 |
| `S-rust-test-isolator-evidence-json` | 3 | 13 | 13 | 1 / 1 |
| `S-rust-test-isolator-model-selector` | 1 | 37 | 37 | 20 / 6 |
| `S-rust-test-isolator-model-task` | 2 | 81 | 81 | 27 / 8 |

Provider-set membership may change when production APIs change; the table
lists both snapshots instead of asserting false member-for-member identity.
Preservation means the historical private target still exists, the current set
comes only from eligible production public functions, both required class
unions are non-empty, and the target is absent from the exhaustive current
unmapped report.

## Reproduction and portable identities

The generated committed tables have these candidate hashes:

- `migration-audit.tsv`:
  `f5a4a3a4f34fd241cb9731425abd6d3ea6e44f105a85f4ecaac02f5776ec26e1`;
- `provider-map.tsv`:
  `8b28d52914e4fad277c1d58b71c59439e1d5d4942ad37c7dd64d6ec0aaecf15c`.

Reproduction requires detached worktrees at the three identities, each
commit's compatible pinned toolchain, a locked build, and the exact selector
above. Hash the raw log before extracting its first JSONL event. Compare unique
failure targets, then join the 66 ledger-derived public targets. Generate the
current provider catalog through RTI's production discovery pipeline under the
accepted build configuration; do not parse tests to infer visibility. Finally,
require every table status to be known and preserved. Raw machine paths are
recovery locators only; committed commit/tree/log/catalog hashes are the
portable boundary.
