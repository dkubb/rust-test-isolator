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
