# `rust-test-isolator` Repository Rules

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
