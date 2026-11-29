# Rust Test Isolator

This library is the starting point for the Rust Test Isolator rewrite.

Use the Rust toolchain in `rust-toolchain.toml`. Install Verus
`0.2026.11.02.8bf68ee` and put the release directory containing
`cargo-verus` and `verus` on your path.

Run the compiler, lint, test, documentation and verification checks with

```sh
cargo fmt --all --check
cargo build --locked
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-targets
cargo doc --locked --no-deps
cargo verus build --locked
```
