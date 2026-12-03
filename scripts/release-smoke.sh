#!/usr/bin/env bash
# Smoke-test a maestro binary the way a stranger first meets it (BRO-4317): an empty HOME, no
# workspace variable, no ~/broomva. Usage: scripts/release-smoke.sh path/to/maestro
# Checks that it says how to set up, that `maestro init` sets a project up and the snapshot then
# reads it, that `maestro mcp` answers initialize and tools/list, and that scripts/install.sh
# installs it from a release folder and refuses a bad checksum or a binary that does not run,
# leaving the installed one in place. Exits non-zero on the first check that
# fails. Touches nothing outside its own temporary folder.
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

# The installer, against a release folder holding this binary, as a release publishes it.
installer=$(cd "$(dirname "$0")" && pwd)/install.sh
case "$(uname -s)" in Darwin) os=apple-darwin ;; *) os=unknown-linux-musl ;; esac
case "$(uname -m)" in x86_64 | amd64) arch=x86_64 ;; *) arch=aarch64 ;; esac
asset=maestro-$arch-$os.tar.gz
release() { # folder, file to package as maestro
  mkdir -p "$1/stage"
  cp "$2" "$1/stage/maestro"
  tar -czf "$1/$asset" -C "$1/stage" maestro
  if command -v sha256sum >/dev/null; then
    (cd "$1" && sha256sum "$asset" >SHA256SUMS)
  else
    (cd "$1" && shasum -a 256 "$asset" >SHA256SUMS)
  fi
}
install_from() { MAESTRO_RELEASE_URL="file://$1" MAESTRO_INSTALL_DIR="$tmp/bin" HOME="$tmp/home" sh "$installer"; }
release "$tmp/good" "$bin"
install_from "$tmp/good" >/dev/null || fail "install.sh did not install from a good release"
"$tmp/bin/maestro" --version >/dev/null || fail "the installed maestro does not run"
before=$(cksum <"$tmp/bin/maestro")
release "$tmp/tampered" "$bin"
printf '%064d  %s\n' 0 "$asset" >"$tmp/tampered/SHA256SUMS"
install_from "$tmp/tampered" >/dev/null 2>&1 && fail "install.sh accepted a checksum mismatch"
printf '#!/bin/sh\nexit 3\n' >"$tmp/broken-bin"
release "$tmp/broken" "$tmp/broken-bin"
install_from "$tmp/broken" >/dev/null 2>&1 && fail "install.sh installed a binary that does not run"
[ "$(cksum <"$tmp/bin/maestro")" = "$before" ] || fail "a refused install changed the installed maestro"
mkdir -p "$tmp/linked/bin" "$tmp/target-folder"
ln -s "$tmp/target-folder" "$tmp/linked/bin/maestro"
MAESTRO_RELEASE_URL="file://$tmp/good" MAESTRO_INSTALL_DIR="$tmp/linked/bin" HOME="$tmp/home" sh "$installer" >/dev/null 2>&1 \
  && fail "install.sh installed into a folder linked at the destination"
[ -z "$(ls -A "$tmp/target-folder")" ] || fail "a refused install wrote into the linked folder"
[ -z "$(find "$tmp/linked/bin" -name '.maestro.*')" ] || fail "a refused install left its staged file"
echo "release-smoke: ok ($bin)"
