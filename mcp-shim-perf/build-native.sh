#!/usr/bin/env bash
# Only run this on the GitHub native jobs, never on the benchmark desktop.
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "$GITHUB_RUN_ATTEMPT" = 1
test "$RUNNER_ARCH" = X64
test "$(git rev-parse HEAD)" = "$GITHUB_SHA"
test "$(git rev-parse 'HEAD^1')" = "$HARNESS_SHA"
test "$(git rev-parse 'HEAD^2')" = "$ACK_SHA"
test "$(git rev-parse 'HEAD^3')" = "$LOCK_SHA"
test "$(git diff --name-only "$HARNESS_SHA" HEAD)" = '.github/workflows/mcp-shim-perf-validation.yml'
test "$(git rev-parse "$HARNESS_SHA^{tree}")" = "$HARNESS_TREE"
for pair in "$ACK_SHA:$ACK_TREE" "$LOCK_SHA:$LOCK_TREE"; do
  sha="${pair%%:*}"; tree="${pair#*:}"
  test "$(git rev-parse "$sha^")" = "$BASELINE_SHA"
  test "$(git rev-parse "$sha^{tree}")" = "$tree"
  test "$(git diff --name-only "$BASELINE_SHA" "$sha")" = 'mcp-shim/src/worker.rs'
done
test "$(git rev-parse "$BASELINE_SHA^{tree}")" = "$BASELINE_TREE"
test "$(git rev-parse "$HARNESS_SHA^")" = "$BASELINE_SHA"
test -z "$(git status --porcelain)"
printf 'WORKFLOW=%s BASELINE=%s ACK=%s LOCK=%s HARNESS=%s\n' \
  "$GITHUB_SHA" "$BASELINE_SHA" "$ACK_SHA" "$LOCK_SHA" "$HARNESS_SHA"
rustc -vV
rustc -vV | tr -d '\r' | grep -Fx "host: $NATIVE_TARGET"
rustc -V | grep -E '^rustc 1\.100\.1 '
py=python3
suffix=
if [ "$RUNNER_OS" = Windows ]; then py=python; suffix=.exe; fi
"$py" -V
root="$PWD"
arena="$RUNNER_TEMP/fastsh-shim-perf-build"
mkdir "$arena"
for name in baseline ack lock; do
  case "$name" in
    baseline) sha="$BASELINE_SHA";;
    ack) sha="$ACK_SHA";;
    lock) sha="$LOCK_SHA";;
  esac
  git worktree add --quiet --detach "$arena/$name" "$sha"
  test "$(git -C "$arena/$name" rev-parse HEAD)" = "$sha"
  (
    cd "$arena/$name"
    test -z "$(git status --porcelain)"
    cargo fmt --check --manifest-path mcp-shim/Cargo.toml
    cargo test --locked --manifest-path mcp-shim/Cargo.toml --all-targets --no-fail-fast
    cargo clippy --locked --manifest-path mcp-shim/Cargo.toml --all-targets -- -D warnings
    cargo build --locked --manifest-path mcp-shim/Cargo.toml --release --bin fastsh-mcp-shim
  )
done
(
  cd "$arena/baseline"
  cargo build --locked --bin fastsh --release
  cargo build --locked --bin fastsh
  cargo build --locked --manifest-path mcp-shim/Cargo.toml --example engine_fixture
  cargo build --locked --manifest-path mcp-shim/Cargo.toml --example engine_fixture --release
)
base="$arena/baseline"
fixture_a="$base/mcp-shim/target/debug/examples/engine_fixture$suffix"
fixture_b="$base/mcp-shim/target/release/examples/engine_fixture$suffix"
cli="$base/target/release/fastsh$suffix"
cli_debug="$base/target/debug/fastsh$suffix"
for name in baseline ack lock; do
  echo "FUNCTIONAL_GATE $name"
  "$py" "$base/mcp-shim/tests/acceptance.py" \
    "$arena/$name/mcp-shim/target/release/fastsh-mcp-shim$suffix" \
    "$fixture_a" "$fixture_b" "$cli" "$cli_debug"
done
mkdir "$root/shim-perf-results"
"$py" "$root/mcp-shim-perf/pack.py" \
   --baseline "$arena/baseline/mcp-shim/target/release/fastsh-mcp-shim$suffix" \
   --ack "$arena/ack/mcp-shim/target/release/fastsh-mcp-shim$suffix" \
   --lock "$arena/lock/mcp-shim/target/release/fastsh-mcp-shim$suffix" \
   --cli "$cli" --fixture "$fixture_a" --out "$root/shim-perf-results/test-inputs"
