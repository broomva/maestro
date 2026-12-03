#!/usr/bin/env bash
# Smoke-test a maestro binary the way a stranger first meets it (BRO-4317): an empty HOME, no
# workspace variable, no ~/broomva. Usage: scripts/release-smoke.sh path/to/maestro
# Checks that it says how to set up, that `maestro init` sets a project up and the snapshot then
# reads it, and that `maestro mcp` answers initialize and tools/list. Exits non-zero on the first
# check that fails. Touches nothing outside its own temporary folder.
set -euo pipefail
bin=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/home" "$tmp/project"
run() { (cd "$1" && shift && env -i PATH=/usr/bin:/bin HOME="$tmp/home" "$bin" "$@"); }
fail() { echo "release-smoke: $*" >&2; exit 1; }

"$bin" --version
out=$(run "$tmp/project" snapshot)
grep -q "No workspace found" <<<"$out" || fail "no setup hint on a machine with no workspace: $out"

git -C "$tmp/project" init -q
run "$tmp/project" init >/dev/null
for d in asks initiatives loops; do [ -f "$tmp/project/.broomva/$d/.gitkeep" ] || fail "init did not create .broomva/$d"; done
printf 'asks:\n  - id: smoke\n    title: Smoke test\n    blocking: true\n' >"$tmp/project/.broomva/asks/smoke.yaml"
out=$(run "$tmp/project" snapshot)
grep -qE '^  asks +ok +1 open \(1 blocking' <<<"$out" || fail "the project's ask is not read: $out"
grep -q "this project" <<<"$out" || fail "the project is not named as the workspace: $out"

requests='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
replies=$( (printf '%s\n' "$requests"; sleep 3) | run "$tmp/project" mcp)
grep -q '"serverInfo"' <<<"$replies" || fail "mcp did not answer initialize: $replies"
grep -q '"maestro_snapshot"' <<<"$replies" || fail "mcp did not list its tools: $replies"
echo "release-smoke: ok ($bin)"
