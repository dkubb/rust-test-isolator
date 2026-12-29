# `rust-test-isolator` Repository Rules

## Task Tracking (`dag-chart`)

- Maintain project work in the canonical task DAG at [`plan.yaml`](plan.yaml)
  at the repository root (sidecar lockfiles `*.yaml.lock` are ignored in
  `.gitignore`).
- Always pass the **absolute path** to the coordinator checkout's `plan.yaml`
  (`PLAN=/abs/path/to/coordinator/checkout/plan.yaml`, `--file "$PLAN"`) for
  `ready`, `overview`, `claim`, and status updates so parallel task worktrees
  share one `plan.yaml.lock` and cannot double-claim tasks. The coordinator
  owns committing `plan.yaml` updates.
- Use a revision-verified `dag-chart` executable (`dag-chart --version`
  matched against `git -C <DAG_CHART_CHECKOUT> rev-parse HEAD` and
  `dag-chart build-checkout <DAG_CHART_CHECKOUT>` reporting
  `{"binary_source_matches":true}`):

  ```sh
  dag-chart --file "$PLAN" validate
  dag-chart --file "$PLAN" ready [--assessments <FILE>]
  dag-chart --file "$PLAN" overview --repo . [--assessments <FILE>]
  dag-chart --file "$PLAN" show <TASK_ID>
  dag-chart --file "$PLAN" claim <TASK_ID> \
    --assignee antigravity://worker/<name> [--assessments <FILE>]
  ```

- Pass `--assessments <FILE>` with `ready`, `overview`, and `claim` when
  unlocking pending tasks whose prerequisites are completed. The coordinator
  authors the assessment file with separate validation and review evidence
  files (see `dag-chart assessment-scope` and `dag-chart/docs/readiness.md`).
- Keep [`plan.yaml`](plan.yaml) restricted to top-level `tasks:` only, exclude
  the 4 unsupported `dag-chart` task fields (`baseline_gates`,
  `edge_decision`, `functional_checkpoint`, `provisional_prerequisite`), and
  honor `symbiote-plan` field bounds (ASCII IDs <= 128 bytes, assignees <= 256
  bytes) so it stays compatible with both `dag-chart` and `symbiote-plan`.
  When `sym` is available, run `sym run-plan --dry-run --filter all "$PLAN"`
  alongside `dag-chart validate` to verify both parsers directly.
- Execute code tasks in dedicated 1:1 task worktrees and branches named
  `<alias>/<remove|fix|move|rename|refactor|change|add|downgrade|upgrade>/<subject-in-kebab-case>`.
- Prefer matching author and committer timestamps strictly increasing across
  the branch above `origin/main` so both `skill git-review check-dates` and
  `dag-chart git check-dates --repo . --base origin/main --head HEAD` pass;
  where `git-review` preserves an older author timestamp on a rebased commit,
  `skill git-review check-dates` governs PR history unless `dag-chart`
  propagation requires advancing both dates.

## Commits & Pull Requests

- Published commits must follow
  [atomic-changes](https://github.com/dkubb/skills/blob/main/skills/atomic-changes/SKILL.md)
  (closed 9-verb set, imperative subject without `and`/`or` or conventional
  prefixes, <= 72-character subject and body lines) and
  [git-review](https://github.com/dkubb/skills/blob/main/skills/git-review/SKILL.md).
- Use Conventional Commit syntax for pull request titles against `main`.

## Tiered Verification Commands

- **Fast dev loop:**
  - `ast-grep scan src`
  - `ast-grep test --skip-snapshot-tests`
  - `cargo fmt --all --check`
  - `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`
  - `cargo test --locked --workspace --all-targets`
  - `cargo test --locked --workspace --doc`
  - `RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps --document-private-items`
  - `rti --fast` (scoped test-only inner loop for changed functions)
- **PR / milestone gates:**
  - `cargo-verus verify --lib`
  - `rti` (diff-scoped isolated 4-axis coverage and mutation gate before
    finalizing commits; use `rti --coverage` for coverage-only verification)
  - `dag-chart --file "$PLAN" validate` (plus
    `dag-chart --file plan.yaml validate` in the branch worktree when the
    branch modifies `plan.yaml`, and
    `sym run-plan --dry-run --filter all plan.yaml` when `sym` is available)
- **Opt-in / scheduled deep checks:**
  - `rti --coverage --all-functions` (full-workspace 4-axis coverage audit)
  - `rti --all-functions` (full-workspace isolated coverage and mutation sweep;
    never wire heavy full-workspace mutation sweeps into the fast dev loop or
    `pre-push`)

## Non-Negotiable Repository Invariants

- **No unsafe code:** Keep `unsafe_code = "forbid"` in workspace lints.
- **Exhaustive types:** Keep zero `#[non_exhaustive]` attributes across `src/`,
  enforced mechanically by `ast-grep scan src`
  ([`rules/ast-grep/no-non-exhaustive.yml`](rules/ast-grep/no-non-exhaustive.yml))
  and the `verus_syn` guard in [`src/hygiene.rs`](src/hygiene.rs).
- **Typed errors:** Keep zero `anyhow` dependency; model errors with exhaustive
  `thiserror` enums and non-duplicating `format_error_chain`.
- **Verin & Verus discipline:** Model domain invariants with `verin` and
  `verus!` and keep `cargo-verus verify --lib` green with zero errors.
- **Explicit version pinning:** Pin Rust toolchains
  ([`rust-toolchain.toml`](rust-toolchain.toml)), Verus crates (`vstd`,
  `verus_syn`), Git dependencies (`verin`), and CI runners or actions to exact
  versions or commits; pin remaining crates.io dependencies via
  [`Cargo.lock`](Cargo.lock) with `--locked`; never use `-latest` or `:latest`
  tags.
