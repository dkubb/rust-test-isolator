# Rust Test Isolator

Rust Test Isolator is a planned command-line tool that maps selected Git
changes to the Rust functions they affect, finds those functions' conventionally
scoped unit and property tests, and runs the smallest verification tasks that
preserve test and coverage isolation.

The crate is currently a scaffold: the command surface parses, `--help`
works, and every invocation exits with a typed not-implemented refusal.
Product behavior starts only after the open proof spikes in the architecture
and plan have resolved the external tool contracts on which the design
depends.

Read the project documents in authority order:

1. [docs/IDEA.md](docs/IDEA.md) defines product intent, scope, invariants, and
  non-goals.
2. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) derives the concrete discovery,
  planning, execution, and reporting model.
3. [docs/PLAN.md](docs/PLAN.md) derives the gate-green implementation sequence.

When the documents conflict, the earlier document is authoritative and the
later document must be revised or the earlier decision must change explicitly.

## Development

The full repository gate is one entry point:

```console
just ci
```

It runs the inline test-layout check, formatting checks, the Clippy wall,
unit and property tests, doctests, the zero-uncovered coverage thresholds,
dependency and license auditing, and the Markdown lint. The gate must pass
from a clean clone and must leave the worktree clean. Required tools beyond
the pinned Rust toolchain: `just`, `cargo-nextest`, `cargo-llvm-cov`,
`cargo-deny`, `mado`, and `python3`, which runs the coverage gate's
uncovered-count post-check.
