# Stage 11 Contract Migration Ledger

This ledger freezes the mandatory pre-Stage 11 contract surface. It makes the
migration denominator in [PLAN.md](PLAN.md) reproducible and separates legacy
contract preservation from new coverage added during migration.

Each prefix count is one exact unit or property contract namespace. Each leaf
count is a test function that existed before the owner-qualified namespace
migration. New witnesses added while closing coverage gaps do not increase the
legacy denominator.

Status has the following meaning:

- `preserved`: every listed prefix and legacy leaf has moved to its exact owner
  namespace and passes focused coverage and mutation;
- `pending`: the legacy contracts have not yet been migrated.

| # | Source | Owner or trait owner | Functions | Unit prefixes | Unit leaves | Property prefixes | Property leaves | Status |
| -: | --- | --- | --- | -: | -: | -: | -: | --- |
| 1 | `fixture-harness/src/scratch.rs` | `Repo` | `init` | 1 | 1 | 0 | 0 | preserved |
| 2 | `fixture-harness/src/selector.rs` | `Selector` | `parse` | 1 | 8 | 1 | 6 | preserved |
| 3 | `fixture-harness/src/workspace.rs` | `Workspace` | `materialize`, `materialize_member_workspace` | 2 | 2 | 0 | 0 | preserved |
| 4 | `src/adapters/coverage.rs` | `Context` | `environment`, `is_disjoint_from`, `report_directory`, `report_path`, `target_directory` | 5 | 7 | 5 | 8 | preserved |
| 5 | `src/adapters/coverage.rs` | `CoverageExecution` | `after_tree`, `input`, `plan` | 3 | 3 | 3 | 3 | preserved |
| 6 | `src/adapters/coverage.rs` | `CoverageRunner` | `reports` | 1 | 3 | 1 | 1 | preserved |
| 7 | `src/adapters/coverage.rs` | `CoverageRunner` / `TaskRunner` | `run` | 1 | 2 | 1 | 1 | preserved |
| 8 | `src/adapters/coverage.rs` | `Error` | `class`, `into_child_result` | 2 | 7 | 2 | 2 | preserved |
| 9 | `src/adapters/coverage.rs` | `Error` / `error::Error` | `source` | 1 | 3 | 1 | 1 | preserved |
| 10 | `src/adapters/coverage.rs` | `Error` / `fmt::Display` | `fmt` | 1 | 6 | 1 | 1 | preserved |
| 11 | `src/adapters/coverage.rs` | `Error` / `From` | `from` | 1 | 1 | 1 | 1 | preserved |
| 12 | `src/adapters/coverage.rs` | `TaskReport` | `command`, `path` | 2 | 2 | 2 | 2 | preserved |
| 13 | `src/adapters/mutation.rs` | `Analysis` | `terminal` | 1 | 1 | 1 | 1 | preserved |
| 14 | `src/adapters/mutation.rs` | `Selection` | `global_proof`, `global_regex` | 2 | 2 | 2 | 2 | preserved |
| 15 | `src/adapters/mutation.rs` | `TargetSelections` | `require_executor` | 1 | 1 | 1 | 1 | preserved |
| 16 | `src/adapters/mutation.rs` | `TaskReport` | `human` | 1 | 1 | 1 | 1 | preserved |
| 17 | `src/cargo.rs` | `ModuleIndex` | `from_sources` | 1 | 38 | 1 | 50 | preserved |
| 18 | `src/contracts/selection.rs` | `Error` | `class`, `remedy` | 2 | 2 | 2 | 2 | preserved |
| 19 | `src/contracts/selection.rs` | `Error` / `fmt::Display` | `fmt` | 1 | 1 | 1 | 1 | preserved |
| 20a | `src/discover/current.rs` | `CurrentFunctions` | `module_functions` | 1 | 1 | 1 | 1 | preserved |
| 20b | `src/discover/current.rs` | `CurrentFunctions` | `resolve` | 1 | 12 | 1 | 4 | preserved |
| 21a | `src/discover/current.rs` | `Error` | `class` | 1 | 1 | 1 | 1 | preserved |
| 21b | `src/discover/current.rs` | `Error` | `into_source_projection` | 1 | 4 | 1 | 1 | preserved |
| 22 | `src/discover/current.rs` | `Error` / `error::Error` | `source` | 1 | 1 | 1 | 1 | preserved |
| 23 | `src/discover/current.rs` | `Error` / `fmt::Display` | `fmt` | 1 | 1 | 1 | 1 | preserved |
| 24 | `src/evidence.rs` | `PlanlessChildStage` | `child_planless_stage` | 1 | 1 | 1 | 1 | preserved |
| 25 | `src/evidence.rs` | `PlanlessFailure` | `child_refusal` | 1 | 1 | 1 | 1 | preserved |
| 26 | `src/evidence.rs` | `PlanlessGitStage` | `planless` | 1 | 1 | 1 | 1 | preserved |
| 27 | `src/evidence.rs` | `Run` | `events` | 1 | 48 | 1 | 2 | preserved |
| 28 | `src/evidence.rs` | `SchemaVersion` | `number`, `parse` | 2 | 16 | 2 | 3 | preserved |
| 29 | `src/evidence/json.rs` | `Key` / `From` | `from` | 1 | 1 | 1 | 1 | preserved |
| 30 | `src/failure.rs` | `ExitStatus` | `of` | 1 | 9 | 1 | 1 | preserved |
| 31 | `src/model/selection.rs` | `Error` / `error::Error` | `source` | 1 | 1 | 1 | 1 | preserved |
| 32 | `src/model/selection.rs` | `Error` / `fmt::Display` | `fmt` | 1 | 1 | 1 | 1 | preserved |
| 33 | `src/model/selection.rs` | `FunctionQueries` | `parse_queries` | 1 | 5 | 1 | 5 | preserved |
| 34 | `src/model/selection.rs` | `FunctionQuery` | `parse_query` | 1 | 7 | 1 | 9 | preserved |
| 35a | `src/model/selection.rs` | `FunctionQueryIngress` | `new` | 1 | 1 | 0 | 0 | preserved |
| 35b | `src/model/selection.rs` | `FunctionQueryIngress` | `accept` | 1 | 5 | 1 | 5 | preserved |
| 36 | `src/model/selection.rs` | `TargetSelection` | `parse_selection` | 1 | 4 | 1 | 3 | preserved |
| 37a | `src/model/selector.rs` | `Dispatch` | `dispatch_name` | 1 | 1 | 1 | 1 | preserved |
| 37b | `src/model/selector.rs` | `Dispatch` | `before_snapshot` | 1 | 5 | 1 | 1 | preserved |
| 37c | `src/model/selector.rs` | `Dispatch` | `after_snapshot` | 1 | 2 | 1 | 1 | preserved |
| 37d | `src/model/selector.rs` | `Dispatch` | `head` | 1 | 5 | 1 | 1 | preserved |
| 37e | `src/model/selector.rs` | `Dispatch` | `follows` | 1 | 2 | 1 | 1 | preserved |
| 38 | `src/model/selector.rs` | `ResolvedChange` | `compose` | 1 | 5 | 1 | 1 | preserved |
| 39 | `src/model/task.rs` | `AggregateVerdict` | `verdict_name` | 1 | 1 | 1 | 1 | preserved |
| 40a | `src/model/task.rs` | `RunSummary` | `from_outcomes` | 1 | 20 | 1 | 1 | preserved |
| 40b | `src/model/task.rs` | `RunSummary` | `first_failure_class` | 1 | 1 | 1 | 1 | preserved |
| 40c | `src/model/task.rs` | `RunSummary` | `verdict` | 1 | 1 | 1 | 1 | preserved |
| 41 | `src/model/task.rs` | `TaskState` | `task_state_name` | 1 | 1 | 1 | 1 | preserved |
| 42a | `src/model/task.rs` | `TerminalState` | `state_name` | 1 | 1 | 1 | 1 | preserved |
| 42b | `src/model/task.rs` | `TerminalState` | `terminal_coverage_claim` | 1 | 1 | 1 | 1 | preserved |
| 42c | `src/model/task.rs` | `TerminalState` | `terminal_mutation_evidence` | 1 | 1 | 1 | 1 | preserved |
| 43 | `src/source/intersect.rs` | `Lines` | `byte_range` | 1 | 10 | 1 | 2 | preserved |
|  | **Mandatory total** |  |  | **66** | **269** | **62** | **143** |  |
|  | **Preserved** |  |  | **66** | **269** | **62** | **143** |  |
|  | **Pending** |  |  | **0** | **0** | **0** | **0** |  |

The mandatory total is therefore 128 prefixes and 412 legacy leaves. The
preserved contracts account for all 128 prefixes and 412 legacy leaves. The
former collision row contains two distinct Rust implementations:

- `impl From<process::Error> for Error`; and
- `impl From<selection::Error> for Error`.

Their canonical identities now retain `process::Error` and `selection::Error`
as ordered generic trait arguments. Each implementation owns distinct unit and
property prefixes; the additional leaves needed to split the formerly shared
tests do not change this frozen legacy denominator.

`FunctionQuery::parse_query` now owns its exact unit and property prefixes.
The generic-trait projection witnesses added while migrating that family do
not change its frozen legacy-leaf counts.

`SchemaVersion::{number,parse}` now own their exact unit and property prefixes.
The compatibility witnesses added while closing their complete coverage do
not change the frozen legacy-leaf counts.

## Exact Migration Commit Bindings

The following 46 bindings identify the commit that moved or completed each
frozen ledger row. A binding does not independently prove gate execution.
Gate sufficiency remains the exact per-owner evidence in `PLAN.md`, its clean
full-gate statement for every committed migration atom, and any replay that
the final evidence audit still requires. In particular, `ceab82d` binds its
three rows, but the binding does not discharge its separately recorded
mechanism-gate requirement.

| Commit | Tree | Ledger row(s) discharged |
| --- | --- | --- |
| `d00f8bc08070ad96ae4551a4a97cc1490fc4651c` | `d0906e227d8b0602caf04b6253362267b20537c3` | 29 |
| `a63085e5031407c388f8eb4a4b1d7d4c698396fc` | `f83eaaee0c3f1f6c1212b7f5f1bf9ba6a54f52e6` | 1 |
| `ab26762c7853c2830900075fadb85487d5e6c119` | `1a5661db83754994d03d9e4016ce8b509ea9c4ad` | 2 |
| `d542545d3f688716742aabf980c1c13f3f239105` | `e7805e6e9e9271f4811f3b1198435b070cb36f30` | 3 |
| `da7c7f99da1b6aa81faa495d1814111894d574dc` | `ec7baf71493fb628da13529695c53d537be7cdc7` | 4-10, 12 |
| `ceab82d521e6394740cf73b58a796ccb0966fa03` | `9cfeb76a4987de29554e9b4507d0bd3764c740fd` | 11, 28, 34 |
| `ceb58b747444d85baa9c5d3b9c805bcd13a39217` | `ab064c4ab8699ea1616e8ab487acec4823baf107` | 13 |
| `8a19d707fabac798aa0688602091d654ac972de6` | `676b89b17807bf9bd0fdae756f30520ced494f8f` | 14 (`global_proof` portion) |
| `0685d88d6e0efb6151956b175b21e8ffd6b8d097` | `cff31fc4a370ffe312f44c2a5d7353e1f50e78d2` | 14 (`global_regex` portion; completes row) |
| `472fd19c0ef5ab537ff5a968f7e2a0762f7f7740` | `ec273ed0ac04c03e84c9dad5601a73fca61d3d94` | 15 |
| `7e66ca328c0e073026cbb763d98659ce1238812b` | `63b15a14ad2516cbeb31b0926998979b5010dd63` | 16 |
| `58d553d979939468833cd6d2a80ccbc8d9bb50ce` | `2713e0781241560343b3e9ec13d7826ba812150d` | 17 |
| `e4328123711bdbf67075d0673eca1f3c06cc73a1` | `a59f8877ad11b658a7cf8501a624e4fc1a85561d` | 18 |
| `ca6b778943b9abdc71caeb45f2b31b1eb59ce7e5` | `6116b399c169c3d95c88e825ed47af8ebc1e106d` | 19 |
| `1a0382584973b95c78a5a2fc26bfb329121752bc` | `5a34a39619ecaa73eafc737f8d51aa44c51c194f` | 20b |
| `5a47edf0d9cff036da5705edc55d9e5c7add052b` | `38377b04929b214913b510405730d951c7670b97` | 20a |
| `3f887e031a3f42c5670fee2fb827b5f15cbd5c23` | `69cc4f3ecbbd3ce573df481fc86f1a3969a20834` | 21a |
| `511d391c0b00ed1079b200bb01e1e4fa357da6a4` | `a86a55f41d17410601607929b549ec55a75c3679` | 21b |
| `62290505b9fa6a4ef4f0ccc9092fff65ed64f295` | `acb8dab57f5b0e040a18f73015932a878eec4287` | 22 |
| `fff6620319861bd30722faef5ef129acd712bde1` | `ef3ec53d71779aa2aaa5bf5bf6295d908f1c93ce` | 23 |
| `b5fe7bbe9ee135ea08de717bc112241645a9e149` | `13543fbff088b659c6787a3bf4d8ea7b3a60df28` | 24 |
| `162ac55acd009cfdf41d82afafeab5d49394e3ef` | `26067479998555001c68b0feea9b198a9b60bb40` | 25 |
| `be6db10cd1aeb1ef411d6a5e1911b95e9a0a1fe3` | `69766d72681176b950b14c85a66f62d6335eafb0` | 26 |
| `0c7e270ca916080242ee9ef8758d69f2313f67e2` | `1c57f51afaa62ecea28d8208831c06d77b940a04` | 27 |
| `af405b004cd4cb02a11e1128b16fd0d6ba48d69c` | `4718d898856b80dc33279bebd077e7d34e54f7f9` | 30 |
| `84c6b09b19c005ec091ef59ed0148f4056251549` | `ff1586aa7884aa34a0928b147d7d6757767940e5` | 31 |
| `d9174b6c6f308a8822910a1c1f416f4333107e7c` | `d87d5c474fac224557d1e64750f0a5f773c6bd6b` | 32 |
| `fce3159f33ddb2cc1c3b9452b10c39d3ce553efc` | `98b36d5717b4752608636fe255a7149c30050bf1` | 33 |
| `aa7b9333cb4176a1da4693b9a77a781a74c2e6f9` | `fc6aa016fb8c691a4aa046bdaadc6bea094e255a` | 35a |
| `7230b6e06aa6d4742745c2400f0905ccf5cd55d5` | `06573a7d90beff68ab058cb5a9d08a5ce536c969` | 35b |
| `4fd6596669d54ef0ad36f9c0643ca5fc6655f0dc` | `1328dabbbfdf958646af13171566584279f6e45e` | 36 |
| `5349f802942e722a8e1d3ff3139f5de248713385` | `fedb442657581d9930c2bf3e0b35dbf9ab35a7c0` | 37a |
| `a042161126ba0a74137db03d58952b49e69ff161` | `84c977147aca84c3fb907511b4fbfdfee182b6ea` | 37b |
| `4bae4796bcbdc1559717b29a15079380fea41f6d` | `aa6b7916751680101f826153ec50f223e324dad3` | 37c |
| `38d9f9629ee9cb34f2bd9b623799ab1879ead052` | `332bee2c74046a1b849bc1e57f16f28fea55a248` | 37d |
| `c0a501dd1bc9244186bf25005bc6f250340750d2` | `7831f072e0918243a1306e02a89e654fa119400a` | 37e |
| `a24a40bc98c9b6a7be6c4baa474283a14ee73fb3` | `71956c54b00b9873aec460dced523a77976ebca7` | 38 |
| `09880df12271050248d84c050b2a488d3fca7b45` | `fd448f4704a3bf15a26c838869dec3c4acec7e33` | 39 |
| `50939241522af006d95704f3cbe28c9f53fc85f2` | `299362fe57da3b4f927bc2fd6606dce81b077eec` | 40a |
| `815c6e31669098ad5c6309dc87510468cd85edd4` | `3fd8af8e7264e40ccae37e368c69c7f83caac642` | 40b |
| `32f17c38ec82f7b2606a46ff3bea48d982489c6e` | `b775104b7f188b2870eeca726dbf50a818ea5735` | 40c |
| `75c63f3fa60e416021ed14aedc74d0db487f80a3` | `7ea3916b2df2d8a549c3110d7d21685d983d7799` | 41 |
| `16b4da59de80a586663c8a13a6098d23749dbca0` | `10309f6e42c5d763f64c3d4a88444dc1a90e3207` | 42a |
| `04b29534c7b6468f603c100ad217c28d450993f8` | `1b60f8264abeaa915d6ff66447ad69665cf5a7b1` | 42b |
| `cef5099bf475b5a0507e482abac6a315cd1555f0` | `255f76a4ebf58ef49d399b3fa6b9437e2f58a498` | 42c |
| `835030d409d2566c738392ae9128ae80f580d2b0` | `cefa5880c38ff285ac0761ed0af857c09591575a` | 43 |

Rows 14, 20, 21, 35, 37, 40, and 42 intentionally span multiple commits.
The coverage-adapter atom `da7c7f9` excludes row 11; generic trait-argument
identity closes that row only at `ceab82d`.
