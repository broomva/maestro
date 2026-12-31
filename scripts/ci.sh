#!/usr/bin/env bash
# The one gate: CI runs it in phases (CI_PHASE=fast|integration|host-identity), agents run it
# whole before a PR (default CI_PHASE=all), and the `ci` node's done command runs it. Each step
# is a hard failure.
set -euo pipefail
cd "$(dirname "$0")/.."
# Run from a git hook, these would point the tests' fixture repos (and their commits) at the
# hook's repository.
unset GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
step() { echo "== $*"; "$@"; }

phase="${CI_PHASE:-all}"
case "$phase" in
  all|fast|integration|host-identity) ;;
  *) echo "unknown CI_PHASE: $phase (expected all, fast, integration, or host-identity)" >&2; exit 2 ;;
esac

run_fast() {
  # The legacy folder ratchet (BRO-4083): seconds of Python and git, so it runs first.
  step python3 scripts/test_control_readers_ratchet.py
  # The public tree names no private client (BRO-4317): release archives and the catalog entry.
  step bash scripts/no-private-names.sh
  # Which mutants a pull request runs (BRO-4350): its rules, and that it lists every real mutant.
  step python3 scripts/mutant-scope.py --selftest
  # On a pull request GitHub sets GITHUB_BASE_REF, and the baseline is also compared with the base
  # branch's, so a PR cannot grow it (the job checks out full history so origin/<base> exists).
  # Elsewhere (a push to main, a local run) that comparison is skipped and the check says so.
  if [ -n "${GITHUB_BASE_REF:-}" ]; then
    step python3 scripts/check_control_readers.py --base-ref "origin/$GITHUB_BASE_REF"
  else
    step python3 scripts/check_control_readers.py
  fi
  step cargo fmt --all --check
  step cargo clippy --workspace --all-targets --locked -- -D warnings
  if [ "${CI_USE_NEXTEST:-1}" != 0 ] && command -v cargo-nextest >/dev/null 2>&1; then
    step cargo nextest run --workspace --locked
    step cargo test --doc --workspace --locked
  else
    step cargo test --workspace --locked
  fi
  step bun crates/view/assets/live.test.js
  step bun crates/view/assets/owner.test.js
  step bun test crates/mcp/src/push-worker.test.js
  step scripts/bridge-check.sh
}

run_integration() {
  step scripts/parity-check.sh
  step scripts/lock-parity.sh
  step scripts/tail-bench.sh
}

run_host_identity() {
  step scripts/acceptance/host-identity.sh --goldens --mutants --selftest
}

case "$phase" in
  fast)
    run_fast
    ;;
  integration)
    run_integration
    ;;
  host-identity)
    run_host_identity
    ;;
  all)
    run_fast
    # The workflow runs the mutants in shards (BRO-3446) and sets MUTANTS_SHARDED=1 only after
    # every shard passed; run alone, this runs them all.
    if [ "${MUTANTS_SHARDED:-}" = 1 ]; then echo "== mutation: ran in the workflow's shards"; else step scripts/mutation-check.sh; fi
    run_integration
    run_host_identity
    ;;
esac
echo "ci green (phase: $phase)"
