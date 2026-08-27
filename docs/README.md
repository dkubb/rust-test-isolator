# Project Documents

Rust Test Isolator is experimental. These documents record the current
contract, implementation decisions, delivery evidence, and lessons from using
the tool against real Rust repositories. Sustained Symbiote Simple use may
still change the desired long-term behavior.

Read the documents in this order:

1. [IDEA.md](IDEA.md) defines the current experimental product intent, scope,
   invariants, and non-goals. A learned behavior change must revise this
   document explicitly rather than silently contradict it.
2. [ARCHITECTURE.md](ARCHITECTURE.md) derives the current discovery, planning,
   execution, and evidence design. It is subordinate to `IDEA.md`.
3. [PLAN.md](PLAN.md) is the revisable staged delivery, evidence, and learning
   ledger. A recorded checkpoint proves only its stated scope.
4. [STAGE_11_MIGRATION.md](STAGE_11_MIGRATION.md) freezes the legacy contract
   migration denominator. Complete preservation there does not prove that
   every current production function has complete contracts.

The repository has no Lean model or formal conformance map. Neither is a
current completion requirement. Reconsider a model-first redesign only after
consumer experience produces repeated concrete behavior changes and stable
pure invariants whose meaning no longer depends on unsettled Git, Cargo,
nextest, LLVM, cargo-mutants, filesystem, or process behavior.
