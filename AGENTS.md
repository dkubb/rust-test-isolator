# `rust-test-isolator` Repository Rules

## Commits & Pull Requests

- Published commits must follow
  [atomic-changes](https://github.com/dkubb/skills/blob/main/skills/atomic-changes/SKILL.md)
  (closed 9-verb set, imperative subject without `and`/`or` or conventional
  prefixes, <= 72-character subject and body lines) and
  [git-review](https://github.com/dkubb/skills/blob/main/skills/git-review/SKILL.md).
- Use Conventional Commit syntax for pull request titles against `main`.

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
