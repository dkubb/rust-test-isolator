set shell := ["bash", "--noprofile", "--norc", "-o", "errexit", "-o", "errtrace", "-o", "nounset", "-o", "pipefail", "-c"]

# Default recipe shows available commands
default:
    just --list

# Build the project
build:
    cargo build --quiet

# Check code compiles
check:
    cargo check --quiet

# Full CI validation pipeline; ends by asserting the tree stayed clean
ci: assert-inline-tests fmt-check lint test deny docs-lint assert-clean

# Clean build artifacts
clean:
    cargo clean --quiet

# Run cargo deny security audit
deny:
    cargo --config .cargo/deny.toml --quiet deny check >/dev/null

# Lint the planning documents
docs-lint:
    mado check --quiet README.md docs
    # MD041 does not recognize skill YAML front matter; keep every other rule.
    mado --config <(sed '/"MD041"/d' .mado.toml) check --quiet SKILL.md

# Format code (fix in place)
fmt *args:
    cargo fmt-all --quiet {{ args }}

# Check formatting without changes
fmt-check:
    just fmt --check

# Lint with auto-fix
fix: fmt
    just lint-rust --allow-dirty --allow-staged --fix

# Lint (check only)
lint: lint-rust

# Lint Rust (check only, pass args for --fix)
lint-rust *args:
    cargo clippy-all --quiet {{ args }}

# Run each test group once; only unit/property runs are instrumented
test: coverage coverage-property test-integration test-doc

# Run non-property integration tests, including the inline nested-coverage witness
test-integration:
    cargo --quiet test-integration

# Run doctests
test-doc:
    cargo --quiet test-doc

# Run the coverage gate: unit tests only, zero-uncovered thresholds
coverage:
    #!/usr/bin/env -S bash --noprofile --norc -o errexit -o errtrace -o nounset -o pipefail
    export CARGO_TARGET_DIR=target/coverage-target
    cargo coverage --json --output-path target/coverage.summary.json >/dev/null
    python3 - target/coverage.summary.json <<'PY'
    import json
    import os
    import sys

    MAX_UNCOVERED_FUNCTIONS = 0
    MAX_UNCOVERED_LINES = 0
    MAX_UNCOVERED_REGIONS = 0

    coverage = json.load(open(sys.argv[1], encoding="utf-8"))

    def gated(rel):
        # The gate's file set: library sources only, mirroring the
        # alias ignore-filename-regex.
        return rel.startswith("src/") and not rel.startswith("src/bin/")

    def is_test_symbol(name):
        # Inline `tests` and `proptests` modules share their owner's
        # filename, so the gate skips them by symbol: both manglings
        # length-prefix path segments, so the module segments appear as
        # `5tests` and `9proptests`.
        return "5tests" in name or "9proptests" in name

    # Aggregate across generic/crate instantiations: a function or
    # region is uncovered only if every instantiation left it at count
    # zero.
    spans = {}  # (file, span) -> summed function entry count
    span_is_test_only = {}  # (file, span) -> every instance is test-owned
    regions = {}  # (file, region key) -> summed count
    region_is_test_only = {}  # (file, region key) -> every instance is test-owned
    for export in coverage["data"]:
        for function in export["functions"]:
            rel = os.path.relpath(function["filenames"][0])
            if not gated(rel):
                continue
            if not function["regions"]:
                continue
            span = (
                min(r[0] for r in function["regions"]),
                max(r[2] for r in function["regions"]),
            )
            key = (rel, span)
            spans[key] = spans.get(key, 0) + function["count"]
            span_is_test_only[key] = (
                span_is_test_only.get(key, True)
                and is_test_symbol(function["name"])
            )
            for r in function["regions"]:
                if r[7] != 0:  # code regions only
                    continue
                rkey = (rel, r[0], r[1], r[2], r[3])
                regions[rkey] = regions.get(rkey, 0) + r[4]
                region_is_test_only[rkey] = (
                    region_is_test_only.get(rkey, True)
                    and is_test_symbol(function["name"])
                )

    uncovered_functions = sorted(
        f"{rel}:{span[0]}-{span[1]}"
        for (rel, span), count in spans.items()
        if not span_is_test_only[(rel, span)] and count == 0
    )
    uncovered_regions = sorted(
        rkey
        for rkey, count in regions.items()
        if not region_is_test_only[rkey] and count == 0
    )
    uncovered_lines = sorted(
        set((rkey[0], rkey[1]) for rkey in uncovered_regions)
    )

    failures = []
    for metric, found, budget in (
        ("functions", uncovered_functions, MAX_UNCOVERED_FUNCTIONS),
        ("lines", uncovered_lines, MAX_UNCOVERED_LINES),
        ("regions", uncovered_regions, MAX_UNCOVERED_REGIONS),
    ):
        if len(found) > budget:
            failures.append(f"uncovered {metric}: found "
                            f"{len(found)}, budget {budget}")
    print(
        "coverage-gate: gated functions"
        f" {sum(not test_only for test_only in span_is_test_only.values())}; uncovered"
        f" functions {len(uncovered_functions)}/{MAX_UNCOVERED_FUNCTIONS}"
        f" lines {len(uncovered_lines)}/{MAX_UNCOVERED_LINES}"
        f" regions {len(uncovered_regions)}/{MAX_UNCOVERED_REGIONS}"
    )
    if failures:
        for failure in failures:
            print(f"  {failure}")
        for name in uncovered_functions:
            print(f"  function never executed: {name}")
        for rel, line in uncovered_lines:
            print(f"  uncovered line: {rel}:{line}")
        sys.exit(1)
    PY

# Report property-test coverage (proptests modules only; not gating)
coverage-property:
    CARGO_TARGET_DIR=target/coverage-target cargo coverage-property

# Assert unit and property tests live inline with the code under test
assert-inline-tests:
    #!/usr/bin/env -S bash --noprofile --norc -o errexit -o errtrace -o nounset -o pipefail

    stray="$(find src fixture-harness/src -name 'tests.rs' -o -name 'proptests.rs')"
    if [[ -n "$stray" ]]; then
      echo 'Error: tests must live inline with the code under test.' >&2
      echo 'Move these back into a mod tests/proptests block:' >&2
      echo "$stray" >&2
      exit 1
    fi

# Assert working tree is clean
assert-clean:
    #!/usr/bin/env -S bash --noprofile --norc -o errexit -o errtrace -o nounset -o pipefail

    if [[ -n "$(git status --porcelain=v1)" ]]; then
      echo 'Error: Working tree is not clean.' >&2
      echo 'Please commit or stash changes first.' >&2
      exit 1
    fi
