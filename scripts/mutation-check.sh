#!/usr/bin/env bash
# Mutation check: each mutant breaks one guarded predicate, and the workspace tests must
# fail for every one. Run from anywhere: scripts/mutation-check.sh
# Prints one line per mutant, with the test that caught it, and exits non-zero if any mutant
# survives, does not build, ends without a failing test (timeout, crash, infra), or its anchor
# is missing. The list is the guards proven so far, not every guard in the crates.
# Mutants are applied to a throwaway copy of the git-visible tree, built into a target dir
# inside it; this checkout's files are not modified.
# Pattern: core/life crates/cuenca/cuenca-tree/scripts/mutation-check.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v timeout >/dev/null || { echo "mutation-check needs \`timeout\` (GNU coreutils)"; exit 3; }
limit=${MUTANT_TIMEOUT_SECS:-900}
[[ $limit =~ ^[1-9][0-9]*$ ]] || { echo "MUTANT_TIMEOUT_SECS must be a positive whole number of seconds"; exit 3; }
# MUTANT_SHARD=i/N runs only the mutants whose position (0-based, in file order) is i mod N, so
# N jobs with i = 0..N-1 together run every mutant once (BRO-3446). Unset, it runs them all.
shard=${MUTANT_SHARD:-0/1}
[[ $shard =~ ^(0|[1-9][0-9]*)/([1-9][0-9]*)$ ]] && ((BASH_REMATCH[1] < BASH_REMATCH[2])) \
  || { echo "MUTANT_SHARD must be i/N with 0 <= i < N"; exit 3; }
shard_i=${BASH_REMATCH[1]} shard_n=${BASH_REMATCH[2]}
# MUTANT_SCOPE (BRO-4350) is `all` (the default), `none`, or space-separated path prefixes: only mutants
# whose file starts with one of them run, as scripts/mutant-scope.py chooses for a pull request.
# MUTANT_PACK=k then deals the selected mutants k per shard from the first shard on (the last
# shard takes any overflow), so a shard with none exits before it builds anything. Unset, the
# deal is i mod N over every mutant, as before.
scope=${MUTANT_SCOPE-all} # unset is all; set and empty is refused below, never read as all
pack=${MUTANT_PACK:-0}
[[ $pack =~ ^(0|[1-9][0-9]*)$ ]] || { echo "MUTANT_PACK must be a whole number"; exit 3; }
[[ $scope =~ [^[:space:]] ]] || { echo "MUTANT_SCOPE is empty: say all or none, or name path prefixes"; exit 3; }
in_scope() { # file: whether the scope selects it
  [ "$scope" = all ] && return 0
  [ "$scope" = none ] && return 1
  local prefix
  for prefix in $scope; do [[ $1 == "$prefix"* ]] && return 0; done
  return 1
}

copy=$(mktemp -d)
trap 'rm -rf "$copy"' EXIT
trap 'exit 130' INT TERM
# A tracked file deleted in the working tree is deleted in the copy too.
git ls-files -z --cached --others --exclude-standard \
  | while IFS= read -r -d '' f; do [ -e "$f" ] && printf '%s\0' "$f"; done \
  | tar --null -T - -cf - | tar -xf - -C "$copy"
# CI passes MUTANT_TARGET_DIR to reuse Swatinem/rust-cache third-party dependency artifacts instead
# of compiling every dependency from scratch in each shard; local runs default to $copy/.target so
# the checkout's own target/ is never touched. Skipping DWARF debug info speeds up test relinking.
if [ -n "${MUTANT_TARGET_DIR:-}" ]; then
  MUTANT_TARGET_DIR=$(python3 -c 'import os, sys; print(os.path.abspath(sys.argv[1]))' "$MUTANT_TARGET_DIR")
  export CARGO_TARGET_DIR="$MUTANT_TARGET_DIR"
else
  export CARGO_TARGET_DIR="$copy/.target"
fi
export CARGO_TERM_COLOR=never
export CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-0}"
git -C "$copy" init -q
echo /.target >"$copy/.git/info/exclude"
echo /.crate-map >>"$copy/.git/info/exclude"
git -C "$copy" add -A
git -C "$copy" -c core.hooksPath=/dev/null -c user.name=mutation -c user.email=mutation@localhost commit -qm base
cd "$copy"

have_nextest=0
if [ "${MUTANT_USE_NEXTEST:-1}" != 0 ] && command -v cargo-nextest >/dev/null 2>&1; then
  have_nextest=1
fi

# Map every workspace crate folder to its package name and transitive reverse workspace dependents
# from cargo metadata. A mutant in crates/<x> runs <x>'s tests first and, only if they all pass,
# every workspace package that transitively depends on <x> (generalizing BRO-3633/BRO-3634 from
# maestro-flow to every workspace crate). Any package outside that transitive closure cannot
# import or execute <x>, so the && chain yields the exact verdict of --workspace.
if ! cargo metadata -q --format-version 1 --no-deps --locked | python3 -c '
import json, pathlib, sys
root = pathlib.Path(sys.argv[1]).resolve()
meta = json.load(sys.stdin)
pkgs = meta["packages"]
dir_to_name = {}
has_lib = {}
for p in pkgs:
    rel = str(pathlib.Path(p["manifest_path"]).resolve().parent.relative_to(root))
    dir_to_name[rel] = p["name"]
    has_lib[p["name"]] = any("lib" in t["kind"] for t in p["targets"])
rdeps = {p["name"]: set() for p in pkgs}
for p in pkgs:
    for d in p["dependencies"]:
        if d["name"] in rdeps and d["name"] != p["name"]:
            rdeps[d["name"]].add(p["name"])
for rel in sorted(dir_to_name):
    pkg = dir_to_name[rel]
    seen, todo = set(), list(rdeps[pkg])
    while todo:
        cur = todo.pop()
        if cur in seen or cur == pkg:
            continue
        seen.add(cur)
        todo.extend(rdeps.get(cur, ()))
    ordered = sorted(seen)
    flags = " ".join(f"-p {name}" for name in ordered)
    doc_flags = " ".join(f"-p {name}" for name in ordered if has_lib.get(name))
    print(f"{rel}|{pkg}|{1 if has_lib[pkg] else 0}|{flags}|{doc_flags}")
' "$copy" >"$copy/.crate-map"; then
  echo "cannot read the workspace metadata"; exit 3
fi

# When reusing a cached target dir (MUTANT_TARGET_DIR), drop only workspace crate artifacts so
# every test binary compiles fresh from $copy with $copy's CARGO_MANIFEST_DIR, while keeping all
# precompiled third-party dependencies intact. If cargo clean fails, freshness is unproven so fall
# back to a fresh isolated target dir under $copy.
if [ -n "${MUTANT_TARGET_DIR:-}" ] && [ -d "$CARGO_TARGET_DIR" ]; then
  ws_clean_flags=$(awk -F'|' '{printf " -p %s", $2}' "$copy/.crate-map")
  # shellcheck disable=SC2086
  if ! cargo clean --locked $ws_clean_flags >/dev/null 2>&1; then
    echo "warn: cargo clean failed on MUTANT_TARGET_DIR; falling back to isolated target" >&2
    export CARGO_TARGET_DIR="$copy/.target"
  fi
fi

lookup_crate() { # folder -> prints "<pkg>|<has_lib>|<rdep_flags>|<rdep_doc_flags>"
  awk -F'|' -v d="$1" '$1 == d { print $2 "|" $3 "|" $4 "|" $5; found = 1; exit } END { exit !found }' "$copy/.crate-map"
}

module_probe_for() { # crates/<x>/src/<mod>.rs -> "<mod>::" when the crate has a lib target
  local file=$1 has_lib=$2 rel stem
  [ "$has_lib" = 1 ] || return 0
  rel=${file#crates/*/}
  [[ $rel == src/*.rs ]] || return 0
  stem=${rel#src/}
  stem=${stem%.rs}
  case $stem in
    lib|main) return 0 ;;
    */mod) stem=${stem%/mod} ;;
  esac
  printf '%s::' "${stem//\//::}"
}

run_tests() {
  if [ "$have_nextest" = 1 ]; then
    timeout "$limit" sh -c 'cargo nextest run --locked --fail-fast --failure-output immediate --no-tests=pass --status-level fail --final-status-level fail --color never --workspace && cargo test -q --doc --workspace --locked'
  else
    timeout "$limit" cargo test -q --workspace --locked
  fi
}

cargo_baselined_crates=""
cargo_baseline_for() { # file: when nextest ran baseline, run matching cargo test baseline before a declared crash mutant
  local file=$1 dir info pkg has_lib rdeps rdep_docs
  dir=${file#crates/}
  dir="crates/${dir%%/*}"
  case " $cargo_baselined_crates " in
    *" $dir "*) return 0 ;;
  esac
  if info=$(lookup_crate "$dir"); then
    IFS='|' read -r pkg has_lib rdeps rdep_docs <<<"$info"
    if ! timeout "$limit" sh -c "cargo test -q --locked -p $pkg $rdeps" >log 2>&1; then
      echo "cargo test baseline is red before crash mutant in $dir: fix the suite before reading any mutant verdict"; cat log; exit 2
    fi
  elif ! timeout "$limit" cargo test -q --workspace --locked >log 2>&1; then
    echo "cargo test baseline is red before crash mutant: fix the suite before reading any mutant verdict"; cat log; exit 2
  fi
  cargo_baselined_crates="$cargo_baselined_crates $dir"
}

run_crate_tests() { # file, crash
  local file=$1 crash=$2 dir info pkg has_lib rdeps rdep_docs probe
  dir=${file#crates/}
  dir="crates/${dir%%/*}"
  info=$(lookup_crate "$dir") || { run_tests; return $?; }
  IFS='|' read -r pkg has_lib rdeps rdep_docs <<<"$info"
  probe=""
  if [ -z "$crash" ]; then
    probe=$(module_probe_for "$file" "$has_lib")
  fi
  if [ "$have_nextest" = 1 ] && [ -z "$crash" ]; then
    # Run the mutated module's unit tests first, then the crate's full suite (stopping on the
    # first failure), then doctests (library targets only), then transitive reverse dependents.
    timeout "$limit" bash -c '
      set -euo pipefail
      pkg=$1; has_lib=$2; rdeps=$3; rdep_docs=$4; probe=$5
      nx() { cargo nextest run --locked --fail-fast --failure-output immediate --no-tests=pass --status-level fail --final-status-level fail --color never "$@"; }
      if [ -n "$probe" ]; then
        nx -p "$pkg" --lib -- "$probe"
      fi
      nx -p "$pkg"
      if [ "$has_lib" = 1 ]; then
        cargo test -q --doc --locked -p "$pkg"
      fi
      if [ -n "$rdeps" ]; then
        # shellcheck disable=SC2086
        nx $rdeps
      fi
      if [ -n "$rdep_docs" ]; then
        # shellcheck disable=SC2086
        cargo test -q --doc --locked $rdep_docs
      fi
    ' _ "$pkg" "$has_lib" "$rdeps" "$rdep_docs" "$probe"
  else
    timeout "$limit" bash -c '
      set -euo pipefail
      pkg=$1; rdeps=$2; probe=$3
      if [ -n "$probe" ]; then
        cargo test -q -p "$pkg" --lib --locked "$probe"
      fi
      cargo test -q -p "$pkg" --locked
      if [ -n "$rdeps" ]; then
        # shellcheck disable=SC2086
        cargo test -q --locked $rdeps
      fi
    ' _ "$pkg" "$rdeps" "$probe"
  fi
}

# A mutant only counts as killed against a suite that passes unmutated. Run before this shard's
# first mutant, so a shard the scope leaves empty builds nothing. Under a crate-only scope, run
# the union of every scoped crate and its transitive reverse dependents (the exact superset of
# tests any mutant in this shard can invoke).
baseline() {
  local need_conformance=1 base_pkgs="" base_doc_pkgs=""
  if [ "$scope" != all ]; then
    need_conformance=0
    local p dir info pkg has_lib rdeps rdep_docs all_flags="" all_doc_flags=""
    for p in $scope; do
      if [[ $p == crates/* ]]; then
        dir=${p#crates/}
        dir="crates/${dir%%/*}"
        if info=$(lookup_crate "$dir"); then
          IFS='|' read -r pkg has_lib rdeps rdep_docs <<<"$info"
          all_flags+=" -p $pkg $rdeps"
          if [ "$has_lib" = 1 ]; then
            all_doc_flags+=" -p $pkg"
          fi
          if [ -n "$rdep_docs" ]; then
            all_doc_flags+=" $rdep_docs"
          fi
        else
          all_flags=""
          all_doc_flags=""
          need_conformance=1
          break
        fi
      else
        all_flags=""
        all_doc_flags=""
        need_conformance=1
        break
      fi
    done
    if [ -n "$all_flags" ]; then
      base_pkgs=$(printf '%s\n' $all_flags | awk '/^-p$/{next} !seen[$0]++ {printf " -p %s", $0}')
    fi
    if [ -n "$all_doc_flags" ]; then
      base_doc_pkgs=$(printf '%s\n' $all_doc_flags | awk '/^-p$/{next} !seen[$0]++ {printf " -p %s", $0}')
    fi
  fi
  if [ -n "$base_pkgs" ]; then
    if [ "$have_nextest" = 1 ]; then
      if ! timeout "$limit" bash -c '
        set -euo pipefail
        base_pkgs=$1; base_doc_pkgs=$2
        # shellcheck disable=SC2086
        cargo nextest run --locked --fail-fast --failure-output immediate --no-tests=pass --status-level fail --final-status-level fail --color never $base_pkgs
        if [ -n "$base_doc_pkgs" ]; then
          # shellcheck disable=SC2086
          cargo test -q --doc --locked $base_doc_pkgs
        fi
      ' _ "$base_pkgs" "$base_doc_pkgs" >log 2>&1; then
        echo "baseline is red: fix the suite before reading any mutant verdict"; cat log; exit 2
      fi
    elif ! timeout "$limit" sh -c "cargo test -q --locked$base_pkgs" >log 2>&1; then
      echo "baseline is red: fix the suite before reading any mutant verdict"; cat log; exit 2
    fi
  elif ! run_tests >log 2>&1; then
    echo "baseline is red: fix the suite before reading any mutant verdict"; cat log; exit 2
  fi
  if [ "$need_conformance" = 1 ]; then
    if ! timeout "$limit" python3 scripts/conformance/test_phase1.py >log 2>&1; then
      echo "conformance baseline is red"; cat log; exit 2
    fi
  fi
  echo "baseline  green"
}

set +e
failed=0 killed=0 total=0 seen=0
# Whether the temporary folder's volume folds case (macOS by default), as the tests' does.
folds_case() {
  local d r
  d=$(mktemp -d) || return 1
  mkdir "$d/Probe" && [ -d "$d/probe" ]
  r=$?
  rm -rf "$d"
  return $r
}
mutate() { # file, old, new[, crash]: the anchor must occur exactly once. `crash` names the one
  # abort that counts as a kill, for a guard whose whole purpose is to prevent it (`stack
  # overflow`): the runtime's own whole line plus the test process's SIGABRT, never a timeout.
  local file=$1 old=$2 new=$3 crash=${4:-} code caught
  in_scope "$file" || return 0
  seen=$((seen + 1))
  if ((pack > 0)); then
    local dealt=$(((seen - 1) / pack))
    ((dealt < shard_n)) || dealt=$((shard_n - 1))
    ((dealt == shard_i)) || return 0
  else
    (((seen - 1) % shard_n == shard_i)) || return 0
  fi
  ((total > 0)) || baseline
  total=$((total + 1))
  git checkout -q -- . && git clean -qfdx -e log -e .target -e .crate-map || { echo "cannot reset the copy"; exit 3; }
  if [ "$have_nextest" = 1 ] && [ -n "$crash" ]; then
    cargo_baseline_for "$file"
  fi
  if ! python3 - "$file" "$old" "$new" <<'PY'
import sys, pathlib
p = pathlib.Path(sys.argv[1]); s = p.read_text()
if s.count(sys.argv[2]) != 1: sys.exit("anchor not unique: " + sys.argv[2])
p.write_text(s.replace(sys.argv[2], sys.argv[3]))
PY
  then echo "ANCHOR MISSING  $file: $old"; failed=1; return; fi
  case $file in
    scripts/conformance/*) timeout "$limit" python3 scripts/conformance/test_phase1.py >log 2>&1 ;;
    crates/*) run_crate_tests "$file" "$crash" >log 2>&1 ;;
    *) run_tests >log 2>&1 ;;
  esac
  code=$?
  # Killed means a named test completed and failed in libtest (`failures:` + `^test result: FAILED`).
  # A build error, timeout, premature `process::exit`, crash or any other exit proves nothing about
  # the guard. Both `cargo test -q` and `cargo nextest run --failure-output immediate` emit libtest's
  # `failures:` block and `test result: FAILED` line on genuine test failures, never on premature exit.
  caught=$(awk '/^failures:$/ { n++; next } n >= 2 && /^    [^ ]/ { sub(/^ +/, ""); print; exit }' log)
  if [ "$code" = 0 ]; then
    echo "SURVIVED  $file: $old"; failed=1
  elif [[ $file == scripts/conformance/* ]] && [ "$code" = 1 ] && grep -qE '^FAILED \(failures=[0-9]+\)$' log; then
    echo "killed    $file: $old  [conformance guard test]"; killed=$((killed + 1))
  elif grep -qE '^error\[E[0-9]+\]|could not compile|failed to select a version' log; then
    echo "NO BUILD  $file: $old (a mutant that does not build proves nothing)"; failed=1
  elif [ "$code" != 124 ] && [ -n "$caught" ] && grep -q '^test result: FAILED' log; then
    echo "killed    $file: $old  [$caught]"; killed=$((killed + 1))
  # The runtime's line may follow `cargo test -q` progress dots another test thread printed first.
  elif [ "$code" != 124 ] && [ -n "$crash" ] && grep -qE "^[.i]*fatal runtime error: $crash, aborting$" log \
    && grep -qE '^  process didn.t exit successfully: .*\(signal: 6, SIGABRT: process abort signal\)$' log; then
    echo "killed    $file: $old  [crash: $crash, as declared]"; killed=$((killed + 1))
  else
    echo "UNCLEAR   $file: $old (exit $code, no failing test: timeout, crash or infra)"; tail -5 log; failed=1
  fi
}

ask=crates/core/src/ask.rs
auth=crates/core/src/authority.rs
views=crates/store/src/views.rs
store=crates/store/src/lib.rs
tree=crates/store/src/tree.rs
yaml=crates/store/src/yaml.rs
session=crates/core/src/session.rs
cli=crates/cli/src/main.rs

# Ask state and entry hash: the plugin's stateOf and entryHash.
mutate $ask 'if text(row.get("archived_at")).is_some() || status.starts_with("archived") {' 'if status.starts_with("archived") {'
mutate $ask 'if OUTCOME_KEYS.iter().any(|k| text(row.get(k)).is_some())' 'if false'
mutate $ask '|| TERMINAL_STATUS_PREFIXES.iter().any(|p| status.starts_with(p))' ''
mutate $ask 'digest.iter().take(8)' 'digest.iter().take(7)'
mutate $ask '(key.len() > 1 && key.starts_with('"'"'0'"'"'))' 'false'
mutate $ask '(None, None) => a.encode_utf16().cmp(b.encode_utf16()),' '(None, None) => a.cmp(b),'
# Authority: only the owner takes owner actions; unverified callers only read.
mutate $auth '(Principal::Owner { .. }, Authority::OwnerAction) => true,' '(_, Authority::OwnerAction) => true,'
mutate $auth '(Principal::Agent { .. } | Principal::Owner { .. }, Authority::AgentRequest) => true,' '(_, Authority::AgentRequest) => true,'
# Flow writes: only a verified agent session; neither unverified callers nor the owner principal.
mutate $auth '(Principal::Agent { .. }, Authority::AgentWrite) => true,' '(_, Authority::AgentWrite) => true,'
mutate $auth '(Principal::Agent { .. }, Authority::AgentWrite) => true,' '(Principal::Agent { .. } | Principal::Owner { .. }, Authority::AgentWrite) => true,'
# Views: needs are open blocking asks; loop drift is only what is provable.
mutate $views 'if ask.state() != AskState::Open || !ask.blocking {' 'if ask.state() != AskState::Open {'
mutate $views 'TICK_CLOSE_SECS.max(2 * median(&mut lengths))' 'TICK_CLOSE_SECS'
mutate $views 'if secs(&t.started_at).is_some_and(|s| now.as_second() - s > limit) {' 'if false {'
# Reading: the plugin's ledger limit, bounded reads, UTF-8 only, regular files only.
mutate $store 'if t.len() > LEDGER_LIMIT {' 'if false {'
mutate $tree 'if bytes.len() > limit {' 'if false {'
mutate $tree 'if size > limit as u64 {' 'if false {'
mutate $store 'let text = self.tree.read_bounded(&rel, LEDGER_LIMIT)' 'let text = self.tree.read_bounded(&rel, tree::MAX_READ)'
mutate $store 'if let Some((i, reason)) = bad.first() {' 'if let Some((i, reason)) = bad.first().filter(|_| false) {'
mutate $tree 'if size > MAX_READ {' 'if false {'
mutate $tree 'if entry.file_type()?.is_file() {' 'if true {'
mutate $tree '(Some("100644" | "100755"), Some("blob"))' '(Some(_), Some(_))'
mutate $tree 'String::from_utf8(bytes).map_err(|_| TreeError::NotUtf8 { rel: rel.to_string() })' 'Ok(String::from_utf8_lossy(&bytes).into_owned())'
# Git: a revision is never read as an option.
mutate $tree "if rev.is_empty() || rev.starts_with('-') {" 'if rev.is_empty() {'
mutate $tree "if rev.starts_with('-') {
                tree.unresolved" "if false {
                tree.unresolved"
# Sessions: a surface drives, a harness runs, a node is its stable ID; nothing unknown is promised.
mutate $session '"direct" => Self::Direct,' ''
mutate $session 'Surface::Direct => SurfaceCapabilities { launch: true, schedule: true, ..Default::default() },' 'Surface::Direct => SurfaceCapabilities { launch: true, send: true, schedule: true, ..Default::default() },'
mutate $session 'Surface::Other(_) => SurfaceCapabilities::default(),' 'Surface::Other(_) => SurfaceCapabilities { launch: true, ..Default::default() },'
mutate $session 'Harness::Other(_) => HarnessCapabilities::default(),' 'Harness::Other(_) => HarnessCapabilities { mcp: true, ..Default::default() },'
mutate $session 'let id = me.get("ID")?.as_str()?.trim();' 'let id = me.get("DNSName")?.as_str()?.trim();'
mutate $session 'if id.is_empty() {
            // A blank ID' 'if false {
            // A blank ID'
mutate $cli 'if std::time::Instant::now() >= deadline {' 'if false {'
# Text: unread prints where and why, never a count; partial names its partial read (BRO-3322); hosts claims no adapter.
mutate $cli '("unreadable", unavailable(&errors))' '("unreadable", line)'
mutate $cli '("partial", format!("{line}{}", partial(&errors)))' '("partial", line)'
mutate $cli '[e] => one(e),' '[e] => s(&e["reason"]).to_string(),'
mutate $cli '[e, rest @ ..] => format!("{}; and {} more, use --json", one(e), rest.len()),' '[e, ..] => one(e),'
mutate $cli 'println!("Needs you: {}", unavailable(&errors_of(&v)));' 'println!("Needs you: unknown");'
mutate $cli 'println!("asks: {}", unavailable(&errors_of(&v)));' 'println!("asks: unreadable");'
mutate $cli 'let from = partial(&errors_of(&v));' 'let from = String::new();'
mutate $cli 'println!("work: {}", unavailable(&errors_of(&v)));' ''
mutate $cli '    println!("These are what each surface and harness can do. Maestro launches and sends nothing yet (BRO-3276).");
' ''
mutate $cli 'status.success().then_some(buf)' 'Some(buf)'
mutate $cli 'let _ = child.kill();' ''
mutate $cli 'let buf = rx.recv_timeout(left).ok()?.ok()?;' 'let buf = rx.recv().ok()?.ok()?;'
mutate $cli '.map(|n| n.trim().to_string()).filter(|n| !n.is_empty())' '.map(|n| n.trim().to_string())'
# YAML: the subset admission, the package's alias limit, and the nesting and size bounds.
mutate $yaml 'if let Some(reason) = outside_subset(source) {' 'if let Some(reason) = outside_subset(source).filter(|_| false) {'
mutate $yaml 'if data.count.saturating_mul(data.alias_count) > MAX_ALIAS_COUNT {' 'if false {'
mutate $yaml '&& self.stack.len() >= MAX_DEPTH {' '&& false {'
mutate $yaml 'if depth > MAX_DEPTH {' 'if false {' 'stack overflow'
mutate $yaml '.checked_sub(n)' '.checked_sub(0)'
mutate $yaml 'Event::SequenceStart(..) | Event::MappingStart(..) => self.check_key(at, None, true),' 'Event::SequenceStart(..) | Event::MappingStart(..) => self.check_key(at, None, false),'
mutate $yaml 'if e.info() == "recursion limit exceeded" {' 'if false {'
# The ticks ledger is read by its tail, cut where the plugin's readTail cuts it.
mutate $store 'let (text, from) = match read_tail(&path, STREAM_TAIL) {' 'let (text, from) = match read_tail(&path, usize::MAX / 4) {'
mutate $store 'here >= target' 'here > target'
mutate $store 'let cut = at + nl + 1;' 'let cut = at + nl;'
mutate $store '.saturating_mul(3).saturating_add(3)' '.saturating_mul(3)'
mutate $store 'if start == 0 && units <= limit {' 'if units <= limit {'
mutate $store 'None => Ok((String::from_utf8_lossy(&std::fs::read(path)?).into_owned(), 0)),' 'None => Ok((text.into_owned(), start + skip as u64)),'
mutate $store 'let text = String::from_utf8_lossy(raw);' 'let text = std::borrow::Cow::Borrowed(std::str::from_utf8(raw).unwrap_or_default());'
mutate $store '.nth(breaks - 1)' '.nth(breaks)'
mutate $store '.take_while(|b| (**b & 0xC0) == 0x80).count().min(3)' '.take_while(|b| (**b & 0xC0) == 0x80).count()'
mutate $views 'if active && ticks.is_some_and(TickTail::whole) && names_receipts' 'if active && ticks.is_some() && names_receipts'

# HTTP (BRO-3264): where the daemon may listen, which requests it takes, and a store per request.
http=crates/mcp/src/http.rs
mcp=crates/mcp/src/lib.rs
mutate $mcp 'Some(catalog) if context.protocol_version() == Some(rmcp::model::ProtocolVersion::V_2026_07_28) =>' 'Some(catalog) =>'
mutate crates/mcp/src/skills.rs '.or_else(|| self.previous.as_ref()?.files.get(uri))' ''
mutate crates/mcp/src/tasks.rs '#[serde(deny_unknown_fields)]
        struct Response' 'struct Response'
mutate crates/mcp/src/tasks.rs "AND state='running' AND attempt=?6 AND lease_until>?2" "AND state='running' AND ?6 IS NOT NULL AND lease_until>?2"
mutate crates/mcp/src/tasks.rs 'SELECT {COLUMNS} FROM task WHERE id=?1 AND owner=?2 AND workspace=?3' 'SELECT {COLUMNS} FROM task WHERE id=?1 AND ?2 IS NOT NULL AND workspace=?3'
mutate crates/hosts/src/lib.rs 'return Ok(rows.into_iter().find(|s| s.id == id));' 'let mut cache = self.sessions.lock().unwrap();
            cache.extend(rows.into_iter().map(|s| (s.id.clone(), s)));
            return Ok(cache.get(id).cloned());'
mutate crates/mcp/src/tasks.rs 'FROM task WHERE owner=?2 AND workspace=?3' 'FROM task WHERE owner=?2 AND ?3 IS NOT NULL'
mutate $mcp 'if task.task.status == rmcp::model::TaskStatus::InputRequired && !Self::client_accepts_url(&context) {' 'if false {'
mutate $mcp 'store.report_retry(&owner, &key, report.section)' 'Ok(None)'
mutate crates/mcp/src/tasks.rs 'serde_json::to_vec(&result).map_err(internal)?.len() > MAX_RESULT' 'report.to_string().len() > MAX_RESULT'
mutate crates/mcp/src/web.rs 'async fn fixture_download(State(web): State<Web>, uri: Uri, headers: HeaderMap) -> Response {
    if headers.contains_key(header::ORIGIN) || !admitted(&uri, &headers, &web.hosts) {' 'async fn fixture_download(State(web): State<Web>, uri: Uri, headers: HeaderMap) -> Response {
    if false {'
mutate $http 'if addr.ip().is_loopback() || is_tailnet(addr.ip()) {' 'if !addr.ip().is_unspecified() {'
mutate $http 'a == 100 && (b & 0xc0) == 64' 'a == 100'
mutate $http "v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0]" "v6.segments()[..2] == [0xfd7a, 0x115c]"
mutate $http 'v6.to_ipv4_mapped().is_some_and(|v4| is_tailnet(IpAddr::V4(v4)))' 'v6.to_ipv4_mapped().is_some()'
mutate $http '        .with_allowed_hosts(hosts)' '        .disable_allowed_hosts()'
mutate $http '        .enforce_origin_validation()' '        .disable_allowed_origins()'
mutate $http 'tokio::time::sleep(SHUTDOWN_GRACE).await;' 'std::future::pending::<()>().await;'
mutate $http '.with_json_response(true)' '.with_json_response(false)'
mutate $http ', local.ip().to_string()];' '];'
# Web pages (BRO-3588): only the bound host, no cross-site request, the policy on every page.
web=crates/mcp/src/web.rs
page=crates/view/src/page.rs
mutate $web $'fn icon(web: &Web, uri: &Uri, headers: &HeaderMap, bytes: &\'static [u8]) -> Response {\n    if !admitted(uri, headers, &web.hosts) {' $'fn icon(web: &Web, uri: &Uri, headers: &HeaderMap, bytes: &\'static [u8]) -> Response {\n    if false {'
mutate $web 'if !hosts.iter().any(|h| h.eq_ignore_ascii_case(name)) {' 'if false {'
mutate $web '        (Some(site), None) => matches!(site.to_str(), Ok("same-origin" | "none")),' '        (Some(_), None) => true,'
mutate $web '        (Some(_), Some(_)) => false,' '        (Some(_), Some(_)) => true,'
mutate $web "    if value.contains('@') || (auth.as_str() != auth.host() && auth.port_u16().is_none()) {" "    if false {"
mutate $web "let host = host.strip_suffix('.').unwrap_or(host);" "let host = host;"
mutate $web '    if uri.scheme().is_some() || uri.authority().is_some() {' '    if false {'
mutate $web '    let (Some(host), None) = (values.next(), values.next()) else { return false };' '    let Some(host) = values.next() else { return false };'
mutate $web '    section.data.is_some() && matches.is_empty() && unread.is_empty()' '    section.data.is_some() && matches.is_empty()'
mutate $web '            && absent(&store, ledger, id)' '            && false'
mutate $web '    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(page::web_csp()));' '    let _ = page::web_csp();'
mutate $web '    if !admitted(uri, headers, &web.hosts) {
        return refused();
    }
    let spec' '    let spec'
# T3 answer handoff (BRO-3590): a safe thread, an encoded prompt, the thread reaching the render.
handoff=crates/view/src/handoff.rs
mutate $handoff "s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))" 's.bytes().all(|_| true)'
mutate $handoff "        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {" '        if true {'
mutate $handoff '        let ok = |s: &str| ok(s) && s != "." && s != "..";' '        let ok = |s: &str| ok(s);'
mutate $handoff '    prompt.encode_utf16().count() <= MAX_PROMPT' '    prompt.encode_utf16().count() <= usize::MAX'
mutate $handoff '    let json = |v: &serde_json::Value| ascii_json(&v.to_string());' '    let json = |v: &serde_json::Value| v.to_string();'
mutate $handoff '        if c.is_ascii() && !c.is_ascii_control() {' '        if true {'
mutate $handoff '        Some(uid) => serde_json::json!({ "uid": uid }),' '        Some(_) => serde_json::json!({ "id": a.id, "uid": null }),'
mutate $web '    AnswerThread::parse(value?)' '    AnswerThread::parse(value.unwrap_or("e/t"))'
decision=crates/view/src/screens/decision.rs
mutate $decision 'filter(|_| a.class != Some(AskClass::Idea) && !a.options.is_empty())' 'filter(|_| !a.options.is_empty())'
mutate $decision 'filter(|_| a.class != Some(AskClass::Idea) && !a.options.is_empty())' 'filter(|_| a.class != Some(AskClass::Idea))'
mutate $decision '        @if landing == Landing::Unknown {' '        @if false {'
mutate $decision '        } @else if state == AskState::Archived {' '        } @else if false {'
mutate $web 'render_web_with_route(&store, &validated, at, owner, in_flight, Some(&resolve))' 'render_web_with_route(&store, &validated, at, maestro_view::render::Owner::Off(String::new()), in_flight, Some(&resolve))'
# The owner's answer (BRO-4042): only the page itself, only a passkey over the very intent, only
# the hash the owner saw, an undo that holds only inside its window, an edit that reads back.
pk=crates/store/src/passkey.rs
ow=crates/mcp/src/owner_web.rs
ans=crates/mcp/src/answers.rs
sans=crates/store/src/answer.rs
ledger=crates/store/src/ledger.rs
mutate $ledger '    if auto_merge_disabled {' '    if false && auto_merge_disabled {'
mutate $web '    let origin_ok = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) == Some(owner.party.origin.as_str());' '    let origin_ok = true;'
mutate $web '    let json_ok = !json_body' '    let json_ok = true || !json_body'
mutate $web '        Ok(o) if request_authority(headers, &o.party).is_some_and(|a| a != o.party.authority) => {' '        Ok(o) if false => {'
mutate $web '    if !admitted(uri, headers, &web.hosts) {
        return Err(refused());' '    if false {
        return Err(refused());'
# An answer proof must bind every part of the signed intent to the row.
mutate crates/store/src/views.rs '    ("refs/heads/maestro/ledger", ANSWERS_BRANCH),' '    ("refs/heads/maestro/answers", ANSWERS_BRANCH),'
mutate crates/store/src/views.rs '    ("refs/remotes/origin/maestro/ledger", "origin/maestro/ledger"),' '    ("refs/remotes/origin/maestro/answers", "origin/maestro/ledger"),'
mutate crates/store/src/views.rs '    ("refs/heads/maestro/answers", "maestro/answers"),' '    ("refs/heads/maestro/ledger", "maestro/answers"),'
mutate crates/store/src/views.rs '    ("refs/remotes/origin/maestro/answers", "origin/maestro/answers"),' '    ("refs/remotes/origin/maestro/ledger", "origin/maestro/answers"),'
mutate crates/store/src/tree.rs '    check(format.trim(), "commit", commit, &body)?;' '    let _ = (&format, commit, &body);'
mutate crates/store/src/tree.rs '    if parents
        .iter()
        .any(|id| id.len() != width || !id.bytes().all(|b| b.is_ascii_digit() || (b'"'"'a'"'"'..=b'"'"'f'"'"').contains(&b)))' '    if false && parents
        .iter()
        .any(|id| id.len() != width || !id.bytes().all(|b| b.is_ascii_digit() || (b'"'"'a'"'"'..=b'"'"'f'"'"').contains(&b)))'
mutate $pk '    if !trailers.lines().all(|line| {' '    if false && !trailers.lines().all(|line| {'
mutate $pk '    if proofs.next().is_some() {' '    if false {'
mutate $pk '    let bytes = std::fs::read(Keyring::path(dir)).map_err(|e| format!("passkeys.json: {e}"))?;' '    let bytes = std::fs::read(Keyring::path(dir)).unwrap_or_else(|_| br#"{"credentials":[]}"#.to_vec());'
mutate $pk '    let origin = std::fs::read_to_string(dir.join("web-origin")).map_err(|e| format!("web-origin: {e}"))?;' '    let origin = std::fs::read_to_string(dir.join("web-origin")).unwrap_or_else(|_| "https://example.test".into());'
mutate $pk '    if intent.verb != "ask.answer" {' '    if false {'
mutate $pk '    if intent.ledger != ledger {' '    if false {'
mutate $pk '    if intent.handle != row.id && row.uid.as_deref() != Some(intent.handle.as_str()) {' '    if false {'
mutate $pk '    if row.answer_option.as_deref() != Some(intent.option.as_str()) {' '    if false {'
mutate $pk '    if row.answer_note != intent.note {' '    if false {'
mutate $pk '    verify(party, keyring, &challenge(&proof.intent, &proof.nonce), &proof.assertion)?;' '    let _ = verify(party, keyring, &challenge(&proof.intent, &proof.nonce), &proof.assertion);'
mutate $pk '    if cd.kind != kind {' '    if false {'
mutate $pk "    if cd.challenge.trim_end_matches('=') != challenge {" '    if false {'
mutate $pk '    if cd.origin != party.origin || cd.cross_origin {' '    if false {'
mutate $pk '    if auth[..32] != Sha256::digest(party.id.as_bytes())[..] {' '    if false {'
mutate $pk '    if flags & 0x01 == 0 {' '    if false {'
mutate $pk '    if flags & 0x04 == 0 {' '    if false {'
mutate $pk '    key.verify(&signed, &sig).map_err(|_| "the signature does not verify".to_string())?;' '    let _ = key.verify(&signed, &sig);'
mutate $pk '    if r.algorithm != ES256 {' '    if false {'
mutate $ow '        if !constant_eq(code.trim().to_ascii_uppercase().as_bytes(), expected.as_bytes()) {' '        if false {'
mutate $ow '        if ask.hash() != req.hash {' '        if false {'
mutate $ow '        m.remove(nonce).filter(|p| p.at().elapsed() < CHALLENGE_TTL)' '        m.get(nonce).cloned().filter(|p| p.at().elapsed() < CHALLENGE_TTL)'
mutate $ow '        m.remove(nonce).filter(|p| p.at().elapsed() < CHALLENGE_TTL)' '        m.remove(nonce)'
mutate $ans '    id.len() == 16 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'"'"'-'"'"' || b == b'"'"'_'"'"')' '    !id.is_empty()'
mutate $ow '            Ok(k) if !k.credentials.iter().any(|c| c.rp_id == self.party.id) => maestro_view::render::Owner::Enroll,' '            Ok(k) if k.credentials.is_empty() => maestro_view::render::Owner::Enroll,'
mutate $ow '        lock.try_lock().map_err(|_| "another Maestro daemon already takes the owner'"'"'s answers here".to_string())?;' '        let _ = lock.try_lock();'
mutate $ow '        let r = self.book.undo(id, now_ms, || answers::mark_undone(&self.dir, id))?;' '        let r = self.book.undo(id, now_ms, || Ok(()))?;'
mutate $ans '            Stage::Undone => return Ok(r.clone()),' '            Stage::Undone => return Err("again".into()),'
mutate $ans '        if now_ms >= r.applies_at_ms {' '        if false {'
mutate $ans '            _ => return Err("it was already written".into()),' '            _ => {}'
mutate $ans "        && version.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));" '        && true;'
mutate $ans '    if local_same_as_fallback {' '    if false {'
mutate $ow "        && !thread.starts_with('-')" ''
mutate $ans '        let r = m.get_mut(id).filter(|r| r.stage == Stage::Signed)?;' '        let r = m.get_mut(id)?;'
mutate $ledger '    git(&w.checkout, &["reset", "-q", "--hard"])?;' ''
mutate $ledger '    git(&w.checkout, &["clean", "-q", "-f", "-d", "-x"])?;' ''
mutate $ans '    if !new.is_empty() {
        let _ = std::fs::write(&path, &source);' '    if false {
        let _ = std::fs::write(&path, &source);'
mutate $ans '        (Some(1), Some(n)) if n > 0 && n == errors.len() => Ok(errors),' '        (Some(1), _) => Ok(errors),'
mutate $ans '    if undone(&w.owner_dir, &r.id) {' '    if false {'
mutate $ans '    if !done.is_empty() {
        return Ok(done);' '    if false {
        return Ok(done);'
mutate $sans '    if ask.hash() != hash {' '    if false {'
mutate $decision '.filter(|_| {
        cx.web.is_none() && state == AskState::Open && !expired && landing == Landing::NotSeen && !a.options.is_empty()
    })' '.filter(|_| true)'
mutate $sans '    if ask.state() != AskState::Open {' '    if false {'
mutate $sans '        } else if a.hash() != b.hash() {' '        } else if false {'
mutate $sans '            && a.answer_option.as_deref() == Some(option)' '            && true'
mutate $page 'aria-current=[(path == current).then_some("page")]' 'aria-current=[(path != current).then_some("page")]'
# The web decision layout (BRO-3783): calm only when nothing waits by a whole read (owner holds on
# work included), the shell's lower bounds, unread as "?", encoded links, shared handles never opened.
wscr=crates/view/src/screens/web.rs
mutate $wscr '        && needs.data.as_ref().is_some_and(Vec::is_empty)' '        && true'
mutate $wscr '        && asks.errors.is_empty()' '        && true'
mutate $wscr '        partial: !cx.reads.asks.errors.is_empty(),' '        partial: false,'
mutate $wscr "        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {" '        if true {'
mutate $wscr 'aria-current=[current.is_some_and(|c| std::ptr::eq(c, *e)).then_some("true")]' 'aria-current=[Some("true")]'
mutate $wscr '        .find(|e| e.keyed && !cx.is_in_flight(&e.lf.file, e.ask.handle()))' '        .find(|e| !cx.is_in_flight(&e.lf.file, e.ask.handle()))'
mutate $wscr '        .find(|e| e.keyed && !cx.is_in_flight(&e.lf.file, e.ask.handle()))' '        .find(|e| e.keyed)'
mutate $wscr '    let link = |e: &&Entry| e.keyed.then(|| href(e));' '    let link = |e: &&Entry| Some(href(e));'
mutate $wscr '    let next = rows[i + 1..].iter().find_map(link);' '    let next = rows.get(i + 1).and_then(link);'
mutate $wscr '        .position(|e| here(&e) && e.ask.handle() == handle)' '        .position(|e| here(&e) && (e.ask.handle() == handle || e.ask.id == handle))'
mutate $wscr '        .or_else(|| rows.iter().position(|e| here(&e) && e.ask.id == handle))' ''
mutate crates/flow/src/kernel/write.rs 'if !principal.permits(maestro_core::authority::Authority::OwnerAction) {' 'if false {'
mutate crates/flow/src/kernel/replay.rs 'if self.abandoned || self.latched_at.is_some() {' 'if self.latched_at.is_some() {'
mutate crates/view/src/render.rs '        @if list.is_empty() && section.errors.is_empty() { (empty("Nothing needs you.")) }' '        @if list.is_empty() { (empty("Nothing needs you.")) }'
mutate $wscr '@if section.data.is_none() { "?" }' '@if false { "?" }'
mutate $wscr '" of " (rows.len()) @if partial { "+" }' '" of " (rows.len()) @if false { "+" }'
mutate $page '        if self.calm {' '        if n == 0 {'
mutate $wscr '        && needs.errors.is_empty()' '        && true'
mutate $wscr '        needs: needs.data.as_ref().filter(|_| needs.errors.is_empty()).map(Vec::len),' '        needs: needs.data.as_ref().map(Vec::len),'
mutate $wscr '    let loops = s.loops.data.as_ref().map(|l| (l.len(), whole(&s.loops.errors)));' '    let loops = s.loops.data.as_ref().map(|l| (l.len(), true));'
mutate $wscr '    let live = s.initiatives.data.as_ref().map(|i| (i.len(), whole(&s.initiatives.errors)));' '    let live = s.initiatives.data.as_ref().map(|i| (i.len(), true));'
mutate $wscr '            @if !(whole(&s.loops.errors) && whole(&s.initiatives.errors)) {' '            @if false {'
mutate $wscr '                    None => span class="mv-stat-value mv-unavailable" { "unavailable" },' '                    None => span class="mv-stat-value" { "0" },'
mutate crates/view/assets/web.css '.mv-qrow > a[aria-current="true"] {' '.mv-qrow > a[aria-current="page"] {'
mutate $page '            Some((n, _)) if self.partial => format!("{n}+"),' '            Some((n, _)) if false => format!("{n}+"),'
mutate $page "        match self.tree.strip_prefix(\"git:\").and_then(|t| t.rsplit_once('@')) {" "        match self.tree.strip_prefix(\"git:\").and_then(|t| t.split_once('@')) {"
# SIGTERM is a clean stop. (The handler-before-readiness order is held by a probabilistic test,
# sigterm_right_after_the_readiness_line_is_a_clean_stop: under this harness's load the race closes.)
mutate $cli 'let mut term = signal(SignalKind::terminate())?;' 'let mut term = signal(SignalKind::user_defined1())?;'
mutate $mcp 'source: store.requested.clone(),' 'source: store.tree.commit.clone().map_or(store.requested.clone(), maestro_store::TreeSource::GitRev),'
mutate $mcp 'source: store.requested.clone(),' 'source: store.tree.source.clone(),'
mutate $http 'None => Ok(Self::loopback()),' 'None => Self::named("100.64.0.1:7171".parse().unwrap()),'
mutate $http 'SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_PORT)' 'SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_PORT)'

# Path registry (BRO-3266): .broomva before .control, both refused, the git rule equal to the
# registry's, $BROOMVA_HOME by kind, and the stale-reader check.
paths=crates/store/src/paths.rs
doctor=crates/store/src/doctor.rs
mutate $store 'if std::fs::symlink_metadata(bucket.join("_work.md")).is_ok() {' 'if false {'
mutate $store '        if layout.shadowed.iter().any(|n| n == name) {' '        if false {'
mutate $store '            .unwrap_or_else(|| rels[0].clone())),' '            .unwrap_or_else(|| rels[rels.len() - 1].clone())),'
mutate crates/store/src/cache.rs '    s.data.is_some() && s.errors.is_empty()' '    true'
mutate $paths '            Some(w) => w,' '            Some(_) => registry::workspace_root()?,'
mutate $store '            paths.workspace = views::lexical(&abs);' '            paths.workspace = abs;'
mutate $store 'let initiative = (name != UNFILED).then_some(name);' 'let initiative = Some(name);'
mutate $store "                    if name.starts_with('.') {" '                    if false {'
mutate $store 'Err(reason) => errors.push(SourceError { at: bucket.display().to_string(), reason }),' 'Err(_) => {}'
mutate $paths 'if same_dir(&self.work_root, &self.broomva_home.join(machine_rel("work"))) {' 'if false {'
mutate $paths "let plain = !stream.is_empty() && !stream.starts_with('.') && " 'let plain = !stream.is_empty() && '
mutate $paths '.or_else(|| configured_work_root(&config.join("config.json")))' ''
mutate $doctor '            if sha == REGISTRY_SHA256 {' '            if true {'
# Outside the Broomva workspace (BRO-4317): home is never a project, the default or a variable
# wins over the project, an explicit tree is kept, and only a remote-less project reads its asks
# from the working tree.
mutate $paths '        if std::fs::symlink_metadata(&default).is_ok() {' '        if false {'
mutate $paths '        if bounds.is_home(dir) {
            return None;' '        if false {
            return None;'
mutate $paths '        if bounds.holds_machine_root(dir) {
            continue;' '        if false {
            continue;'
mutate $paths '        if bounds.holds_machine_root(dir) {
            continue;' '        if bounds.holds_machine_root(dir) {
            return None;'
mutate crates/cli/src/init.rs '    if bounds.is_home(root) {' '    if false {'
mutate crates/cli/src/init.rs '    if bounds.holds_machine_root(root) {
        bail!(' '    if false {
        bail!('
# The recheck after each entry init creates is reachable only through a case alias (the path
# walk resolves every symlink before any write), so only a case-folding volume can kill these:
# they run where the temporary folder folds case (macOS by default), as the tests' does.
folds_case && mutate crates/cli/src/init.rs '    if !bounds.holds_machine_root(root) {
        return Ok(());' '    if true {
        return Ok(());'
folds_case && mutate crates/cli/src/init.rs '        let removed = if path.is_dir() { std::fs::remove_dir(path) } else { std::fs::remove_file(path) };' '        let removed = Ok::<(), std::io::Error>(());'
# BRO-4317 P20 v2.1 round: discovery fails closed on an unread home, `..` follows symlinks,
# and a password record gives a home only in its own shape.
mutate $paths '    if bounds.lookup_error.is_some() {
        return None;
    }' '    if false {
        return None;
    }'
mutate $paths '        if name == ".." {
            out.pop();' '        if false {
            out.pop();'
mutate $paths '            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;' '            Ok(m) if false => {
                hops += 1;'
mutate $paths '                if target.is_absolute() {
                    out = PathBuf::from("/");
                }' '                if false {
                    out = PathBuf::from("/");
                }'
mutate $paths '            Err(_) => return None,' '            Err(_) => out = next,'
mutate $paths '        (Some(x), Some(y)) => x == y,
        _ => true,' '        (Some(x), Some(y)) => x == y,
        _ => false,'
mutate $paths '        self.machine_roots.iter().any(|m| same_place(&folder, m) || same_place(dir, m))' '        self.machine_roots.iter().any(|m| same_place(&folder, m))'
mutate $paths ' && fields[2] == uid && numeric(fields[3]);' ' && numeric(fields[3]);'
mutate $paths '    if lines.next().is_some() {
        return None;
    }' '    if false {
        return None;
    }'
mutate $paths ' && fields[2] == uid && numeric(fields[3]);' ' && fields[2] == uid;'
mutate $paths '        return x.dev() == y.dev() && x.ino() == y.ino();' '        return false;'
mutate $paths '    let home = fields[fields.len() - 2];' '    let home = fields[fields.len() - 3];'
mutate $paths '        let homes: Vec<PathBuf> = [env_home, account].into_iter().flatten().collect();' '        let homes: Vec<PathBuf> = [env_home].into_iter().flatten().collect();'
mutate $paths '            Err(e) => (None, Some(e)),' '            Err(_) => (None, None),'
mutate $paths '            Ok(None) => (None, Some("the password database has no home for this account".into())),' '            Ok(None) => (None, None),'
mutate crates/cli/src/init.rs '    if let Some(reason) = &bounds.lookup_error {' '    if let Some(reason) = None::<&String> {'
mutate $cli '    paths.auto_tree = cli.tree.is_none() && paths.workspace_origin == WorkspaceOrigin::Project;' '    paths.auto_tree = paths.workspace_origin == WorkspaceOrigin::Project;'
mutate $store '    tree.has_ref("refs/remotes/origin/main").map(|exists| !exists)' '    Ok(true)'
mutate $tree '    let out = git_command(dir).args(["rev-parse", "--show-toplevel"]).output().ok()?;' '    let out = Command::new("git").arg("-C").arg(dir).args(["rev-parse", "--show-toplevel"]).output().ok()?;'
mutate $store '            && !(self.paths.workspace_origin == WorkspaceOrigin::Project' '            && !(true'
mutate crates/cli/src/init.rs '            _ => bail!("both {} exist: the registry reads neither until one is removed", found.join(" and ")),' '            _ => (name, PathBuf::from(&found[0]), "kept"),'
mutate crates/cli/src/init.rs '        Ok(m) if m.file_type().is_symlink() => {' '        Ok(m) if false => {'
mutate $doctor 'Ok(text) if text == VENDORED_READER => {' 'Ok(_) => {'
mutate $cli 'if checks.iter().any(|c| c.status != Status::Ok) {' 'if checks.iter().any(|c| c.status == Status::Stale) {'
# git reads the repo at the root alone: no inherited GIT_DIR, and the root is a top level.
mutate $cli '    let _ = cmd.exec();' '    let _ = cmd;'
mutate $cli 'if !GIT_REPO_ENV.iter().any(|k| std::env::var_os(k).is_some()) {' 'if std::env::var_os("GIT_DIR").is_none() {'
mutate $tree '                    if same_path(Path::new(top), &tree.root) {' '                    if true {'

# Ports of delegation.py and fleet_economy.py (BRO-3204), held to the Python's golden
# (crates/core/tests/parity_delegation.rs): each guarded predicate, broken once.
deleg=crates/core/src/delegation.rs
econ=crates/core/src/economy.rs
mutate $deleg 'let up = (tier as i64).saturating_add(steps.max(0)).min(top as i64);' 'let up = (tier as i64).saturating_add(steps.max(0));'
mutate $deleg "Some(('?', rest)) => text.first().is_some_and(|c| *c != '/') && glob(rest, &text[1..])," "Some(('?', rest)) => text.first().is_some() && glob(rest, &text[1..]),"
mutate $deleg "if i == text.len() || text[i] == '/' {" 'if i == text.len() {'
mutate $deleg 'if GOVERNANCE_ROOT.contains(&p.as_str()) {' 'if false {'
mutate $deleg ' && CODE_EXT.iter().any(|e| base.ends_with(e)))' ')'
mutate $deleg 'let big = loc > SUBSTANTIVE_LOC;' 'let big = loc >= SUBSTANTIVE_LOC;'
mutate $deleg 'if !spec && (big || public_api || code_files > SPEC_FILES) {' 'if !spec && (big || public_api) {'
mutate $deleg '        && seen > executor' '        && seen < executor'
mutate $deleg '        && complexity != "governance"
' '
'
mutate $deleg 'if kind == "review" && tier < Tier::Frontier {' 'if false {'
mutate $deleg 'if let Some(&other) = produced_by.get(p) {' 'if let Some(&other) = None::<&usize> {'
mutate $deleg '1 => return true,' '1 => return false,'
mutate $deleg 'Some(s) if s < strength(&json!(a.verify))' 'Some(s) if s > strength(&json!(a.verify))'
mutate $deleg 'Some(&p) => ups.contains(&p) && node(p).get("kind") == Some(&json!("design")),' 'Some(&p) => node(p).get("kind") == Some(&json!("design")),'
mutate $deleg 'if norm.starts_with('"'"'/'"'"') || norm == ".." || norm.starts_with("../") {' 'if norm.starts_with('"'"'/'"'"') {'
mutate $econ 'a5.filter(|a| *a >= READ_ONLY_5H)' 'a5.filter(|_| false)'
mutate $econ '} else if crosses && runway < CRITICAL_RUNWAY_H {' '} else if false {'
mutate $econ '} else if !py::truthy(fc.get("known")) {' '} else if false {'
mutate $econ 'if let (Some(r), Some(_)) = (r, ok) {' 'if let (Some(r), _) = (r, ok) {'
mutate $econ '&& (p.1 < last.1 || !same_window(p.2.as_ref(), last.2.as_ref())?)' '&& (p.1 < last.1)'
mutate $econ 'let crosses = relief.is_none_or(|rl| ex < rl);' 'let crosses = relief.is_some_and(|rl| ex < rl);'
mutate $econ '(ctx > HANDOFF_K, driven && ctx > SUCCESSOR_K)' '(ctx > HANDOFF_K, ctx > SUCCESSOR_K)'
mutate $econ '(MIN_SPAN_H..=(7 * 24) as f64).contains(&open_h)' '(0.0..=f64::MAX).contains(&open_h)'
mutate $econ 'count(&raised) / count(&runs) >= REPLAN_RAISED' 'count(&raised) / count(&runs) > REPLAN_RAISED'
# The disk-aware guards: a stated spec must exist; a spec input is found on disk; a path inside
# another bound repo is refused.
mutate $deleg '} else if disk.is_some_and(|d| !(d.exists)(s)) {' '} else if false {'
mutate $deleg 'None => disk.is_some_and(|d| (d.exists)(x)),' 'None => false,'
mutate $deleg '&& d.starts_with(&format!("{mine}/"))' '&& false'
# Tier floors, reasons, decomposition, the thinking floor, the mechanical rung and the review exemption.
mutate $deleg '} else if tier < a.executor {' '} else if false {'
mutate $deleg 'if tier > a.executor && !has_reason {' 'if false {'
mutate $deleg 'if tier == Tier::Apex && !has_reason {' 'if false {'
mutate $deleg 'if a.needs.contains(&"decompose") {' 'if false {'
mutate $deleg 'Some(t) if (a.complexity == "governance" || kind == "review") && t < a.thinking =>' 'Some(t) if false && t < a.thinking =>'
mutate $deleg 'if MECHANICAL_KINDS.contains(&kind) && paths.is_empty() && loc == 0 && gov.is_empty() {' 'if MECHANICAL_KINDS.contains(&kind) && loc == 0 && gov.is_empty() {'
mutate $deleg '        && kind != "review"
' '
'
# Samples from the future, too short a span, unusable accounts, past resets, too few approvals.
mutate $econ '|| at > now {' '{'
mutate $econ 'if span < MIN_SPAN_H {' 'if false {'
mutate $econ 'py::num(v.get("7d")).filter(|s| !py::truthy(v.get("limited")) && *s < 100.0)' 'py::num(v.get("7d")).filter(|s| *s < 100.0)'
mutate $econ '.filter(|r| *r > now)' '.filter(|_| true)'
mutate $econ 'if count(&approved) >= 3.0 && fp < REPLAN_FIRST_PASS {' 'if count(&approved) >= 0.0 && fp < REPLAN_FIRST_PASS {'
mutate $econ 'let sum = at + whole as i64 * HOUR_US + round_half_even((hours - whole) * HOUR_US as f64);' 'let sum = at + (hours * 3600.0).trunc() as i64 * US + round_half_even((hours * 3600.0).fract() * 1e6);'

# The capacity gate (BRO-3223): who decides it, when a stale active account counts, who covers it by
# failover, the pool headroom and relief come from, and the balancer state's bounds.
mutate $econ 'if py::truthy(v.get("needs_login")) || py::truthy(v.get("limited")) {' 'if py::truthy(v.get("limited")) {'
mutate $econ 'let limited = py::num(v.get("7d")).is_some_and(|s| s >= LIMIT_7D) && reset.is_none_or(|r| r > now);' 'let limited = py::num(v.get("7d")).is_some_and(|s| s > LIMIT_7D) && reset.is_none_or(|r| r > now);'
mutate $econ '&& reset.is_none_or(|r| r > now);' ';'
mutate $econ 'let young = py::num(v.get("age_s")).is_some_and(|a| a < gate.stale_ok_min * 60.0);' 'let young = py::num(v.get("age_s")).is_some_and(|a| a <= gate.stale_ok_min * 60.0);'
mutate $econ 'if five.is_some() && (!stale || young || reset5.is_some_and(|r| r > now)) {' 'if five.is_some() && (!stale || young) {'
mutate $econ 'if stale || five.is_none() || !spendable(v, now)? {' 'if stale || five.is_none() {'
mutate $econ 'if f <= gate.standby_max' 'if f < gate.standby_max'
mutate $econ '&& !seven.is_some_and(|s| s >= gate.standby_weekly_max)' '&& true'
mutate $econ '&& !gate.held.contains(name)' '&& true'
mutate $econ 'standbys.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(b.2)));' 'standbys.sort_by(|a, b| a.2.cmp(b.2));'
mutate $econ '!py::truthy(v.get("needs_login")) && (py::truthy(v.get("active")) || !py::truthy(v.get("stale")))' 'py::truthy(v.get("active")) || !py::truthy(v.get("stale"))'
mutate $econ 'let ok = usable(v).filter(|_| pool.contains(name));' 'let ok = usable(v);'
mutate $econ 'for (_, v) in current.iter().filter(|(n, _)| pool.contains(n)) {' 'for (_, v) in current.iter() {'
mutate $econ 'let usable7: Vec<f64> = current.iter().filter(|(n, _)| in_pool(n)).filter_map(|(_, v)| usable(v)).collect();' 'let usable7: Vec<f64> = current.iter().filter_map(|(_, v)| usable(v)).collect();'
mutate $econ '.any(|p| now_s - at_seconds(p) < SIGNAL_TTL_S);' '.any(|p| now_s - at_seconds(p) <= SIGNAL_TTL_S);'
mutate $econ '&& !hold.is_some_and(|h| h > now)' '&& true'
mutate $econ '&& !pending;' ';'
mutate $econ 'if p.get("result") == Some(&json!("limited")) && now_s - at_seconds(p) < PROBE_HOLD_S {' 'if p.get("result") == Some(&json!("limited")) {'
# Not `py::truthy`: the schema holds autoBalance to a bool, where truthiness is the same test.
mutate $econ '&& cfg.get("autoBalance") == Some(&Value::Bool(true))' ''
mutate $econ '} else if let Some((name, _, max)) = top.filter(|t| t.2 >= RESUME_5H) {' '} else if let Some((name, _, max)) = top.filter(|t| t.2 > RESUME_5H) {'
mutate $econ '} else if r["known"] != json!(true) {' '} else if false {'
mutate $econ 'Some((_, _, b)) if f <= b => best,' 'Some((_, _, b)) if f < b => best,'
mutate $econ 'let needs_login = py::truthy(a.get("needsLogin")) || a.get("hasStoredCredentials") == Some(&Value::Bool(false));' 'let needs_login = py::truthy(a.get("needsLogin"));'

# Exact boundaries (P20 r1): resets and holds at now, a duplicate id's last email, a bool bound, the rank tie.
mutate $econ 'let limited = py::num(v.get("7d")).is_some_and(|s| s >= LIMIT_7D) && reset.is_none_or(|r| r > now);' 'let limited = py::num(v.get("7d")).is_some_and(|s| s >= LIMIT_7D) && reset.is_none_or(|r| r >= now);'
mutate $econ 'if five.is_some() && (!stale || young || reset5.is_some_and(|r| r > now)) {' 'if five.is_some() && (!stale || young || reset5.is_some_and(|r| r >= now)) {'
mutate $econ '&& !hold.is_some_and(|h| h > now)' '&& !hold.is_some_and(|h| h >= now)'
mutate $econ 'Some(slot) => slot.1 = name,' 'Some(_) => {}'
mutate $econ 'standbys.push((f, seven.unwrap_or(0.0), name));' 'standbys.push((f, seven.unwrap_or(100.0), name));'

# Skipped nodes are checked for structure only; the plan CLI's binding guards (held by the CLI
# golden in crates/cli/tests/delegation.rs).
port=crates/cli/src/port.rs
mutate $deleg 'if skip.contains(nid) {' 'if false {'
mutate $port 'if !absent.is_empty() && !bind.skip_absent_repos {' 'if false {'
mutate $port 'return true; // unknown here: not checked out, so never reported missing' 'return false;'
mutate $port 'if let Some(first) = seen.get(r.dir.as_str()) {' 'if let Some(first) = None::<&&str> {'
mutate $port '            if has_file {
                return Err(Fault::Value(format!(' '            if false {
                return Err(Fault::Value(format!('
mutate $port '    if !v.is_object() {' '    if false {'
mutate $port 'bindings.iter().rev().find(|(n, _)| *n == name)' 'bindings.iter().find(|(n, _)| *n == name)'
# YAML outside the subset (anchors, tags, merge keys) is refused, never misread.
mutate $port '            Event::Scalar(_, _, _, Some(_)) | Event::SequenceStart(_, Some(_)) | Event::MappingStart(_, Some(_)) => {
                "a tag".to_string()
            }' '            Event::Scalar(_, _, _, Some(_)) | Event::SequenceStart(_, Some(_)) | Event::MappingStart(_, Some(_)) => {
                continue
            }'
mutate $port '                if *anchor > 0 =>' '                if false =>'
# Port continuation (Codex): argparse's repeat, Unicode-digit and type-error readings of assess flags.
mutate $port '    #[arg(long, num_args = 0.., action = clap::ArgAction::Set)]' '    #[arg(long, num_args = 0..)]'
mutate $port "    let ascii: Option<String> = digits.chars().map(|c| if c == '_' { Some('_') } else { py::decimal(c) }).collect();" "    let ascii: Option<String> = digits.chars().map(|c| if c == '_' || c.is_ascii_digit() { Some(c) } else { None }).collect();"
mutate $port "    let t = s.trim_matches(|c: char| py::is_space(c) && !('\\u{1c}'..='\\u{1f}').contains(&c));" '    let t = py::strip(s);'
mutate $port '    let root = a.root.clone().filter(|r| !r.is_empty()).unwrap_or_else(cwd); // `o.root or os.getcwd()`' '    let root = a.root.clone().unwrap_or_else(cwd);'
mutate $port '    let root = bind.root.clone().filter(|r| !r.is_empty()).unwrap_or_else(cwd); // `o.root or os.getcwd()`' '    let root = bind.root.clone().unwrap_or_else(cwd);'
mutate $port '    Some(fail(format!("error: argument {flag}: {why}"), 2))' '    None'
mutate crates/core/src/py.rs '    (z <= n).then(|| char::from(b'"'"'0'"'"' + (n - z) as u8))' '    (z < n).then(|| char::from(b'"'"'0'"'"' + (n - z) as u8))'

# The schema (crates/core/src/schema.rs): every input is checked before any rule runs, and each
# field type holds. Held by the golden's refusals (the harness's own reading of the schema) and
# the CLI goldens. Then the dates past datetime's years, which stay inside the schema.
schema=crates/core/src/schema.rs
mutate $deleg '    crate::schema::graph(graph)?;' ''
mutate $deleg '    crate::schema::signals("signals", sig)?;' ''
mutate $deleg '    crate::schema::policy(policy)?;' ''
mutate $econ '    crate::schema::usage(rows)?;
    let mut accounts' '    let mut accounts'
mutate $econ '    crate::schema::state(state)?;' ''
mutate $econ '    crate::schema::samples(samples)?;' ''
mutate $econ '    crate::schema::tiers(data)?;' ''
mutate $schema '        (Ty::Int, Value::Number(n)) => n.is_i64(),' '        (Ty::Int, Value::Number(_)) => true,'
mutate $schema '        (Ty::NumOnly, Value::Null) => false,' '        (Ty::NumOnly, Value::Null) => true,'
mutate $schema '                if !x.is_string() {' '                if false {'
mutate $schema '        (Ty::Bool, Value::Bool(_)) => true,' '        (Ty::Bool, Value::Bool(_) | Value::Number(_)) => true,'
mutate $schema '        (Ty::Str, Value::String(_)) => true,' '        (Ty::Str, Value::String(_) | Value::Number(_)) => true,'
mutate $schema '        let Value::Object(n) = n else { return Err(refuse(&at, "a mapping", n)) };' '        let Value::Object(n) = n else { continue };'
mutate $schema '        Some(other) => Err(refuse(field, "a mapping", other)),' '        Some(_) => Ok(None),'
mutate $schema '        Some(other) => Err(refuse(field, "a list", other)),' '        Some(_) => Ok(&[]),'
mutate $schema '                if lit.parse::<i64>().is_err() && lit.parse::<u64>().is_err() {' '                if false {'
mutate $schema '                if lit.parse::<f64>().is_ok_and(|f| !f.is_finite()) {' '                if false {'
mutate $schema '            if matches!(digits, "NaN" | "Infinity") {' '            if false {'
mutate $schema "                if lit.starts_with('-') && digits.bytes().all(|d| d == b'0') {" '                if false {'
# YAML 1.1 and 1.2 read these plain scalars differently; a key that is not a string.
mutate $port '                    TScalarStyle::Plain => plain_scalar_outside(v, is_key),' '                    TScalarStyle::Plain => None,'
mutate $port '    if is_key && py != Yaml11::Str {' '    if false {'
# What the two readers scan differently; what the check cannot scan (held by the YAML golden:
# PyYAML's reading of 6,000 fuzzed documents, replayed by port.rs's unit test).
mutate $port '            Err(e) => return Some(format!("YAML the subset check cannot scan: {e}")),' '            Err(_) => return None,'
mutate $port "    if v.contains('?') {" '    if false {'
mutate $port "            '\\t' => \"a tab\"," "            '\\t' => continue,"
mutate $port "            '\\r' => \"a carriage return outside a CRLF line ending\"," "            '\\r' => continue,"
mutate $port "            '\\u{85}' | '\\u{2028}' | '\\u{2029}' => \"a Unicode line or paragraph separator\"," "            '\\u{85}' | '\\u{2028}' | '\\u{2029}' => continue,"
mutate $port "            '\\u{feff}' if i > 0 => \"a byte-order mark past the start\"," "            '\\u{feff}' if false => \"a byte-order mark past the start\","
mutate $port '            c if c.is_control() => "a control character",' '            c if false && c.is_control() => "a control character",'
mutate $port '        Yaml11::Bool if matches!(v, "true" | "True" | "TRUE" | "false" | "False" | "FALSE") => None,' '        Yaml11::Bool => None,'
mutate $port '            if plain && same { None } else { differ() }' '            if same { None } else { differ() }'
mutate $port '            Some(serde_yaml::Value::String(x)) if x == v => None,' '            _ if true => None,'
mutate $port '    if date || stamp {' '    if date {'
mutate $port '        bin || oct || dec || hex || sexa' '        bin || dec || hex'
mutate $port '        plain || dot || sexa || inf || nan' '        plain || inf || nan'
mutate crates/core/src/py.rs "    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)" '    c.is_whitespace()'
mutate crates/core/src/py.rs '    crate::py_printable::NONPRINTABLE.get(i).is_none_or(|&(start, _)| n < start)' '    crate::py_printable::NONPRINTABLE.get(i).is_none_or(|&(start, _)| n <= start)'
mutate $econ '    (DT_MIN_US..=DT_MAX_US).contains(&us).then_some(us)' '    Some(us)'
mutate $econ '    if !matches!(&s[i..], "Z" | "+00:00") {' '    if false {'
mutate $econ '    if hh > 23 || mm > 59 || ss > 59 {' '    if hh > 24 || mm > 59 || ss > 59 {'
mutate $econ '        if !(1..=6).contains(&n) {' '        if !(0..=9).contains(&n) {'
mutate $econ '    if !(1..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=dim[m as usize - 1]).contains(&d) {' '    if !(1..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {'
mutate $econ '        Some(Value::String(s)) if s.is_empty() => Ok(None),' ''
mutate $schema '        (Ty::Time, Value::String(s)) => s.is_empty() || crate::economy::timestamp_us(s).is_some(),' '        (Ty::Time, Value::String(_)) => true,'
mutate $schema '        (Ty::Time, Value::Number(n)) => crate::economy::epoch_us(n.as_f64().unwrap_or(f64::NAN)).is_some(),' '        (Ty::Time, Value::Number(_)) => true,'
mutate $econ '    if (DT_MIN_US..=DT_MAX_US).contains(&sum) { Ok(sum) } else { Err(overflow()) }' '    Ok(sum)'
mutate $econ '    if opened < DT_MIN_US {' '    if false {'
# P20 port r5: documents Python reads that serde_json refuses are refused, never skipped as not
# JSON; an empty string is falsy where the Python tests it; a duplicate `repos` key is the last
# one; a flag outside its choices exits 2 (held by the CLI goldens and crates/cli/tests/delegation.rs).
mutate $schema 'if PYTHON_READS.iter().any(|p| msg.starts_with(p))' 'if false'
mutate $econ '.as_str().filter(|c| !c.is_empty()) {' '.as_str() {'
mutate $port 'let spec = a.spec.as_deref().filter(|s| !s.is_empty()).map(py::normpath);' 'let spec = a.spec.as_deref().map(py::normpath);'
mutate $port 'a.ticket.as_deref().filter(|t| !t.is_empty())' 'a.ticket.as_deref()'
mutate $port '    if choices.contains(&v.as_str()) {' '    if true {'
mutate $port "        if path.starts_with('~') && !(path == \"~\" || path.starts_with(\"~/\")) {" '        if false {'
mutate $port '    choice(d::norm_mode(s), &["normal", "conserve", "critical", "read_only"])' '    choice(s.to_string(), &["normal", "conserve", "critical", "read_only"])'
mutate $port '    #[arg(long, value_parser = tier_choice)]' '    #[arg(long)]'
mutate $port '    if py::truthy(graph.get("repos")) && bind.root.as_deref().is_some_and(|r| !r.is_empty()) {' '    if py::truthy(graph.get("repos")) && bind.root.is_some() {'
mutate $port '                            repos = m.next_value::<Option<Keys>>()?;' '                            repos = repos.or(m.next_value::<Option<Keys>>()?);'

# View (BRO-3203): the catalog validator drops what it cannot place and records each drop; an
# unread source renders unavailable, never 0; an ask card carries only its own ledger's errors;
# the page fetches nothing; an unchanged poll sends no html; the poll is offered to the App only.
cat=crates/view/src/catalog.rs
render=crates/view/src/render.rs
page=crates/view/src/page.rs
mutate $cat 'if let Some(extra) = raw.keys().find(|k| !matches!(k.as_str(), "type" | "props" | "children")) {' 'if let Some(extra) = None::<&String> {'
mutate $cat '        if self.placed.contains(id) {' '        if false {'
mutate $cat '        if depth > MAX_DEPTH {' '        if false {'
mutate $cat '        if self.placed.len() >= MAX_BLOCKS {' '        if false {'
mutate $cat '            if !kind.children {' '            if false {'
mutate $cat 'if !walk.placed.contains(id.as_str()) && !walk.dropped.contains(id.as_str()) {' 'if false {'
mutate $cat '    if value.chars().count() > MAX_HANDLE {' '    if false {'
mutate $cat '    if value.chars().any(char::is_control) {' '    if false {'
mutate $cat '    if value.chars().any(is_format) {' '    if false {'
mutate $cat '        let Some(kind) = KINDS.iter().find(|k| k.name == kind_name) else {' '        let Some(kind) = KINDS.iter().find(|k| k.name == kind_name).or(KINDS.first()) else {'
mutate $cat '        Some(n) if n == 0 || n > MAX_LIMIT =>' '        Some(n) if n > MAX_LIMIT =>'
mutate $render '        (None, _) => "unavailable",' '        (None, _) => "ok",'
mutate $render '                None => span class="mv-tile-value mv-unavailable" { "unavailable" },' '                None => span class="mv-tile-value" { "0" },'
mutate $render '            || file_at.is_err()' '            || true'
mutate $render '        [] if unread => html! {' '        [] if false => html! {'
mutate $render '                @for i in list.iter().take(MAX_ROWS) {' '                @for i in list.iter() {'
mutate $cat '    if blocks.len() > MAX_SPEC_BLOCKS {' '    if false {'
mutate $cat "        | '\\u{E0001}' | '\\u{E0020}'..='\\u{E007F}')" "        )"
mutate $cat '        if self.drops.len() < MAX_DROPS {' '        if true {'
mutate $cat '    handle("root", root)?;' '    let _ = root;'
mutate $cat '        handle("block id", id)?;' '        let _ = id;'
mutate $cat '            handle("block key", key)?;' '            let _ = key;'
mutate $cat '            handle("type", kind)?;' '            let _ = kind;'
mutate $cat '            handle("child id", child)?;' '            let _ = child;'
mutate $cat 'format!("invalid props: {}", clip(&e))' 'format!("invalid props: {e}")'
mutate $cat '            return Err("the spec takes only `root` and `blocks`".into());' '            return Err(format!("the spec takes only `root` and `blocks`, not `{key}`"));'
mutate $cat '        .find(|(_, n)| *n > MAX_BLOCKS)' '        .find(|(_, n)| *n > usize::MAX - 1)'
mutate $cat '    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<u8>,
}

#[derive(Debug, Clone, Copy, Default' '    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u8>,
}

#[derive(Debug, Clone, Copy, Default'
mutate $render '                @for r in list.iter().take(MAX_ROWS) {' '                @for r in list.iter() {'
mutate $render '                @for f in list.iter().take(MAX_ROWS) {' '                @for f in list.iter() {'
mutate $page "script-src 'sha256-{hash}'\")" "script-src 'unsafe-inline'\")"
mutate $page '            out.push(if i <= chunk.len() {' '            out.push(if i < chunk.len() {'
mutate $mcp '#[serde(deny_unknown_fields)]
pub struct UiRenderArgs {' 'pub struct UiRenderArgs {'
mutate $page '    while let Some(at) = rest.find("@font-face") {' '    while let Some(at) = None::<usize> {'
mutate $mcp '            if a.revision.as_deref() == Some(r.revision.as_str()) {' '            if false {'
mutate $mcp '        Ui::AppOnly => json!(["app"]),' '        Ui::AppOnly => json!(["model", "app"]),'

# Agent requests (BRO-3267): the plugin's §5.5 lock as ported (the journal's), the filer's
# refusals, the writer of record called with Maestro's session, and every caller held.
locks=crates/store/src/locks.rs
requests=crates/store/src/requests.rs
request=crates/core/src/request.rs
mutate $locks 'if !out.status.success() || out.stdout.iter().all(u8::is_ascii_whitespace) {' 'if false {'
mutate $locks '(Ps::Running(Some(actual)), Some(s)) => (actual - s).abs() <= 2,' '(Ps::Running(Some(_)), Some(_)) => true,'
mutate $locks 'Some((!alive && age >= stale_after, words))' 'Some((!alive, words))'
mutate $locks '    if !still_ours(&lock) {' '    if false {'
mutate $locks '    hash.update(b"/");' '    hash.update(b"");'
mutate $locks 'Ok(hash.finalize().iter().take(8)' 'Ok(hash.finalize().iter().take(9)'
mutate $requests '    maestro_core::ask::OUTCOME_KEYS.contains(&key) || FILER_REFUSED.contains(&key)' '    FILER_REFUSED.contains(&key)'
mutate $requests $'    "answered_by",\n    "answer_option",' '    "answer_option",'
mutate $requests 'command.args([&format!("--maestro-session={session}"), "--wait", &FILE_WAIT.as_secs().to_string()])' 'command.args(["--maestro-session=x", "--wait", &FILE_WAIT.as_secs().to_string()])'
mutate $requests '        Ok(m) if m.is_file() => {}' '        Ok(_) => {}'
mutate $requests '    if id.is_empty() {' '    if false {'
mutate $request '            (Self::AskFile, _) => Disposition::Applied,' '            (Self::AskFile, _) => Disposition::Held,'
mutate $request '            (Self::WorkQueue | Self::ActionRequest, _) => Disposition::Held,' '            (Self::WorkQueue | Self::ActionRequest, _) => Disposition::Recorded,'
mutate $mcp '        None => (session.clone(), Principal::Unverified),' '        None => (session.clone(), Principal::Owner { via: "mcp".into() }),'
# A filed ask whose journal line fails is a failed request; a busy lock exits 75 to retry (P20 r1).
mutate $mcp '    if let Err(e) = requests::record(&disk.paths, &record) {' '    if let Some(e) = requests::record(&disk.paths, &record).err().filter(|_| false) {'
mutate $mcp '        Some(json!({ "filed": { "ledger": ledger, "id": id } })),' '        Some(json!({ "filed": { "ledger": ledger, "id": id }, "busy": true })),'
mutate $mcp '        Some(json!({ "filed": { "ledger": ledger, "id": id } })),' '        Some(json!({ "filed": { "ledger": ledger, "id": id }, "busy": is_busy(e) })),'
mutate $locks '        Some(text) => holder_alive(text),' '        Some(_text) => false,'
mutate $mcp 'McpError::internal_error(other.to_string(), busy.then(|| json!({ "busy": true })))' 'McpError::internal_error(other.to_string(), None)'
mutate $cli '            if e.downcast_ref::<Busy>().is_some() {' '            if false {'
mutate $mcp '                            .idempotent(spec.authority == Authority::Read)' '                            .idempotent(true)'
# Decisions (BRO-3269): tabs by class, open asks only, answers waiting to land and an unread
# working tree said, lower bounds said, the plugin's link rules, the queue order, ages, and the
# answer bar only on an open ask that has not been answered locally.
scr=crates/view/src/screens
mutate $scr/mod.rs 'Some(AskClass::Authority) => Tab::Authority,' ''
mutate $scr/mod.rs '.filter(|(_, ask)| ask.is_open_at(views::timestamp_us(cx.at)))' '.filter(|_| true)'
mutate $scr/mod.rs 'landing: landing(cx, lf, ask),' 'landing: Landing::NotSeen,'
mutate crates/store/src/views.rs 'if unlanded.errors.iter().any(|e| may_hide(&e.at, &lf.file)) || ambiguous(lf, ask) {' 'if ambiguous(lf, ask) {'
mutate crates/store/src/views.rs 'if asks.errors.iter().any(|e| e.at != asks.source && may_hide(&e.at, &lf.file)) {' 'if false {'
mutate crates/store/src/views.rs 'self.ledger == ledger && self.key == key(ask)' 'self.key == key(ask)'
mutate crates/store/src/views.rs 'self.ledger == ledger && self.key == key(ask)' 'self.ledger == ledger'
mutate crates/store/src/views.rs 'Some((_, name)) if name.ends_with(".yaml") || name.ends_with(".yml") => name == ledger,' 'Some((_, name)) if name.ends_with(".yaml") => name == ledger,'
mutate crates/store/src/views.rs 'Some((_, name)) if name.ends_with(".yaml") || name.ends_with(".yml") => name == ledger,' 'Some((_, name)) if name.ends_with(".yaml") || name.ends_with(".yml") => true,'
mutate $scr/mod.rs 'ambiguous: ambiguous(lf, ask),' 'ambiguous: false,'
mutate crates/store/src/views.rs 'None => a.uid.is_none() && a.id == ask.id,' 'None => a.id == ask.id,'
mutate $scr/mod.rs '(!a.ask.blocking, a.asked()' '(a.ask.blocking, a.asked()'
mutate $scr/mod.rs '0..86_400 =>' '0..1 =>'
mutate $scr/mod.rs '(!g.rows.iter().any(|r| r.ask.blocking), g.oldest()' '(false, g.oldest()'
mutate $scr/mod.rs '.map(|id| if uuid(&id) { id[..8].to_string() } else { id })' '.map(|id| id)'
mutate $scr/inbox.rs '} @else if cx.unlanded().data.is_none() {' '} @else if false {'
mutate $scr/inbox.rs 'let partial = !section.errors.is_empty() || rows().any(|e| e.landing == Landing::Unknown);' 'let partial = !section.errors.is_empty();'
mutate $scr/inbox.rs 'let partial = !section.errors.is_empty() || rows().any(|e| e.landing == Landing::Unknown);' 'let partial = rows().any(|e| e.landing == Landing::Unknown);'
mutate $scr/inbox.rs '.filter(|_| e.tab() != Tab::Ideas)' ''
mutate $scr/decision.rs 'if a.class == Some(AskClass::Idea) {' 'if false {'
mutate crates/store/src/views.rs '(Some(all), Some(here)) => all.extend(here),' '(Some(_), Some(_)) => {}'
mutate crates/store/src/views.rs '            (None, errors)' '            (Some(Answered::new()), errors)'
mutate crates/store/src/views.rs 'Some(uid) => format!("u:{uid}"),' 'Some(uid) => format!("i:{uid}"),'
mutate crates/store/src/views.rs '        _ => answered = None,' '        _ => {}'
# BRO-3269: origin's maestro/answers, as last fetched, is read with this clone's.
mutate crates/store/src/views.rs '("refs/remotes/origin/maestro/answers", "origin/maestro/answers")' '("refs/remotes/origin/none", "origin/maestro/answers")'
mutate crates/store/src/views.rs '(Some(union), Some(at_ref)) => union.extend(at_ref),' '(Some(_), Some(_)) => {}'
mutate crates/store/src/views.rs '            _ => union = None,' '            _ => {}'
mutate crates/store/src/views.rs '                (None, vec![SourceError { at: format!("{label}:{name}"), reason }])' '                (None, vec![SourceError { at: format!("{ANSWERS_BRANCH}:{name}"), reason }])'
mutate $scr/decision.rs '        @if landing == Landing::Unknown {' '        @if false {'
mutate $scr/decision.rs '@if a.blocking && !a.gates.is_empty() {' '@if !a.gates.is_empty() {'
mutate $scr/rich.rs 'let label = text(row.get("label"), LABEL_MAX);' 'let label = text(row.get("label"), usize::MAX);'
mutate $scr/rich.rs 'text(row.get(*axis), CELL_MAX)?' 'text(row.get(*axis), usize::MAX)?'
mutate $scr/sources.rs 'let label = super::rich::words(s.get("label"), 80);' 'let label = super::rich::words(s.get("label"), usize::MAX);'
mutate $scr/inbox.rs '@if e.ask.blocking { " · "' '@if false { " · "'
mutate $scr/sources.rs "path.is_none_or(|p| p.bytes().all(|b| matches!(b, b'!'..=b'~')))" "path.is_none_or(|p| p.bytes().all(|b| matches!(b, b' '..=b'~')))"
mutate $scr/sources.rs "|| c == '\\u{7f}'" ''
mutate $scr/decision.rs '} @else if state == AskState::Archived {' '} @else if false {'
mutate $scr/decision.rs '" shows whether it has been answered since, and is where to answer it."' '" (answer it there)"'
mutate $scr/inbox.rs '                    (elsewhere)
                }' '                }'
mutate $scr/inbox.rs '@if cx.store.tree.source == maestro_store::TreeSource::WorkingTree {' '@if false {'
mutate $scr/inbox.rs 'Some(_) if !worktree =>' 'Some(_) =>'
mutate $scr/decision.rs 'given.or(a.answer.as_deref()).or(a.answer_option.as_deref())' 'given.or(a.answer_option.as_deref())'
mutate $scr/inbox.rs 'Landing::NotSeen => @if let Some(r) = e.ask.recommended().filter(' 'Landing::NotSeen => @if let Some(r) = e.ask.options.first().filter('
mutate $scr/inbox.rs '@if count(tab) == 0 {' '@if false {'
mutate crates/view/src/render.rs 'self.ids.set(n + 1);' 'self.ids.set(n);'
mutate crates/store/src/views.rs 'closed_in(&d, |s| s == AskState::Answered)' 'closed_in(&d, |s| s != AskState::Open)'
mutate crates/store/src/views.rs 'closed_in(&asks, |s| s != AskState::Open)' 'closed_in(&asks, |s| s == AskState::Answered)'
mutate crates/store/src/views.rs 'return match branch.tree.has_ref(name) {' 'return match Ok::<bool, String>(false) {'
mutate crates/store/src/tree.rs '            Some(2) => Ok(false),' '            Some(1) | Some(2) => Ok(false),'
mutate crates/store/src/views.rs 'at: if e.at.starts_with("git:") { e.at.clone() } else { format!("{label}:{}", e.at) },' 'at: e.at.clone(),'
mutate crates/store/src/views.rs '.filter(|_| whole && !store.reads_worktree());' '.filter(|_| whole);'
mutate crates/mcp/src/lib.rs '"waiting_to_land": if worktree { None } else {' '"waiting_to_land": if false { None } else {'
mutate crates/store/src/views.rs 'Some(refs.iter().any(|r| r.is(&lf.file, ask)))' 'Some(refs.iter().any(|r| r.ledger == lf.file))'
mutate crates/store/src/views.rs '|| ambiguous(lf, ask) {' '{'
mutate crates/store/src/views.rs 'first.entry((lf.file.clone(), key(a))).or_insert_with(|| a.state());' 'first.insert((lf.file.clone(), key(a)), a.state());'
mutate crates/store/src/views.rs 'let whole = whole_tree && waiting.errors.is_empty();' 'let whole = waiting.errors.is_empty();'
mutate crates/store/src/views.rs 'let whole = whole_tree && waiting.errors.is_empty();' 'let whole = whole_tree;'
mutate crates/store/src/views.rs '.filter(|k| first.get(*k).is_none_or(|s| *s == AskState::Open))' '.filter(|k| first.get(*k) == Some(&AskState::Open))'
mutate $scr/inbox.rs 'Some(n) => (n, false),' 'Some(n) => (n, true),'
mutate $scr/inbox.rs '.filter(|e| e.landing == Landing::Waiting).count(), true),' '.filter(|e| e.landing == Landing::Waiting).count(), false),'
mutate $scr/inbox.rs 'let waiting = match cx.snap.asks.data.as_ref().and_then(|c| c.unlanded) {' 'let waiting = match None::<usize> {'
mutate $scr/inbox.rs '            @if p.project.is_none() {' '            @if true {'
mutate $scr/inbox.rs '@if filtered { "Counted for the whole checkout, not this project alone. " }' '@if false { "" }'
mutate $scr/inbox.rs '(banner(cx, waiting.0, waiting.1, p.project.is_some()))' '(banner(cx, waiting.0, waiting.1, true))'
mutate $scr/decision.rs '@if state == AskState::Open && !expired && landing == Landing::NotSeen && !ambiguous { "Choose one" }' '@if state == AskState::Open { "Choose one" }'
mutate crates/cli/src/main.rs '    } else if a["unlanded"].is_null() {' '    } else if false {'
mutate crates/cli/src/main.rs '    let landing = if v["tree"] == "worktree" {' '    let landing = if false {'
mutate $scr/sources.rs '"url" if https(r) => Some(r.to_string()),' '"url" => Some(r.to_string()),'
mutate $scr/sources.rs "host.bytes().all(|b| matches!(b, b'!'..=b'.' | b'0'..=b'~'))" 'true'
mutate $scr/sources.rs '"ticket" if ticket(r) =>' '"ticket" =>'
mutate $scr/sources.rs 'if !KINDS.contains(&kind) || !shape(kind, r) {' 'if false {'
mutate $scr/sources.rs 'part != "." && part != ".."' 'part != "."'
mutate $scr/sources.rs '.take(MAX)' '.take(usize::MAX)'
mutate $scr/rich.rs '(!t.is_empty() && flat_length(t) <= max)' '(!t.is_empty())'
mutate $scr/rich.rs 'if option.is_none() == label.is_none() {' 'if option.is_none() && label.is_none() {'
mutate $scr/rich.rs '.take(TRADEOFF_ROWS_MAX)' '.take(usize::MAX)'
mutate $scr/rich.rs 'summary: words(get("summary"), SUMMARY_MAX),' 'summary: words(get("summary"), usize::MAX),'
mutate $scr/rich.rs '.map(|d| d.chars().take(DETAILS_MAX).collect())' '.map(|d| d.to_string())'
mutate $scr/rich.rs 'if option.as_ref().is_some_and(|o| !ask.options.iter().any(|x| &x.id == o)) {' 'if false {'
mutate $scr/decision.rs '[] if unread =>' '[] if false =>'
mutate $scr/decision.rs '} @else if state == AskState::Answered {' '} @else if false {'
mutate $scr/decision.rs '} @else if state == AskState::Open && landing == Landing::Waiting {' '} @else if false {'
mutate $scr/decision.rs 'let mut matches: Vec<_> = all().filter(|(_, a)| a.uid.as_deref() == Some(ask_id)).collect();' 'let mut matches: Vec<_> = all().filter(|(_, a)| a.uid.as_deref() == Some(ask_id) || a.id == ask_id).collect();'
mutate $scr/rich.rs 'Some(JsValue::Num(x)) => Some(js_string(*x)),' 'Some(JsValue::Num(x)) => Some(x.to_string()),'
mutate $scr/mod.rs '    errors.extend(cx.unlanded().errors.iter().filter(|e| ledger.is_none_or(|l| views::may_hide(&e.at, l))).cloned());' ''
mutate $scr/decision.rs '            @if state == AskState::Open && !expired && landing == Landing::NotSeen {
                @if let Some(d) = &a.default {' '            @if state == AskState::Open {
                @if let Some(d) = &a.default {'
mutate $scr/decision.rs '            @if state == AskState::Open && !expired && landing == Landing::NotSeen {
                @if let Some(d) = &a.default {' '            @if landing == Landing::NotSeen {
                @if let Some(d) = &a.default {'
mutate $scr/decision.rs '            @if ambiguous {' '            @if false {'

# Today and the health rail (BRO-3270).
mutate crates/view/src/screens/web_today.rs 'asks.data.is_none() { p { "Answers are unavailable." } }' 'false { p { "Answers are unavailable." } }'
td=crates/view/src/screens/today.rs
hl=crates/view/src/screens/health.rs
mutate $td 'cx.reads.work.data.as_deref().map(|w| maestro_store::views::work_by_state(w, Some(WorkState::Running)).len())' 'cx.reads.work.data.as_deref().map(|w| maestro_store::views::work_by_state(w, None).len())'
mutate $td '        Count { n: None, .. } => "What needs you could not be read.".to_string(),' '        Count { n: None, .. } => "Nothing blocking needs you.".to_string(),'
mutate $td '                None => span class="mv-pill-value mv-unavailable" { "unavailable" },' '                None => span class="mv-pill-value" { "0" },'
mutate $td '.find(|e| e.landing != Landing::Waiting)' '.find(|_| true)'
mutate $hl '    t.data.is_some() && t.errors.is_empty()' '    t.data.is_some()'
mutate $hl '        && !d.whole()' '        && false'
mutate $hl '    let count = (section.data.is_some() && !partial).then_some(list.len());' '    let count = section.data.as_ref().map(|_| list.len());'
mutate $td '        Count { n, partial: n.is_some() && !section.errors.is_empty() }' '        Count { n, partial: false }'
mutate $td '    empty(if partial {' '    empty(if false {'
mutate $td '        Count { n: Some(n), partial: true } => format!("{n} found needing you {PART}."),' '        Count { n: Some(_), partial: true } if false => String::new(),'
mutate $hl '    if !row.drift.is_empty() {' '    if false {'
mutate $hl '    } else if known && has(NoticeKind::NoTickReceipts) {' '    } else if has(NoticeKind::NoTickReceipts) {'
mutate $hl '    } else if !known {' '    } else if false {'
mutate $hl '    } else if row.desired == Desired::Paused {' '    } else if false {'
mutate $hl '            None => Beat::NoTicks,' '            None => Beat::Ok,'
mutate $hl '=> Beat::LastFailed,' '=> Beat::Ok,'
mutate $hl '            Some(t) if t.is_closed() => Beat::Ended,' '            Some(_) => Beat::Ended,'
mutate $hl 'Some(t) if t.is_closed() && t.outcome == Some(TickOutcome::Ok) => Beat::Ok,' 'Some(t) if t.is_closed() => Beat::Ok,'
mutate $hl '    } else if row.desired == Desired::Retired {' '    } else if false {'
mutate $hl '(from..=cx.at.as_second())' '(i64::MIN..=cx.at.as_second())'
mutate $hl '(from..=cx.at.as_second())' '(from..=i64::MAX)'
mutate $hl '            @if !known {' '            @if false {'
mutate $hl '                .filter(|i| i.status.is_live())' ''
mutate $hl '        _ => None,
    };
    Section { source: plans.source.clone(), data, errors }' '        _ => Some(Vec::new()),
    };
    Section { source: plans.source.clone(), data, errors }'
mutate $hl '@if cap.get("known") == Some(&Value::Bool(false)) {' '@if false {'
mutate crates/view/src/render.rs '    let running = by(maestro_core::work::WorkState::Running);' '    let running = s.work.data.as_ref().map(|w| w.get("Running").copied().unwrap_or(0));'
mutate crates/store/src/lib.rs '            Ok(_) => Section::unavailable(label, "it is not a list of usage rows"),' '            Ok(_) => Section::ok(label, Vec::new()),'
mutate crates/store/src/views.rs '        Err(e) => Section::unavailable(usage.source.clone(), e.to_string()),' '        Err(_) => Section::ok(usage.source.clone(), serde_json::json!({})),'
mutate crates/store/src/tree.rs 'out.trim().parse::<jiff::Timestamp>().map(Some)' 'out.trim().parse::<jiff::Timestamp>().map(|_| None)'


# Host identity: Paseo, T3, Direct, symlinks, prefix boundary, cross-surface spoofs, bridge credentials, disconnect and permission needs (BRO-3268).
hp=crates/hosts/src/paseo.rs
ht=crates/hosts/src/t3.rs
hlb=crates/hosts/src/lib.rs
mutate $hp 'if parsed.id != expected_id {' 'if false {'
mutate $hp 'if self.disconnected || !is_safe_id(id) {' 'if false {'
mutate $hp 'if !liveness.is_live() {' 'if false {'
mutate $hp 'if !within(Path::new(cwd), Path::new(&agent.cwd)) {' 'if false {'
mutate $hp 'if let Ok(canon) = std::fs::canonicalize(path) {' 'if let Ok(canon) = std::fs::canonicalize(lexical_normalize(path)) {'
mutate $hp 'inside.starts_with(&outside)' 'inside.to_string_lossy().starts_with(&*outside.to_string_lossy())'
mutate $hp '&& cred.uid != want_uid' '&& false'
mutate $hlb 'if in_t3 && !in_paseo {' 'if false {'
mutate $hlb 'if in_paseo && !in_t3 {' 'if false {'
mutate $hlb 'Sha256::digest(t.as_bytes()) == Sha256::digest(s.token.as_bytes())' 'true'
mutate $hlb 'if cred.generation != current_gen {' 'if false {'
mutate $ht 'if self.disconnected {
            return Err(IdentityRefusal::new(RefusalReason::RegistryDisconnected, "T3 registry is disconnected."));
        }
        check_peer(' 'if false {
            return Err(IdentityRefusal::new(RefusalReason::RegistryDisconnected, "T3 registry is disconnected."));
        }
        check_peer('
mutate $ht '        } else if self.settled_at.is_some() && self.status.as_deref() != Some("running") {' '        } else if false {'
mutate $ht '            .filter(|s| !s.trim().is_empty())
            .map(|created_at| format!("t3-owner:{}:{created_at}", thread.id));' '            .or(Some(""))
            .map(|created_at| format!("t3-owner:{}:{created_at}", thread.id));'
mutate $ht 'format!("t3-owner:{}:{created_at}", thread.id)' 'format!("t3-owner:{}:{}", thread.id, created_at.len() * 0)'
mutate $hp '            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|handle_id|' '            .as_deref()
            .or(Some(""))
            .map(|handle_id|'
mutate $hp 'format!("paseo-owner:{}:{handle_id}", agent.id)' 'format!("paseo-owner:{}:{handle_id}:{:?}", agent.id, agent.pid)'
mutate $hlb 'format!("direct-owner:{}", hex_sha256(session.token.as_bytes()))' 'format!("direct-owner:{}:{}", session.cwd, hex_sha256(session.token.as_bytes()))'
mutate $session '        self.pending_permissions' '        Vec::<PermissionPrompt>::new()'
mutate $mcp 'if !hosts.has_configured_surface(&session.surface) && !has_claim_meta && !attributed {' 'if true {'
mutate $mcp '    if arg_cred.is_none()
        && (session.surface != maestro_core::session::Surface::Direct || arg_token.is_none())
        && !attributed
    {' '    if false {'
mutate $mcp 'if packet.scope.project.is_none() && packet.scope.initiative.is_none() {' 'if true {'
mutate $hlb 'if effective_now_ms < cred.issued_at_ms || effective_now_ms >= cred.expires_at_ms {' 'if false {'
mutate $hlb 'if lock_dir_stale(&lock_dir, &lock_dir) == Some(true) {' 'if false {'
mutate $hlb 'msg.extend_from_slice(incarnation.as_bytes());' ''

# Flow ledger storage (BRO-3633, BRO-3624 items 1, 2, 3 and 8): one lock and one sequence rule,
# writes through the root directory's descriptor, locks never rewritten in place, genesis,
# archive and recovery, retire, the hash-chained log and the projection.
fl=crates/flow/src
# Item 1: one exclusive lock, readers shared, released on drop, one sequence rule.
mutate $fl/lock.rs 'Mode::Exclusive => file.try_lock(),' 'Mode::Exclusive => file.try_lock_shared(),'
mutate $fl/lock.rs 'Mode::Shared => file.try_lock_shared(),' 'Mode::Shared => Ok(()),'
mutate $fl/ledger.rs 'let _ = self.ledger.lock_file.unlock();' 'let _ = &self.ledger;'
mutate $fl/ledger.rs 'if expected_seq != meta.seq {' 'if false {'
# The root directory's own lock, held by every writer and by archive, and checked to be the
# directory the writer opened.
mutate $fl/lock.rs '    take(&dir.fd, mode, wait, root)?;' ''
mutate $fl/lock.rs '        && dir.id()? != want' '        && false'
mutate $fl/lock.rs '    if root_id(root)? != dir.id()? {' '    if false {'
# Item 2: host, epoch and lock identity when the lock is taken.
mutate $fl/ledger.rs 'if owner != host.as_str() {' 'if false {'
mutate $fl/ledger.rs '        && found != expected' '        && false'
mutate $fl/ledger.rs 'if !lock::same_file(&self.lock_file, &self.layout.lock)? {' 'if false {'
mutate $fl/ledger.rs '            check_identity(layout::inspect(&self.layout)?, &self.layout, &self.host, Some(&self.epoch))?;' ''
mutate $fl/ledger.rs '    if std::fs::symlink_metadata(&layout.root).is_ok() {
        return match open() {' '    if false {
        return match open() {'
mutate $fl/layout.rs '        None => Err(FlowError::LockLost {
            lock: layout.lock.clone(),
            detail: format!(
                "the lock is {} beside a live root",
                if lock.is_some() { "not an epoch" } else { "missing" }
            ),
        }),' '        None => Ok(State::Live { host, epoch }),'
mutate $fl/layout.rs '    text.len() == 32 && text.bytes()' '    text.bytes()'
# Genesis: a loser waits on the winner's lock; a crash after the link is refused, then finished.
mutate $fl/ledger.rs '        lock::take(&file, Mode::Shared, options.lock_wait, &layout.lock)?;' ''
# A genesis re-checks, holding its linked lock, that nothing was archived or put in place
# meanwhile, and takes its lock back if so.
mutate $fl/ledger.rs '    if archived || layout::exists(&layout.root)? {' '    if layout::exists(&layout.root)? {'
mutate $fl/ledger.rs '    if archived || layout::exists(&layout.root)? {' '    if archived {'
mutate $fl/ledger.rs '        if lock::same_file(&file, &layout.lock)? {
            let _ = std::fs::remove_file(&layout.lock);
        }' ''
mutate $fl/ledger.rs 'let archived = !after_archive && layout::exists(' 'let archived = layout::exists('
mutate $fl/layout.rs '            (_, Some(e)) if exists(&layout.stage(e))? => Err(FlowError::GenesisIncomplete {' '            (_, Some(e)) if false && exists(&layout.stage(e))? => Err(FlowError::GenesisIncomplete {'
mutate $fl/operator.rs '            std::fs::rename(layout.stage(epoch), &layout.root).map_err(FlowError::io(&layout.root))?;' ''
mutate $fl/operator.rs '            let _ = std::fs::remove_file(layout.archived_marker());
            sync_dir(&layout.parent);
            return Ok(Recovered::FinishedGenesis' '            sync_dir(&layout.parent);
            return Ok(Recovered::FinishedGenesis'
# Writes go through the held root's descriptor, never a path; the projection only while the
# path still names that root.
mutate $fl/ledger.rs '        let mut file =
            dir.file(EVENTS, open_flags)?.ok_or_else(|| FlowError::UnknownInstance { instance: id.to_string() })?;' '        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.ledger.layout.root.join(INSTANCES).join(id.as_str()).join(EVENTS))
            .map_err(FlowError::io(&dir.path))?;'
mutate $fl/ledger.rs '                instances.mkdir(id.as_str())?;' '                std::fs::create_dir_all(self.ledger.layout.root.join(INSTANCES).join(id.as_str())).map_err(FlowError::io(&instances.path))?;'
mutate $fl/projection.rs '    if !root.exists(PROJECTION)? {' '    if false {'
mutate $fl/projection.rs '    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;' '    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX;'
mutate $fl/projection.rs '    if lock::root_id(&layout.root)? != root_id {' '    if false {'
# No link under the root is followed: directories, logs, the root itself, the projection.
mutate $fl/at.rs '    if e == Errno::LOOP {' '    if false {'
mutate $fl/at.rs '            Err(_) if self.kind(name)? == Some(FileType::Symlink) => {' '            Err(_) if false => {'
mutate $fl/at.rs '            Err(_) if std::fs::symlink_metadata(root).is_ok_and(|m| m.file_type().is_symlink()) => {' '            Err(_) if false => {'
mutate $fl/at.rs 'flags | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode' 'flags | OFlags::CLOEXEC, Mode'
mutate $fl/at.rs '            if name != "." && name != ".." && self.is_dir(name)? {' '            if name != "." && name != ".." {'
mutate $fl/projection.rs 'let conn = Connection::open_with_flags(db_path(layout)?, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;' 'let conn = Connection::open_with_flags(db_path(layout)?, flags)?;'
mutate $fl/projection.rs 'match Connection::open_with_flags(&path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW) {' 'match Connection::open_with_flags(&path, flags) {'
# A lock is never rewritten in place: written whole, locked, then renamed over.
mutate $fl/ledger.rs '        OpenOptions::new().read(true).write(true).create_new(true).open(&private).map_err(FlowError::io(&private))?;
    lock::take(&file, Mode::Exclusive, Duration::ZERO, &private)?;' '        OpenOptions::new().read(true).write(true).create_new(true).open(&private).map_err(FlowError::io(&private))?;'
mutate $fl/ledger.rs '    std::fs::rename(&private, &layout.lock).map_err(FlowError::io(&layout.lock))?;' '    std::fs::copy(&private, &layout.lock).map_err(FlowError::io(&layout.lock))?;'
mutate $fl/operator.rs '        let _new_lock = install_lock(&layout, &epoch)?;' '        drop(install_lock(&layout, &epoch)?);'
# Identity checks while opening, for writers, readers and the operator.
mutate $fl/ledger.rs '            if !lock::same_file(&file, &layout.lock)? {
                if !layout::exists(&layout.root)? {
                    return Err(FlowError::RootMoved { root: layout.root.clone() });
                }
                return Err(FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "the lock file was replaced while this writer opened it".into(),' '            if false {
                return Err(FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "the lock file was replaced while this writer opened it".into(),'
mutate $fl/ledger.rs '            if !lock::same_file(&file, &layout.lock)? {
                if !layout::exists(&layout.root)? {
                    return Err(FlowError::RootMoved { root: layout.root.clone() });
                }
                return Err(FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "the lock file was replaced while this writer opened it".into(),' '            if !lock::same_file(&file, &layout.lock)? {
                if false {
                    return Err(FlowError::RootMoved { root: layout.root.clone() });
                }
                return Err(FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "the lock file was replaced while this writer opened it".into(),'
mutate $fl/ledger.rs '            if !lock::same_file(&file, &layout.lock)? {
                if !layout::exists(&layout.root)? {
                    return Err(FlowError::RootMoved { root: layout.root.clone() });
                }
                return Err(FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "the lock file was replaced while this reader opened it".into(),' '            if false {
                return Err(FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "the lock file was replaced while this reader opened it".into(),'
mutate $fl/ledger.rs '            if !lock::same_file(&file, &layout.lock)? {
                if !layout::exists(&layout.root)? {
                    return Err(FlowError::RootMoved { root: layout.root.clone() });
                }
                return Err(FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "the lock file was replaced while this reader opened it".into(),' '            if !lock::same_file(&file, &layout.lock)? {
                if false {
                    return Err(FlowError::RootMoved { root: layout.root.clone() });
                }
                return Err(FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "the lock file was replaced while this reader opened it".into(),'
mutate $fl/operator.rs '    let out = if lock::same_file(file, &layout.lock)? {' '    let out = if true {'
# recover: waits for a guard before restoring a missing lock, restores a broken one, removes
# only the exact debris shapes no process holds.
mutate $fl/operator.rs '        let held_root = lock::lock_root(&layout.root, None, Mode::Exclusive, options.lock_wait)?;' '        let held_root = std::fs::File::open(&layout.root).map_err(FlowError::io(&layout.root))?;'
mutate $fl/operator.rs '            if named.is_none() {' '            if false {'
mutate $fl/operator.rs '        if layout::exists(&layout.lock)? {
            return Err(refused("A lock appeared' '        if false {
            return Err(refused("A lock appeared'
mutate $fl/operator.rs '        clear_debris(&layout, None)?;' ''
mutate $fl/projection.rs 'Ok(has_meta && get("epoch")?.as_deref() == Some(epoch))' 'Ok(has_meta)'
mutate $fl/layout.rs ' && !b.is_ascii_uppercase()' ''
mutate $fl/operator.rs '        let debris = clear_debris(&layout, named)?;' '        let debris = 0;'
mutate $fl/operator.rs 'file.strip_prefix(&stage).filter(|e| is_epoch(e))' 'file.strip_prefix(&stage)'
mutate $fl/operator.rs '            if meta.is_dir() && keep != Some(epoch) {' '            if keep != Some(epoch) {'
mutate $fl/operator.rs '            if meta.is_dir() && keep != Some(epoch) {' '            if meta.is_dir() {'
mutate $fl/operator.rs 'file.strip_prefix(p.as_str()).is_some_and(is_epoch)' 'file.strip_prefix(p.as_str()).is_some()'
mutate $fl/operator.rs '            && meta.is_file()' ''
mutate $fl/operator.rs '(Some(file_id(&meta)) == live || File::open(&path).is_ok_and(|f| f.try_lock().is_ok()))' 'File::open(&path).is_ok_and(|f| f.try_lock().is_ok())'
mutate $fl/operator.rs '(Some(file_id(&meta)) == live || File::open(&path).is_ok_and(|f| f.try_lock().is_ok()))' 'true'
mutate $fl/operator.rs '        if debris > 0 {' '        if false {'
mutate $fl/operator.rs '        let debris = debris + usize::from(layout::exists(&marker)?);
        let _ = std::fs::remove_file(&marker);' ''
mutate $fl/operator.rs '        layout::inspect(&layout)?;
        // A crash after' '        // A crash after'
# A fresh ledger is refused beside a live root before it touches anything, and re-checks under
# the lock.
mutate $fl/operator.rs '    if in_place()? {
        return Err(still_there());
    }
    pause!("fresh_checked");' '    pause!("fresh_checked");'
mutate $fl/operator.rs '        if in_place()? {
            return Err(still_there());
        }
        let epoch = random_epoch()?;' '        let epoch = random_epoch()?;'
# archive: destination checked first (parent, absent, outside the root, same filesystem), the
# root directory's lock taken as a writer does, the destination made before the marker.
mutate $fl/operator.rs '    let Ok(parent) = std::fs::canonicalize(parent) else {' '    let Ok(parent) = Ok::<_, std::io::Error>(parent.to_path_buf()) else {'
mutate $fl/operator.rs 'if existing.is_some() && !reuse {' 'if false {'
mutate $fl/operator.rs '        let reuse = existing.as_ref().is_some_and(|m| m.file_type().is_dir())
            && std::fs::read_dir(dest).is_ok_and(|mut d| d.next().is_none());' '        let reuse = false;'
mutate $fl/operator.rs 'existing.as_ref().is_some_and(|m| m.file_type().is_dir())' 'existing.is_some()'
mutate $fl/operator.rs '            && std::fs::read_dir(dest).is_ok_and(|mut d| d.next().is_none());' ';'
mutate $fl/operator.rs '    lock::take(&file, Mode::Exclusive, options.lock_wait, &layout.lock)?;' ''
mutate $fl/operator.rs '        if !lock::same_file(&file, &layout.lock)? {
            return Err(FlowError::LockLost {
                lock: layout.lock.clone(),
                detail: "the lock file was replaced while the archive opened it".into(),' '        if false {
            return Err(FlowError::LockLost {
                lock: layout.lock.clone(),
                detail: "the lock file was replaced while the archive opened it".into(),'
mutate $fl/operator.rs '        let State::Live { epoch, .. } = layout::inspect(&layout)? else {' '        let State::Live { epoch, .. } = layout::inspect(&layout).unwrap_or(State::Live { host: String::new(), epoch: String::new() }) else {'
mutate $fl/operator.rs '        if lock::root_id(&layout.root)? != held.id()? {' '        if false {'
mutate $fl/operator.rs '    if parent.starts_with(' '    if false && parent.starts_with('
mutate $fl/operator.rs 'if other_device(if reuse { dest } else { &parent }, &layout.parent)? {' 'if false {'
mutate $fl/operator.rs 'if other_device(if reuse { dest } else { &parent }, &layout.parent)? {' 'if other_device(&parent, &layout.parent)? {'
mutate $fl/operator.rs '        let held = lock::lock_root(&layout.root, None, Mode::Exclusive, options.lock_wait)?;' '        let held = crate::at::Dir::open_root(&layout.root)?;'
mutate $fl/operator.rs '        if !reuse {
            std::fs::create_dir(dest).map_err(FlowError::io(dest))?;
        }
        let marker = layout.archived_marker();
        std::fs::write(&marker, format!("{}\n{epoch}\n", dest.display())).map_err(FlowError::io(&marker))?;' '        let marker = layout.archived_marker();
        std::fs::write(&marker, format!("{}\n{epoch}\n", dest.display())).map_err(FlowError::io(&marker))?;
        if !reuse {
            std::fs::create_dir(dest).map_err(FlowError::io(dest))?;
        }'
mutate $fl/ledger.rs '    if layout::exists(&layout.archived_marker())? {
        return Err(FlowError::RootMoved { root: layout.root.clone() });
    }
    Ok(None)' '    Ok(None)'
# Item 3: retire.
mutate $fl/ledger.rs 'Some(retired) if retired.exists(id.as_str())? =>' 'Some(retired) if false && retired.exists(id.as_str())? =>'
mutate $fl/operator.rs '    if !instances.is_dir(id.as_str())? {' '    if false {'
# Item 8: the chain, torn tail (no newline only) against broken chain, reads write nothing, the projection.
mutate $fl/log.rs 'prev_event: last_hash.map(str::to_string),' 'prev_event: None,'
mutate $fl/log.rs 'if event.prev_event.as_deref() != want_prev {' 'if false {'
mutate $fl/log.rs 'if event.seq != want_seq {' 'if false {'
mutate $fl/log.rs '(FlowError::ChainBroken { instance: instance.to_string(), line: prefix.seq + 1, detail }, prefix.clone())' '(FlowError::TornTail { instance: instance.to_string(), verified_seq: prefix.seq, detail }, prefix.clone())'
mutate $fl/operator.rs 'file.set_len(prefix.len)' 'file.set_len(bytes.len() as u64)'
mutate $fl/projection.rs 'let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;' 'let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;'
mutate $fl/projection.rs 'if current(&conn, epoch)? { sync_with(&mut conn, root) }' 'if true { sync_with(&mut conn, root) }'
mutate $fl/projection.rs 'if cached.get(id.as_str()) != Some(&stat_key(root, id)) {' 'if false {'
mutate $fl/projection.rs '    for id in cached.keys().filter(|id| !seen.contains(*id)) {
        delete_row(&tx, id)?;
    }' ''
mutate $fl/projection.rs '    for id in &ids {
        write_row(&tx, &analyze(root, id))?;
    }' '    for id in &ids {
        let row = analyze(root, id);
        if row.state == "ok" {
            write_row(&tx, &row)?;
        }
    }'
mutate $fl/ledger.rs 'Ok(Summary { summary: from_log, cache })' 'Ok(Summary { summary: match &cache { CacheState::Disagrees(Some(c)) => c.clone(), _ => from_log }, cache })'
mutate $fl/ids.rs "} else if !value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {" '} else if false {'
mutate $fl/operator.rs '        if let Err(e) = std::fs::rename(&layout.root, dest.join(layout.name())) {
            let _ = std::fs::remove_file(&marker);' '        if let Err(e) = std::fs::rename(&layout.root, dest.join(layout.name())) {'
# Flow storage bounds (BRO-3633 PR 3b1): an event line, a log and an event count over their bounds
# are refused at append, and when an existing log is read or verified.
mutate $fl/log.rs '    if line_len > MAX_LINE {
        return Err(FlowError::TooLarge { what: "event line", size: line_len, limit: MAX_LINE });
    }
    let total' '    if line_len >= MAX_LINE {
        return Err(FlowError::TooLarge { what: "event line", size: line_len, limit: MAX_LINE });
    }
    let total'
mutate $fl/log.rs '    if line_len > MAX_LINE {
        return Err(FlowError::TooLarge { what: "event line", size: line_len, limit: MAX_LINE });
    }
    let total' '    if false {
        return Err(FlowError::TooLarge { what: "event line", size: line_len, limit: MAX_LINE });
    }
    let total'
mutate $fl/log.rs '    if total > MAX_LOG {' '    if total >= MAX_LOG {'
mutate $fl/log.rs '    if total > MAX_LOG {' '    if false {'
mutate $fl/log.rs '    if events >= MAX_EVENTS {' '    if events > MAX_EVENTS {'
mutate $fl/log.rs '    if events >= MAX_EVENTS {' '    if false {'
mutate $fl/ledger.rs '        log::fits(line.len() as u64, existing_len, meta.seq)?;' ''
mutate $fl/at.rs '        if bytes.len() as u64 > limit {' '        if bytes.len() as u64 >= limit {'
mutate $fl/at.rs '        if bytes.len() as u64 > limit {' '        if false {'
mutate $fl/log.rs '    if lines > MAX_EVENTS {' '    if lines >= MAX_EVENTS {'
mutate $fl/log.rs '    if lines > MAX_EVENTS {' '    if false {'
mutate $fl/log.rs '        if size > MAX_LINE {' '        if false {'
# Nesting: an append refuses a body the reader could not read back; whatever it takes reads back.
mutate $fl/log.rs '    if depth > MAX_NESTING {' '    if depth >= MAX_NESTING {'
mutate $fl/log.rs '    if depth > MAX_NESTING {' '    if false {'
mutate $fl/log.rs '        deepest = deepest.max(depth);' ''
mutate $fl/log.rs '        todo.extend(inner.into_iter().map(|v| (v, depth + 1)));' '        todo.extend(inner.into_iter().map(|v| (v, depth)));'
mutate $fl/ledger.rs '        log::shallow(&event.body)?;' ''

# Flow kernel (BRO-3633 PR 3b1): definitions, the compiler, guard checks and the read-only scheduler.
fk=crates/flow/src/kernel
# BRO-3870: terminal stays latched and all writes cross the refusal barrier.
mutate $fk/replay.rs 'let terminal = self.latched_at.is_some()' 'let terminal = false'
mutate $fk/write.rs '    if super::replay::latched(log, started)? {' '    if false && super::replay::latched(log, started)? {'
# Compile rejections: unknown references, loops without a bound, undeclared switch cases,
# effects without reconcile, repeated or malformed ids, phase 2 reuse, class rules, size.
mutate $fk/definition.rs '#[serde(deny_unknown_fields)]
pub(crate) struct NodeDef {' 'pub(crate) struct NodeDef {'
mutate $fk/compile.rs '        if !seen.insert(id) {' '        if false && !seen.insert(id) {'
mutate $fk/compile.rs '    unique("param", params.iter().map(|(name, _)| *name))?;' ''
mutate $fk/compile.rs '            unique("edge", edges.iter().map(|(e, _)| e.as_str()))?;' ''
mutate $fk/compile.rs '                unique("exit_map", codes.iter().map(String::as_str))?;' ''
mutate $fk/compile.rs '    if def.uses.is_some() {' '    if false {'
mutate $fk/compile.rs '    if def.templates.is_some() {' '    if false {'
mutate $fk/compile.rs '.find(|(_, n)| n.uses.is_some() && !matches!(n.class, ClassDef::Subflow | ClassDef::Map))' '.find(|_| false)'
mutate $fk/compile.rs "    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {" '    if id.is_empty() {'
mutate $fk/compile.rs '        plain("param", name)?;' ''
mutate $fk/compile.rs '        if f.all.is_empty() {' '        if false {'
mutate $fk/compile.rs '        if let Some(b) = f.all.iter().find(|b| !node_ids.contains(b.as_str())) {' '        if let Some(b) = f.all.iter().find(|_| false) {'
mutate $fk/compile.rs '.into_iter().find(|f| !allowed.contains(f))' '.into_iter().find(|_| false)'
mutate $fk/compile.rs '        Ok(s) if s > 0 => Ok(s),' '        Ok(s) => Ok(s),'
mutate $fk/compile.rs '                    if !parsed_needs.contains(&x) {' '                    if true {'
mutate $fk/compile.rs '    if yaml.len() > MAX_SOURCE {' '    if yaml.len() >= MAX_SOURCE {'
mutate $fk/compile.rs '    if yaml.len() > MAX_SOURCE {' '    if false {'
mutate $fk/compile.rs '    if bytes > ir::MAX_IR {' '    if bytes >= ir::MAX_IR {'
mutate $fk/compile.rs '    if bytes > ir::MAX_IR {' '    if false {'
mutate $fk/ir.rs '    if ir.ir_version != want {' '    if false {'
# An IR is written in the lowest version that expresses it: 3 with an effect that runs a
# command, 2 with a workdir, 1 with neither; version 3 needs a command on every effect.
mutate $fk/ir.rs '    } else if ir.workdir.is_some() {
        2' '    } else if false {
        2'
mutate $fk/ir.rs '    } else {
        1
    }
}' '    } else {
        2
    }
}'
mutate $fk/ir.rs '    } else if runs_effect {' '    } else if false {'
mutate $fk/ir.rs 'Class::Effect { run, .. } if !run.is_empty()));' 'Class::Effect { .. }));'
mutate $fk/ir.rs '                if ir.ir_version >= 3 {' '                if false {'
mutate $fk/ir.rs '    if ir.nodes.len() > MAX_NODES {' '    if ir.nodes.len() >= MAX_NODES {'
mutate $fk/ir.rs '    if ir.nodes.len() > MAX_NODES {' '    if false {'
mutate $fk/ir.rs '        if reads > MAX_FAN_IN {' '        if reads >= MAX_FAN_IN {'
mutate $fk/ir.rs '        if reads > MAX_FAN_IN {' '        if false {'
mutate $fk/ir.rs '                    read.insert(m);
                    read.extend(body(r));' '                    read.insert(m);'
mutate $fk/ir.rs '                _ if ir.repeats.contains_key(m) => read.extend(body(m)),' '                _ if ir.repeats.contains_key(m) => {}'
mutate $fk/ir.rs '        let reads = read.len();' '        let reads = n.needs.len();'
mutate $fk/ir.rs '        if r.max == 0 || r.max > MAX_REPEAT {' '        if r.max > MAX_REPEAT {'
mutate $fk/ir.rs '        if r.max == 0 || r.max > MAX_REPEAT {' '        if r.max == 0 {'
mutate $fk/ir.rs '        if r.body.is_empty() {' '        if false {'
mutate $fk/ir.rs '        for b in &r.body {
            node(&from, b)?;' '        for b in &r.body {'
mutate $fk/ir.rs 'if let Some(other) = membership.insert(b.as_str(), rid.as_str()) {' 'if let Some(other) = membership.insert(b.as_str(), rid.as_str()).filter(|_| false) {'
mutate $fk/ir.rs '        if let Some(target) = &r.on_exhausted {
            node(&from, target)?;' '        if let Some(target) = &r.on_exhausted {'
mutate $fk/ir.rs '            if r.body.contains(target) {' '            if false {'
mutate $fk/ir.rs '                Need::Node { node: m } | Need::Settled { node: m, .. } => {
                    node(&from, m)?;' '                Need::Node { node: m } | Need::Settled { node: m, .. } => {
                    let _ = m;'
mutate $fk/ir.rs '        if n.retry == Some(0) {' '        if false {'
mutate $fk/ir.rs '                Class::Choice { edges, .. } => edges.contains_key(&case.value),' '                Class::Choice { .. } => true,'
mutate $fk/ir.rs '                Class::Observe { exit_map, .. } => exit_map.iter().any(|e| e.value == case.value),' '                Class::Observe { .. } => true,'
mutate $fk/ir.rs '                _ => false,
            };' '                _ => true,
            };'
mutate $fk/ir.rs '            if argv.is_empty() {' '            if false {'
mutate $fk/ir.rs '                if fresh_for.is_none() && inputs.is_empty() {' '                if false {'
mutate $fk/ir.rs '                if exit_map.is_empty() {' '                if false {'
mutate $fk/ir.rs '                        Input::Param { name } => param(&from, name)?,' '                        Input::Param { .. } => {}'
mutate $fk/ir.rs '                        Input::Node { node: m } => {
                            node(&from, m)?;' '                        Input::Node { node: m } => {'
mutate $fk/ir.rs '                            if !n.needs.contains(&Need::Node { node: m.clone() }) {' '                            if false {'
mutate $fk/ir.rs '                if edges.is_empty() {' '                if false {'
mutate $fk/ir.rs '                if reconcile.is_empty() {' '                if false {'
mutate $fk/ir.rs '                if ask.trim().is_empty() {' '                if false {'
# The topology: one pass refuses cycles (through needs, switches, repeat bodies, and a body node
# needed from outside its repeat) and chains deeper than MAX_DEPTH. Without it a cyclic pin
# recurses until the stack overflows.
mutate $fk/ir.rs '    topology(ir)
}' '    Ok(())
}' 'stack overflow'
mutate $fk/ir.rs '    if finished == deps.len() {' '    if true {' 'stack overflow'
mutate $fk/ir.rs '        if d > MAX_DEPTH {' '        if false {'
mutate $fk/ir.rs '                set.insert(format!("r:{repeat}"));' ''
mutate $fk/ir.rs '                set.insert(format!("r:{r}"));' ''
mutate $fk/ir.rs 'let on: Vec<&str> = on.chain(n.switch.as_ref().map(|c| c.on.as_str())).collect();' 'let on: Vec<&str> = on.collect();'
mutate $fk/ir.rs '        deps.entry(format!("r:{rid}")).or_default().extend(r.body.iter().map(|b| format!("n:{b}")));' '        deps.entry(format!("r:{rid}")).or_default();'
# Guards: checked at compile time, refused when they could recurse, run unbounded generators,
# read the clock or environment, have an effect or repeat strings.
mutate $fk/compile.rs '    check_guards(&ir)?;' ''
mutate $fk/compile.rs '            check(format!("repeat {rid} until"), until)?;' '            let _ = until;'
mutate $fk/compile.rs '                    check(format!("node {id} edge {edge}"), g)?;' '                    let _ = (edge, g);'
mutate $fk/compile.rs '                    check(format!("node {id} precondition {i}"), g)?;' '                    let _ = (i, g);'
mutate $fk/jq.rs '        Tok::Word if BANNED_WORDS.contains(s) => Some(*s),' '        Tok::Word if false => Some(*s),'
mutate $fk/jq.rs "        Tok::Sym if s.starts_with('*') => Some(*s)," '        Tok::Sym if false => Some(*s),'
mutate $fk/jq.rs '        Tok::Block(inner) => banned(inner),' '        Tok::Block(_) => None,'
mutate $fk/jq.rs '            StrPart::Term(t) => banned(std::slice::from_ref(t)),' '            StrPart::Term(_) => None,'
mutate $fk/replay.rs '                ir::ParamType::String => value.is_string(),' '                ir::ParamType::String => true,'
mutate $fk/ir.rs '        param("types", name)?;' '        let _ = name;'
mutate $fk/replay.rs '            if !valid {' '            if false {'
mutate $fk/asks.rs '            super::write::fill(&started.ir, &started.params, ask, MAX_ASK_BODY).map_err(invalid)?,' '            ask.clone(),'
mutate $fk/asks.rs 'seen.required_body_fields.iter().find(|name| !filing.body.get(*name).is_some_and(|v| !v.is_null()))' 'seen.required_body_fields.iter().find(|_| false)'
mutate $fk/replay.rs '                        rec.and_then(|r| r.body.get("ask").and_then(Value::as_str))' '                        None::<&str>'
# start: params that do not fit are refused before anything is written; null is absent; params
# have a byte bound so a flow that compiles can always start.
mutate $fk/replay.rs '.find(|(name, required)| **required && !supplied(params, name))' '.find(|_| false)'
mutate $fk/replay.rs '    if let Some(name) = given.keys().find(|k| !ir.params.contains_key(*k)) {' '    if let Some(name) = given.keys().find(|_| false) {'
mutate $fk/replay.rs '    params.get(name).is_some_and(|v| !v.is_null())' '    params.get(name).is_some()'
mutate $fk/replay.rs '    if bytes > ir::MAX_PARAMS {' '    if bytes >= ir::MAX_PARAMS {'
mutate $fk/replay.rs '    if bytes > ir::MAX_PARAMS {' '    if false {'
mutate $fk/replay.rs '    if depth >= crate::log::MAX_NESTING {' '    if depth > crate::log::MAX_NESTING {'
mutate $fk/replay.rs '    if depth >= crate::log::MAX_NESTING {' '    if false {'
# The pin: a Started first, a pinned IR of this version that validates (without it a cyclic pin
# recurses until the stack overflows), matches its hash and is the flow it names.
mutate $fk/replay.rs '    if first.kind != Started::KIND {' '    if false {'
mutate $fk/replay.rs '    ir::validate(&started.ir)
        .map_err(|e| malformed(log, first.seq, format!("the pinned IR does not validate ({e})")))?;' '' 'stack overflow'
mutate $fk/replay.rs '    if ir::content_hash(&started.ir)? != started.ir_hash {' '    if false {'
mutate $fk/replay.rs '    if started.flow != format!("{}@{}", started.ir.flow, started.ir.version) {' '    if false {'
# Acceptance, in log order: kernel kinds only, a declared node, its current iteration, the right
# class, a declared edge, an enabled node not already done at the event's own clock, verdicts
# for a settled current iteration of a repeat with an until, once per body.
mutate $fk/replay.rs '        if !kinds.contains(&e.kind.as_str()) {' '        if false {'
mutate $fk/replay.rs 'let Some((id, node)) = ir.nodes.get_key_value(&subject.node) else {' 'let Some((id, node)) = ir.nodes.get_key_value(&subject.node).or_else(|| ir.nodes.iter().next()) else {'
mutate $fk/replay.rs 'let Some(i) = self.current(id).filter(|i| self.iteration(id, *i) == subject.iteration) else {' 'let Some(i) = self.current(id) else {'
mutate $fk/replay.rs '                Phase::Exhausted(_) => None,' '                Phase::Exhausted(i) => Some(*i),'
mutate $fk/replay.rs '                    Class::Choice { .. } => return Ok(Err("wrong_class")),' '                    Class::Choice { .. } => (None, None),'
mutate $fk/replay.rs 'let Class::Choice { edges, .. } = &node.class else { return Ok(Err("wrong_class")) };' 'let Class::Choice { edges, .. } = &node.class else { return Ok(Ok(Change::Inert)) };'
mutate $fk/replay.rs '                if !edges.contains_key(&c.edge) {' '                if false {'
mutate $fk/replay.rs 'match exit.and_then(|x| exit_map.iter().find(|m| m.exit == x)) {' 'match exit.or(Some(0)).and_then(|x| exit_map.iter().find(|m| m.exit == x)) {'
mutate $fk/replay.rs 'exit_map.iter().find(|m| m.exit == x)' 'exit_map.iter().find(|_| true)'
mutate $fk/replay.rs '        if !core.enabled {' '        if false {'
mutate $fk/replay.rs '        if eval.seen(key, &core).state == State::Done && !matches!(node.class, Class::Observe { .. }) {' '        if false {'
mutate $fk/replay.rs '        if eval.seen(key, &core).state == State::Done && !matches!(node.class, Class::Observe { .. }) {' '        if eval.seen(key, &core).state == State::Done {'
mutate $fk/replay.rs '        let mut eval = Eval::new(self, at);
        let core = eval.node(id, i);' '        let mut eval = Eval::new(self, Timestamp::MAX);
        let core = eval.node(id, i);'
mutate $fk/replay.rs '        if r.until.is_none() {' '        if false {'
mutate $fk/replay.rs '        if self.phases.get(rid) != Some(&Phase::At(g.iteration)) {' '        if false {'
mutate $fk/replay.rs '        if !eval.settled(rid, g.iteration) {' '        if false {'
mutate $fk/replay.rs '        if self.verdicts.get(&(rid, g.iteration)) == Some(&judged) {' '        if false {'
mutate $fk/replay.rs 'e.at.parse().map_err(|_| malformed(log, e.seq, format!("{} is not a timestamp", e.at)))?;' 'e.at.parse().unwrap_or(Timestamp::UNIX_EPOCH);'
# Repeats: a true verdict holds only for the body it judged; a false one moves the repeat on; it
# exhausts at max; a body that never runs is unreachable; a node not taken settles its iteration;
# a verdict is a change that can settle another repeat.
mutate $fk/replay.rs '        if g.holds {' '        if true {'
mutate $fk/replay.rs '            return Ok(self.guarded(g, at).map(|()| Change::State));' '            return Ok(self.guarded(g, at).map(|()| Change::Inert));'
mutate $fk/replay.rs '                    && *judged == self.body_digest(rid, i)' '                    && true'
mutate $fk/replay.rs 'e.digest.as_deref().filter(|_| e.satisfies)' 'e.digest.as_deref()'
mutate $fk/replay.rs '        if i.saturating_add(1) >= max { Phase::Exhausted(i) } else { Phase::At(i + 1) }' '        Phase::At(i + 1)'
mutate $fk/replay.rs '        evals.iter().all(|e| e.dead || e.satisfies) && !evals.iter().all(|e| e.dead)' '        evals.iter().all(|e| e.satisfies) && !evals.iter().all(|e| e.dead)'
mutate $fk/replay.rs '        evals.iter().all(|e| e.dead || e.satisfies) && !evals.iter().all(|e| e.dead)' '        evals.iter().all(|e| e.dead || e.satisfies)'
mutate $fk/replay.rs 'if self.body(rid).iter().all(|b| self.node(b, i).dead) {' 'if false {'
mutate $fk/replay.rs '                let awaiting_verdict = state == RepeatState::Running && eval.settled(rid, iteration);' '                let awaiting_verdict = state == RepeatState::Running;'
mutate $fk/replay.rs 'NodeStatus { state: State::Exhausted, class, iteration, unmet, inputs: BTreeMap::new() };' 'NodeStatus { state: State::Blocked, class, iteration, unmet, inputs: BTreeMap::new() };'
mutate $fk/replay.rs '            Loop::Exhausted(_) => Dep::Dead(Reason::RepeatExhausted { repeat: rid.to_string() }),' '            Loop::Exhausted(_) => Dep::Waits(Reason::RepeatRunning { repeat: rid.to_string() }),'
mutate $fk/replay.rs '            Loop::Done(j) => Dep::Eval(self.node(m, j)),' '            Loop::Done(_) => Dep::Waits(Reason::RepeatRunning { repeat: rid.to_string() }),'
mutate $fk/compile.rs '            node.needs.push(Need::Exhausted { repeat: rid.clone() });' ''
mutate $fk/replay.rs '                    Loop::Exhausted(_) => kill(&mut out, Reason::RepeatExhausted { repeat: r.clone() }),' '                    Loop::Exhausted(_) => push(&mut out, Reason::RepeatExhausted { repeat: r.clone() }),'
mutate $fk/replay.rs '                    Loop::Done(_) => kill(&mut out, Reason::RepeatFinished { repeat: r.clone() }),' '                    Loop::Done(_) => push(&mut out, Reason::RepeatFinished { repeat: r.clone() }),'
# Needs, the fork join, switches, dead branches; receipts done only while what they consumed,
# transitively, is current and fresh.
mutate $fk/compile.rs '            branches.iter().map(|b| Need::Node { node: b.clone() }).collect()' '            Vec::new()'
mutate $fk/replay.rs '                } else if !e.satisfies {' '                } else if false {'
mutate $fk/replay.rs '                    out.dead = true;
                    out.reasons.push(Reason::Unreachable { node: m.to_string() });' '                    out.reasons.push(Reason::Unreachable { node: m.to_string() });'
mutate $fk/replay.rs '                out.observed.extend(e.observed.iter().copied());
                // A node' '                // A node'
mutate $fk/replay.rs '                            out.observed.extend(e.observed.iter().copied());' ''
mutate $fk/replay.rs '                        out.consumed.insert(Cow::Borrowed(r.as_str()), judged);' ''
mutate $fk/replay.rs '            && e.value.as_deref() != Some(case.value.as_str())' '            && false'
mutate $fk/replay.rs '        if let Some(failure) = &r.failure {' '        if let Some(failure) = r.failure.as_ref().filter(|_| false) {'
mutate $fk/replay.rs '            if r.inputs.get(input.as_ref()).map(String::as_str) != Some(&**d) {' '            if false {'
mutate $fk/replay.rs '        out.satisfies = out.reasons.is_empty();' '        out.satisfies = true;'
mutate $fk/replay.rs '            out.observed.insert((id, i));' ''
mutate $fk/replay.rs '        (age > secs(*f) || age.is_negative()).then_some(age)' '        (age >= secs(*f) || age.is_negative()).then_some(age)'
mutate $fk/replay.rs '        (age > secs(*f) || age.is_negative()).then_some(age)' '        (age > secs(*f)).then_some(age)'
mutate $fk/replay.rs '        (age > secs(*f) || age.is_negative()).then_some(age)' '        age.is_negative().then_some(age)'
mutate $fk/replay.rs '                reasons.extend(stale.iter().filter(|s| *s != id).map(|s| Reason::Stale { node: s.clone() }));' ''
mutate $fk/replay.rs '            Form::Open if !stale.is_empty() => {' '            Form::Open if false => {'
mutate $fk/replay.rs '        let digest = Rc::from(receipt_digest(outputs, value.as_deref()));' '        let digest = Rc::from(receipt_digest(outputs, None));'
mutate $fk/replay.rs 'let rerun = s.state == State::Stale && stale.get(&id).is_some_and(|set| set.iter().all(|s| *s == id));' 'let rerun = s.state == State::Stale;'
mutate $fk/replay.rs 'let rerun = s.state == State::Stale && stale.get(&id).is_some_and(|set| set.iter().all(|s| *s == id));' 'let rerun = false;'
mutate $fk/replay.rs '            Some(Class::Human { ask, .. }) => {' '            Some(Class::Human { ask, .. }) if false => {'
mutate $fk/replay.rs '    SignedDuration::from_secs(i64::try_from(s).unwrap_or(i64::MAX))' '    SignedDuration::from_mins(i64::try_from(s / 60).unwrap_or(i64::MAX))'
# Read-path bounds: inert and rejected events cost no evaluation; cores (evaluations without the
# clock) are kept across events, dropped downstream of a receipt with new content, and all
# dropped when a repeat moves or is judged; a re-run with the same result drops nothing.
mutate $fk/replay.rs '                Ok(Change::Inert) => {}' '                Ok(Change::Inert) => fold.advance(at),'
mutate $fk/replay.rs '        if !same {
            self.invalidate(id);
        }' ''
mutate $fk/replay.rs '            old.digest == receipt.digest && old.failure == receipt.failure && old.inputs == receipt.inputs' '            old.digest == receipt.digest && old.failure == receipt.failure'
mutate $fk/replay.rs '                    digests.retain(|(rid, _), _| rid != r);' ''
mutate $fk/replay.rs '                    reads.extend(body(repeat).iter().map(String::as_str))' '                    let _ = repeat;'
mutate $fk/replay.rs '                Need::Repeat { repeat } | Need::Exhausted { repeat } => {
                    reads.extend(body(repeat).iter().map(String::as_str))
                }' '                Need::Repeat { repeat } => reads.extend(body(repeat).iter().map(String::as_str)),
                Need::Exhausted { .. } => {}'
mutate $fk/replay.rs '                reads.extend(body(r).iter().map(String::as_str));' ''
mutate $fk/replay.rs '        let mut reads: Vec<&str> = n.switch.iter().map(|c| c.on.as_str()).collect();' '        let mut reads: Vec<&str> = Vec::new();'
mutate $fk/replay.rs '            self.forget();
            self.verdicts.insert((rid, g.iteration), judged);' '            self.verdicts.insert((rid, g.iteration), judged);'
mutate $fk/replay.rs '            self.forget();
            self.phases.insert(rid, next);' '            self.phases.insert(rid, next);'
mutate $fk/replay.rs '            self.forget();
            self.phases.extend(moves);' '            self.phases.extend(moves);'
# Positive controls: a replay that ran a command, judged a repeat from its guard, or was not a
# function of the log and the clock fails the tests that say it never does.
mutate $fk/replay.rs '        let fold = self.fold;
        let ir: &'"'"'a Ir = fold.ir;
        let Some(n) = ir.nodes.get(id) else {' '        let fold = self.fold;
        let ir: &'"'"'a Ir = fold.ir;
        if let Some(Class::Pure { run }) = ir.nodes.get(id).map(|n| &n.class) {
            let _ = std::process::Command::new(&run[0]).args(&run[1..]).status();
        }
        let Some(n) = ir.nodes.get(id) else {'
mutate $fk/replay.rs '                if let Some(judged) = self.fold.verdicts.get(&(rid, i))
                    && *judged == self.body_digest(rid, i)
                {' '                if self.fold.ir.repeats.get(rid).and_then(|r| r.until.as_deref()).is_some_and(|g| super::jq::check(g).is_ok()) {'
mutate $fk/replay.rs '            seq: log.seq(),
            terminal,' '            seq: jiff::Timestamp::now().as_nanosecond() as u64,
            terminal,'
# Flow writers (BRO-3633 PR 3b2a): ownership, claims, tokens, leases, receipts.
# Ownership: a marker (non-empty) to write anything, start included; only the owner's session
# and marker together; an instance with no recorded owner takes no write.
mutate $fk/write.rs '    let marker = session.owner_marker().filter(|m| !m.is_empty()).ok_or(Refusal::NoOwnerMarker)?;' '    let marker = session.owner_marker().ok_or(Refusal::NoOwnerMarker)?;'
mutate $fk/replay.rs '    let owner = write::owner(session)?;
    let owner_session = Some(owner.session.to_string());
    let owner_marker = Some(owner.marker_sha256.clone());
    check_params(flow.ir(), &params)?;
    let instance = InstanceId::new(format!("fi_{}", random_epoch()?))?;
    let started = Started {
        flow: flow.name(),
        ir_hash: flow.hash().to_string(),
        ir: flow.ir().clone(),
        params,
        owner: Some(owner),' '    let owner = write::owner(session).ok();
    let owner_session = owner.as_ref().map(|o| o.session.to_string());
    let owner_marker = owner.as_ref().map(|o| o.marker_sha256.clone());
    check_params(flow.ir(), &params)?;
    let instance = InstanceId::new(format!("fi_{}", random_epoch()?))?;
    let started = Started {
        flow: flow.name(),
        ir_hash: flow.hash().to_string(),
        ir: flow.ir().clone(),
        params,
        owner,'
mutate $fk/write.rs '    let Some(owner) = &owners.owner else {' '    let Some(owner) = owners.owner.as_ref().or(Some(&me)) else {'
mutate $fk/write.rs '    if !same_owner(owner, &me) {' '    if false {'
mutate $fk/write.rs '    stored.marker_sha256 == me.marker_sha256 && stored.session.canonical(host) == me.session.canonical(host)' '    stored.marker_sha256 == me.marker_sha256'
mutate $fk/write.rs '    stored.marker_sha256 == me.marker_sha256 && stored.session.canonical(host) == me.session.canonical(host)' '    stored.session.canonical(host) == me.session.canonical(host)'
mutate $fk/write.rs '    } else if started.parent_ref.is_none() {
        check_owner(&log, &started, instance, session)?;
    } else {' '    } else if started.parent_ref.is_none() {
    } else {'
mutate $fk/write.rs '    } else {
        Some(check_owner(&log, &started, instance, session)?)
    };
    let claims = Claims::fold(&log)?;' '    } else {
        Some(super::adoption::owners(&log, &started)?)
    };
    let claims = Claims::fold(&log)?;'
# The clock (P20 round 2): every write reads the wall clock itself, under the lock, right before
# its checks; a run is stamped with its start and judged after it at a fresh read. A clock ahead
# of or behind the wall clock, or a run's end taken as its start plus a monotonic duration (which
# stops while the machine sleeps), is killed.
# The clock itself (P20 round 3): `clock::now` is one code path in every build, the wall clock;
# only the crate's own unit-test binary passes it through a test clock (`cfg(test)`). A frozen
# clock, or one an hour ahead or behind, is killed by a test that reads it with no test clock.
mutate $fl/clock.rs '    let wall = Timestamp::now();' '    let wall = Timestamp::constant(1_762_560_000, 0);'
mutate $fl/clock.rs '    let wall = Timestamp::now();' '    let wall = Timestamp::now() + jiff::SignedDuration::from_hours(1);'
mutate $fl/clock.rs '    let wall = Timestamp::now();' '    let wall = Timestamp::now() - jiff::SignedDuration::from_hours(1);'
mutate $fk/write.rs '    let now = wall(&log)?;
    let Some(n) = started.ir.nodes.get(node) else {' '    let now = wall(&log)? - SignedDuration::from_secs(30);
    let Some(n) = started.ir.nodes.get(node) else {'
mutate $fk/write.rs '    let now = wall(&log)?;
    let Some(n) = started.ir.nodes.get(node) else {' '    let now = wall(&log)? + SignedDuration::from_secs(30);
    let Some(n) = started.ir.nodes.get(node) else {'
mutate $fk/write.rs '    let now = wall(&log)?;
    let held = hold(log, session, &instance, &sha, now)?;
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
    let lease_until' '    let now = wall(&log)? + SignedDuration::from_secs(30);
    let held = hold(log, session, &instance, &sha, now)?;
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
    let lease_until'
mutate $fk/write.rs '    let now = wall(&log)?;
    let mut held = name(hold(log, session, &instance, &sha, now)?);
    check_verb(&held, false)?;' '    let now = wall(&log)? - SignedDuration::from_secs(30);
    let mut held = name(hold(log, session, &instance, &sha, now)?);
    check_verb(&held, false)?;'
mutate $fk/write.rs '    drop(guard);
    let ran_at = clock::now();' '    drop(guard);
    let ran_at = clock::now() + SignedDuration::from_secs(30);'
mutate $fk/write.rs '    let after = wall(&log)?;' '    let after = wall(&log)? - SignedDuration::from_secs(30);'
mutate $fk/write.rs '    let ran_at = clock::now();
    let feed = Feed { search: Search::Trusted, stdin: plan.stdin.as_deref(), extra_env: &[] };
    let (ran, fence_commit_err) = match effect_fence_cfg {
        Some(cfg) => run_fenced_effect(&plan, limits, cfg, &outputs)?,
        None => (
            match &plan.snapshot {
                Some(commit) => snapshot::run_in(&plan.cwd, commit, &plan.argv, limits, plan.stdin.as_deref()),
                None => exec::run(&plan.argv, &plan.cwd, limits, feed),
            },
            None,
        ),
    };
    pause!("command_ran");

    // Everything again, under the lock, against the log as it is now and the clock read again.
    let mut guard = lock_instance_or_parent(ledger, &instance)?;
    let log = guard.log(&instance)?;
    let after = wall(&log)?;' '    let ran_at = clock::now();
    let began = std::time::Instant::now();
    let feed = Feed { search: Search::Trusted, stdin: plan.stdin.as_deref(), extra_env: &[] };
    let (ran, fence_commit_err) = match effect_fence_cfg {
        Some(cfg) => run_fenced_effect(&plan, limits, cfg, &outputs)?,
        None => (
            match &plan.snapshot {
                Some(commit) => snapshot::run_in(&plan.cwd, commit, &plan.argv, limits, plan.stdin.as_deref()),
                None => exec::run(&plan.argv, &plan.cwd, limits, feed),
            },
            None,
        ),
    };
    pause!("command_ran");

    // Everything again, under the lock, against the log as it is now and the clock read again.
    let mut guard = lock_instance_or_parent(ledger, &instance)?;
    let log = guard.log(&instance)?;
    let after = ran_at + SignedDuration::try_from(began.elapsed()).unwrap_or(SignedDuration::ZERO);'
# A wall clock that stepped back below the instance's last event is refused, in claim, in every
# token use, and after a run.
mutate $fk/write.rs '    if now < at {' '    if false {'
mutate $fk/write.rs '    let now = wall(&log)?;
    let Some(n) = started.ir.nodes.get(node) else {' '    let now = clock::now();
    let Some(n) = started.ir.nodes.get(node) else {'
mutate $fk/write.rs '    let now = wall(&log)?;
    let held = hold(log, session, &instance, &sha, now)?;
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
    let lease_until' '    let now = clock::now();
    let held = hold(log, session, &instance, &sha, now)?;
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
    let lease_until'
mutate $fk/write.rs '    let now = wall(&log)?;
    let mut held = name(hold(log, session, &instance, &sha, now)?);
    check_verb(&held, false)?;' '    let now = clock::now();
    let mut held = name(hold(log, session, &instance, &sha, now)?);
    check_verb(&held, false)?;'
mutate $fk/write.rs '    let after = wall(&log)?;' '    let after = clock::now();'
# Claims: every class but human, an enabled node only (out of order and write-time freshness),
# one live claim per node, attempts counted per node and iteration with checked arithmetic.
mutate $fk/write.rs '    if matches!(n.class, Class::Human { .. }) {' '    if false {'
mutate $fk/write.rs '    let Some(enabled) = next.enabled.iter().find(|e| e.node == node) else {' '    let Some(enabled) = next.enabled.iter().find(|e| e.node == node).or(next.enabled.first()) else {'
mutate $fk/write.rs '            p.inputs.iter().filter(|(k, _)| !is_internal_claim_key(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        if !p.spent && now < p.lease_until && prior_inputs_clean == enabled.inputs {' '            p.inputs.iter().filter(|(k, _)| !is_internal_claim_key(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        if now < p.lease_until && prior_inputs_clean == enabled.inputs {'
mutate $fk/write.rs '            p.inputs.iter().filter(|(k, _)| !is_internal_claim_key(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        if !p.spent && now < p.lease_until && prior_inputs_clean == enabled.inputs {' '            p.inputs.iter().filter(|(k, _)| !is_internal_claim_key(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        if !p.spent && now <= p.lease_until && prior_inputs_clean == enabled.inputs {'
mutate $fk/write.rs '            p.inputs.iter().filter(|(k, _)| !is_internal_claim_key(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        if !p.spent && now < p.lease_until && prior_inputs_clean == enabled.inputs {' '            p.inputs.iter().filter(|(k, _)| !is_internal_claim_key(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        if !p.spent && now < p.lease_until {'
mutate $fk/write.rs '    let last = prior.map_or(0, |p| p.attempt);' '    let last: u32 = 0;'
mutate $fk/write.rs '    let attempt = last.checked_add(1).ok_or_else(' '    let attempt = Some(last.wrapping_add(1)).ok_or_else('
mutate $fk/write.rs '                    if c.attempt <= last {' '                    if false {'
mutate $fk/write.rs '        token_sha256: line_hash(token.as_bytes()),' '        token_sha256: token.clone(),'
# Leases: the node's heartbeat, bounded; a checked clock; a heartbeat moves the lease.
mutate $fk/write.rs '    secs(node.class.wait().map_or(DEFAULT_LEASE_SECS, |w| w.heartbeat).min(MAX_LEASE_SECS))' '    secs(node.class.wait().map_or(DEFAULT_LEASE_SECS, |w| w.heartbeat))'
mutate $fk/write.rs '    secs(node.class.wait().map_or(DEFAULT_LEASE_SECS, |w| w.heartbeat).min(MAX_LEASE_SECS))' '    secs(DEFAULT_LEASE_SECS)'
mutate $fk/write.rs '    now.checked_add(lease).map_err(|_| Refusal::ClockOutOfRange)' '    Ok(now.checked_add(lease).unwrap_or(now))'
mutate $fk/write.rs '                        rec.lease_until = lease_until;' ''
mutate $fk/write.rs '                    if let Some(sha) = claims.by_attempt.get(&(h.node, h.iteration, h.attempt)).cloned()' '                    if let Some(sha) = claims.latest.get(&(h.node, h.iteration)).cloned()'
# Tokens: bounded; a spent token is refused; a lease ends at its time, or when a later claim
# took the node; the claim's iteration must be current (not moved on, not exhausted) and its
# inputs unchanged; a receipt of the claim's attempt spends it.
mutate $fk/write.rs '    if token.len() > MAX_TOKEN {' '    if token.len() >= MAX_TOKEN {'
mutate $fk/write.rs '    if token.len() > MAX_TOKEN {' '    if false {'
mutate $fk/write.rs '    if rec.spent {' '    if false {'
mutate $fk/write.rs '                Completed::KIND => {
                    let c: Completed = parse(log, e.seq, &e.kind, &e.body)?;
                    if let Some(sha) = claims.by_attempt.get(&(c.node, c.iteration, c.attempt)).cloned()
                        && let Some(rec) = claims.recs.get_mut(&sha)
                    {
                        rec.spent = true;' '                Completed::KIND => {
                    let c: Completed = parse(log, e.seq, &e.kind, &e.body)?;
                    if let Some(sha) = claims.by_attempt.get(&(c.node, c.iteration, c.attempt)).cloned()
                        && let Some(rec) = claims.recs.get_mut(&sha)
                    {'
mutate $fk/write.rs '                Chosen::KIND => {
                    let c: Chosen = parse(log, e.seq, &e.kind, &e.body)?;
                    if let Some(sha) = claims.by_attempt.get(&(c.node, c.iteration, c.attempt)).cloned()
                        && let Some(rec) = claims.recs.get_mut(&sha)
                    {
                        rec.spent = true;' '                Chosen::KIND => {
                    let c: Chosen = parse(log, e.seq, &e.kind, &e.body)?;
                    if let Some(sha) = claims.by_attempt.get(&(c.node, c.iteration, c.attempt)).cloned()
                        && let Some(rec) = claims.recs.get_mut(&sha)
                    {'
mutate $fk/write.rs '    if !is_latest_token || now >= rec.lease_until {' '    if now >= rec.lease_until {'
mutate $fk/write.rs '    if !is_latest_token || now >= rec.lease_until {' '    if !is_latest_token || now > rec.lease_until {'
mutate $fk/write.rs '    if !is_latest_token || now >= rec.lease_until {' '    if !is_latest_token {'
mutate $fk/write.rs '    if *iteration != rec.iteration || state == Some(State::Exhausted) {' '    if state == Some(State::Exhausted) {'
mutate $fk/write.rs '    if *iteration != rec.iteration || state == Some(State::Exhausted) {' '    if *iteration != rec.iteration {'
mutate $fk/write.rs '    if *inputs != rec_inputs_clean {' '    if false {'
# Complete: limits and outputs bounded; enabled (fresh) before and after the run; the flows
# lock released while the command runs; everything checked again after it at the clock read
# again; only the command's own exit status makes a receipt.
mutate $fk/write.rs '    limits.check().map_err(|detail| Refusal::InvalidLimits { detail })?;' ''
mutate $fk/write.rs '    check_outputs(outputs)?;' ''
mutate $fk/write.rs '    if !(outputs.is_object() || outputs.is_null()) {' '    if false {'
mutate $fk/write.rs '    if bytes > MAX_OUTPUTS {' '    if bytes >= MAX_OUTPUTS {'
mutate $fk/write.rs '    if bytes > MAX_OUTPUTS {' '    if false {'
mutate $fk/write.rs '    if depth >= MAX_NESTING {' '    if depth > MAX_NESTING {'
mutate $fk/write.rs '    if depth >= MAX_NESTING {' '    if false {'
mutate $fk/write.rs '    if !held.next.enabled.iter().any(|e| e.node == held.rec.node) {' '    if false {'
mutate $fk/write.rs '    drop(guard);
    let ran_at = clock::now();
    let feed = Feed { search: Search::Trusted, stdin: plan.stdin.as_deref(), extra_env: &[] };
    let (ran, fence_commit_err) = match effect_fence_cfg {
        Some(cfg) => run_fenced_effect(&plan, limits, cfg, &outputs)?,
        None => (
            match &plan.snapshot {
                Some(commit) => snapshot::run_in(&plan.cwd, commit, &plan.argv, limits, plan.stdin.as_deref()),
                None => exec::run(&plan.argv, &plan.cwd, limits, feed),
            },
            None,
        ),
    };' '    let ran_at = clock::now();
    let feed = Feed { search: Search::Trusted, stdin: plan.stdin.as_deref(), extra_env: &[] };
    let (ran, fence_commit_err) = match effect_fence_cfg {
        Some(cfg) => run_fenced_effect(&plan, limits, cfg, &outputs)?,
        None => (
            match &plan.snapshot {
                Some(commit) => snapshot::run_in(&plan.cwd, commit, &plan.argv, limits, plan.stdin.as_deref()),
                None => exec::run(&plan.argv, &plan.cwd, limits, feed),
            },
            None,
        ),
    };
    drop(guard);'
mutate $fk/write.rs '    let held = name(hold(log, session, &instance, &sha, after)?);' '    let _ = (log, after);
    let held = held;'
mutate $fk/write.rs '    let after = wall(&log)?;' '    let after = now;'
mutate $fk/write.rs '    // The command and its input are bound to the pinned IR, params and claim inputs.
    if let Err(unfit) = prepare(&held, &outputs) {' '    // The command and its input are bound to the pinned IR, params and claim inputs.
    if let Err(unfit) = Ok::<(), Unfit>(()) {'
mutate $fk/write.rs '    let Some(exit) = code else {' '    let Some(exit) = code.or(Some(0)) else {'
mutate $fk/write.rs 'Class::Observe { exit_map, .. } => (!exit_map.iter().any(|m| m.exit == exit))' 'Class::Observe { exit_map, .. } => (!exit_map.iter().any(|_| true))'
mutate $fk/write.rs '        _ => (exit != 0).then(' '        _ => false.then('
# A receipt that could never fit an event line is refused before the command runs: the bound
# counts the widest exit status, the outputs and a 256-byte margin, accepted at the line's bound
# and refused one byte over.
mutate $fk/write.rs '    if size > MAX_LINE as usize {' '    if false {'
mutate $fk/write.rs '    if size > MAX_LINE as usize {' '    if size >= MAX_LINE as usize {'
mutate $fk/write.rs 'const RECEIPT_ROOM: usize = 256;' 'const RECEIPT_ROOM: usize = 255;'
mutate $fk/write.rs 'const RECEIPT_ROOM: usize = 256;' 'const RECEIPT_ROOM: usize = 257;'
mutate $fk/write.rs 'VerifyRecord { argv: argv.to_vec(), exit: i32::MIN,' 'VerifyRecord { argv: argv.to_vec(), exit: 0,'
mutate $fk/write.rs '    let body = serde_json::to_vec(&receipt(held, session, outputs.clone(), verify)).map(|b| b.len());' '    let body = serde_json::to_vec(&receipt(held, session, Value::Null, verify)).map(|b| b.len());'
# An observation's freshness counts from its run's start, never later than its append.
mutate $fk/replay.rs '                        ran.map_or(at, |ran| ran.min(at))' '                        at'
mutate $fk/replay.rs '                        ran.map_or(at, |ran| ran.min(at))' '                        ran.map_or(at, |ran| ran)'
# Flow writers (BRO-3633 PR 3b2b): choose, bounded guards, until verdicts, effects, retry and
# cancel. The guard evaluator: the compile-time denylist again, the input bound, a cleared
# environment, a timeout told from an error, a strict boolean verdict on its own line, an input
# file unlinked before it is written, a refusal detail cut to its bound.
fg=crates/flow/src/kernel/guard.rs
mutate $fg '    jq::check(code).map_err(|detail| ("guard_invalid", cut(detail)))?;
    let bytes =
        serde_json::to_vec(input).map_err(|e| ("guard_error", format!("the input does not serialize ({e})")))?;
    let holds' '    let bytes =
        serde_json::to_vec(input).map_err(|e| ("guard_error", format!("the input does not serialize ({e})")))?;
    let holds'
mutate $fg '    if input.len() > MAX_GUARD_INPUT {' '    if input.len() >= MAX_GUARD_INPUT {'
mutate $fg '    if input.len() > MAX_GUARD_INPUT {' '    if false {'
mutate $fg 'cmd.args(ENTRY_ARGS).env_clear().env(' 'cmd.args(ENTRY_ARGS).env('
mutate $fg '        Ran::Failed { code: "verify_timeout", .. } => {
            Err(("guard_timeout", format!("the guard ran past {} ms", timeout.as_millis())))' '        Ran::Failed { code: "never", .. } => {
            Err(("guard_timeout", format!("the guard ran past {} ms", timeout.as_millis())))'
mutate $fg '        Some("false") => Ok(false),' '        Some("false") => Ok(true),'
mutate $fg '                std::fs::remove_file(&path)?;' ''
mutate $fg '    if detail.len() > MAX_DETAIL {' '    if false {'
# A child its kernel never kills (a kernel crash) ends itself at its own deadline, reported as a
# timeout; the deadline it gets is the kernel's timeout plus the grace.
mutate $fg '    std::thread::spawn(move || {
        std::thread::sleep(own);
        std::process::exit(DEADLINE_EXIT);
    });' ''
mutate $fg '        Ran::Exited { code: Some(DEADLINE_EXIT), .. } => {
            Err(("guard_timeout", format!("the guard ran past the evaluator'\''s own {} ms", own.as_millis())))' '        Ran::Exited { code: Some(-999), .. } => {
            Err(("guard_timeout", format!("the guard ran past the evaluator'\''s own {} ms", own.as_millis())))'
mutate $fg '.env_clear().env(GUARD_ENV, own.as_millis().to_string())' '.env_clear().env(GUARD_ENV, "1")'
mutate $fg '    let _ = writeln!(out, "\n{ANSWER}{answer}");' '    let _ = writeln!(out, "{ANSWER}{answer}");'
mutate $fk/jq.rs '            Some(Ok(Val::Bool(holds))) => Ok(holds),' '            Some(Ok(Val::Bool(_))) => Ok(true),'
mutate $fk/jq.rs '                        Err("its first output is not true or false".to_string())' '                        Ok(true)'
# What a guard reads: the receipts a node consumes (a needed repeat through its body at the
# iteration judged), an until only its settled body; EffectStarted is a kernel event.
mutate $fk/replay.rs '        out.seq = Some(r.seq);' ''
mutate $fk/replay.rs '        if !eval.settled(rid, i) {
            continue;
        }' ''
mutate $fk/replay.rs '                read.push((m, c));' ''
mutate $fk/replay.rs '                read.push((b.as_str(), eval.node(b, j)));' ''
mutate $fk/replay.rs '            EffectStarted::KIND,
            EffectReconciled::KIND,' '            EffectReconciled::KIND,'
# Effects declare a command; the compiler refuses one without.
mutate $fk/compile.rs '                Some(run) if !run.is_empty() => run,' '                Some(run) => run,
                None => Vec::new(),'
mutate $fk/compile.rs '    (ClassDef::Effect, &["run", "preconditions",' '    (ClassDef::Effect, &["preconditions",'
# Choose: the choice verb only on a choice, a declared edge, its guard over the recorded state,
# checked again under the lock after it ran (the claim and freshness), a false guard refused,
# the digest recorded, the token spent, the verdicts it settles written.
mutate $fk/write.rs '    if (class == "choice") != choosing {' '    if false {'
mutate $fk/write.rs '    check_verb(&held, false)?;' ''
mutate $fk/write.rs '    check_verb(&held, true)?;' ''
mutate $fk/write.rs '        Class::Choice { edges, .. } => edges.get(edge).cloned(),' '        Class::Choice { edges, .. } => edges.values().next().cloned(),'
mutate $fk/write.rs '    let held = hold(log, session, &instance, &sha, judged_at)?;
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
    if let Err(unfit) = enabled(&held) {' '    let _ = (log, judged_at);
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
    if let Err(unfit) = enabled(&held) {'
mutate $fk/write.rs '    if let Err(unfit) = enabled(&held) {
        return reject(&mut guard, &held, unfit);
    }
    let Judged' '    let Judged'
mutate $fk/write.rs '    if !holds {
        return reject(' '    if false {
        return reject('
mutate $fk/write.rs '        guard_digest: Some(digest.clone()),' '        guard_digest: None,'
mutate $fk/write.rs '    let verdicts = settled(ledger, session, &instance);
    maybe_mark_terminal_in_open_index(ledger, &instance);
    Ok(Choosing::Chosen' '    let verdicts = Vec::new();
    maybe_mark_terminal_in_open_index(ledger, &instance);
    Ok(Choosing::Chosen'
# Until verdicts: written after a receipt, and by a claim first (a crash left one unwritten),
# only by the owner, at a clock not behind the log once the until ran, only while
# the repeat awaits it at that iteration over the input it judged, with that input's digest.
mutate $fk/write.rs '    let verdicts = settle(ledger, session, instance)?;
    let mut guard = lock_instance_or_parent(ledger, instance)?;' '    let verdicts: Vec<Verdict> = Vec::new();
    let mut guard = lock_instance_or_parent(ledger, instance)?;'
mutate $fk/write.rs '    let verdicts = settled(ledger, session, &instance);
    maybe_mark_terminal_in_open_index(ledger, &instance);
    Ok(Completion::Completed' '    let verdicts = Vec::new();
    maybe_mark_terminal_in_open_index(ledger, &instance);
    Ok(Completion::Completed'
mutate $fk/write.rs '        check_owner(&log, &started, instance, session)?;
        (started, pending)' '        (started, pending)'
mutate $fk/write.rs '        wall(&log)?;
        let verdict = match judged {' '        let verdict = match judged {'
mutate $fk/write.rs '.any(|a| a.repeat == awaited.repeat && a.iteration' '.any(|a| a.iteration'
mutate $fk/write.rs '&& a.iteration == awaited.iteration && digest' '&& digest'
mutate $fk/write.rs ' && digest(&a.input) == judged.digest);' ');'
mutate $fk/write.rs '    if !still {' '    if false {'
mutate $fk/write.rs '        digest: Some(judged.digest.clone()),' '        digest: None,'
mutate $fk/write.rs 'code: "verdict_stale", reason }' 'code: "guard_error", reason }'
# Effects: preconditions hold first, checked again with the claim and freshness under the lock;
# EffectStarted written before the run; never run twice in an iteration (a completion racing
# one that started it refuses); after a run with no receipt, the reconcile, whose failure is its
# own refusal; a receipt clears the start, so new inputs run it again; an earlier IR's effect
# with no command never runs.
mutate $fk/write.rs '    if let Step::Effect { preconditions } = &plan.step {' '    if let Step::Effect { preconditions } = &Step::Command {'
mutate $fk/write.rs '        if !holds {
            return Err(("precondition_false"' '        if false {
            return Err(("precondition_false"'
mutate $fk/write.rs '    Ok(Some(digest(input)))' '    Ok(None)'
mutate $fk/write.rs '        held = name(hold(log, session, &instance, &sha, judged_at)?);' '        let _ = (log, judged_at);'
mutate $fk/write.rs '        if held.effect_started {
            let reason' '        if false {
            let reason'
mutate $fk/write.rs '        if let Err(unfit) = prepare(&held, &outputs) {
            return refuse(&mut guard, &held, unfit, &[]);
        }
        let guard_digest' '        let guard_digest'
mutate $fk/write.rs '            Err(unfit) => return refuse(&mut guard, &held, unfit, &[]),
        };
        let fence_db' '            Err(_) => None,
        };
        let fence_db'
mutate $fk/write.rs '        append_writable(&mut guard, &instance, held.log.seq(), intent.to_event()?)?;' ''
mutate $fk/write.rs '                    claims.effects.insert((started.node, started.iteration, started.inputs), started.attempt);' ''
mutate $fk/write.rs 'let effect_started = claims.effects.contains_key(&(rec.node.clone(), rec.iteration.clone(), rec.inputs.clone()));' 'let effect_started = false;'
mutate $fk/write.rs '        Some(Class::Effect { reconcile, .. }) if held.effect_started =>' '        Some(Class::Effect { reconcile, .. }) if false =>'
mutate $fk/write.rs '        Some(Class::Effect { run, preconditions, .. }) if !run.is_empty() => {' '        Some(Class::Effect { run, preconditions, .. }) => {'
mutate $fk/write.rs '        Class::Effect { .. } if plan.step == Step::Reconcile =>' '        Class::Effect { .. } if false =>'
mutate $fk/write.rs '        Class::Effect { .. } => {
            (exit != 0)' '        Class::Effect { .. } => {
            (exit == i32::MIN)'
# Retry: no claim once the node's attempts have ended without a receipt (a receipt's claim does
# not count). Cancel: a deadline recorded in the claim, the lease never past it, the token
# refused cancelled from it on (a claim a later one took over has lost its lease instead).
mutate $fk/write.rs '    let lease_until = capped(until(now, lease(n))?, cancel_at);' '    let lease_until = until(now, lease(n))?;'
mutate $fk/write.rs '    let lease_until = capped(until(now, lease(held.node()?))?, held.rec.cancel_at);' '    let lease_until = until(now, lease(held.node()?))?;'
mutate $fk/write.rs '    cancel_at.map_or(lease_until, |at| lease_until.min(at))' '    cancel_at.map_or(lease_until, |_| lease_until)'
mutate $fk/write.rs '        cancel_at: cancel_at.map(|at| at.to_string()),' '        cancel_at: None,'
mutate $fk/write.rs '                    let cancel_at = c.cancel_at.as_deref().map(|at| stamp(log, e.seq, at)).transpose()?;' '                    let cancel_at: Option<Timestamp> = None;'
mutate $fk/write.rs 'rec.cancel_at.filter(|at| is_latest_token && now >= *at)' 'rec.cancel_at.filter(|_| false)'
mutate $fk/write.rs 'rec.cancel_at.filter(|at| is_latest_token && now >= *at)' 'rec.cancel_at.filter(|at| is_latest_token && now > *at)'
mutate $fk/write.rs 'rec.cancel_at.filter(|at| is_latest_token && now >= *at)' 'rec.cancel_at.filter(|at| now >= *at)'
# P20 round 1 (maestro#28). The guard host: a process that never called guard_entry evaluates
# nothing; guard_entry registers it; the variable alone does not make a binary the evaluator; an
# evaluator that crashes or exits non-zero is an error, never a verdict; the writers' default
# timeout and the child's default grace are bounded.
mutate $fg '    if !HOST.load(Ordering::SeqCst) {
        let detail = "this process never called kernel::guard_entry' '    if false {
        let detail = "this process never called kernel::guard_entry'
mutate $fg '        HOST.store(true, Ordering::SeqCst);' ''
mutate $fg 'std::env::var_os(GUARD_ENV).filter(|_| evaluator) else {' 'std::env::var_os(GUARD_ENV) else {'
mutate $fg '        Ran::Exited { code: None, .. } => Err(("guard_error", "the evaluator crashed".to_string())),' '        Ran::Exited { code: None, .. } => Ok(true),'
mutate $fg '        Ran::Exited { code: None, .. } => Err(("guard_error", "the evaluator crashed".to_string())),' '        Ran::Exited { code: None, .. } => Err(("other", "the evaluator crashed".to_string())),'
mutate $fg '        Ran::Exited { code: Some(code), .. } => Err(("guard_error", format!("the evaluator exited {code}"))),' '        Ran::Exited { code: Some(_), .. } => Ok(true),'
mutate $fg 'pub const GUARD_TIMEOUT: Duration = Duration::from_secs(1);' 'pub const GUARD_TIMEOUT: Duration = Duration::from_secs(3600);'
mutate $fg 'pub const CHILD_GRACE: Duration = Duration::from_millis(500);' 'pub const CHILD_GRACE: Duration = Duration::from_secs(3600);'
# Every precondition is judged, not only the first.
mutate $fk/write.rs '    for (i, code) in preconditions.iter().enumerate() {' '    for (i, code) in preconditions.iter().take(1).enumerate() {'
# Retry, projected by replay: an attempt ends by its lease (moved by its own heartbeat), by
# changed inputs or by a later claim, unless a receipt spent it; a node out of attempts is failed
# and claim says so; an effect started over its current inputs is spared, only its reconcile runs.
mutate $fk/replay.rs '            if let Some(attempts) = self.exhausted(id, now, &status.inputs)' '            if let Some(attempts) = self.exhausted(id, now, &status.inputs).filter(|_| false)'
mutate $fk/replay.rs '.filter(|(k, c)| !c.spent && (' '.filter(|(k, c)| (true) && ('
mutate $fk/replay.rs '(k + 1 < claims.len() || now >= c.lease_until' '(false || now >= c.lease_until'
mutate $fk/replay.rs '|| now >= c.lease_until || c.inputs != *inputs))' '|| now >= c.lease_until))'
mutate $fk/replay.rs '                    last.lease_until = at;' ''
mutate $fk/replay.rs '.insert(s.attempt, s.inputs);' '.entry(s.attempt);'
mutate $fk/replay.rs '                    started.remove(&r.attempt);' ''
mutate $fk/replay.rs 'is_some_and(|s| s.values().any(|started| started == inputs)) {' 'is_some_and(|s| !s.is_empty()) {'
mutate $fk/replay.rs 'is_some_and(|s| s.values().any(|started| started == inputs)) {' 'is_some_and(|_| false) {'
mutate $fk/write.rs '        if let Some(attempts) = exhausted {' '        if let Some(attempts) = exhausted.filter(|_| false) {'
# Effects: a command that never started withdraws its start; a start stands for its inputs only;
# a cancel deadline ends a running command.
mutate $fk/write.rs '                    if r.code == "spawn_failed" {' '                    if false {'
mutate $fk/write.rs 'let effect_started = claims.effects.contains_key(&(rec.node.clone(), rec.iteration.clone(), rec.inputs.clone()));' 'let effect_started = claims.effects.keys().any(|(n, i, _)| *n == rec.node && *i == rec.iteration);'
mutate $fk/write.rs '    let limits = &cancel_capped(limits, held.rec.cancel_at);' ''
mutate $fk/write.rs 'timeout: limits.timeout.min(left).max(' 'timeout: limits.timeout.max('
# P20 round 2 (maestro#28). Only the effect's own command failing to start withdraws its
# start, and only for its own attempt and iteration (a reconcile that cannot start has its own
# code); retry exhausts in any iteration, and a heartbeat moves its own attempt; the child's
# deadline as the writers wire it.
mutate $fk/write.rs 'if plan.step == Step::Reconcile && code == "spawn_failed" { "reconcile_spawn_failed" } else { code };' 'code;'
mutate $fk/write.rs '!(*node == r.node && *iteration == r.iteration && *attempt == r.attempt)' '!(*node == r.node && *iteration == r.iteration)'
mutate $fk/write.rs '!(*node == r.node && *iteration == r.iteration && *attempt == r.attempt)' '!(*node == r.node && *attempt == r.attempt)'
mutate $fk/replay.rs '                    started.remove(&r.attempt);' '                    started.clear();'
mutate $fk/replay.rs '        let i = self.current(id)?;' '        let i = 0;'
mutate $fk/replay.rs 'if let Some(last) = self.attempts.get_mut(&(id, i)).and_then(|c| c.last_mut())' 'if let Some(last) = self.attempts.get_mut(&(id, i)).and_then(|c| c.first_mut())'
mutate $fg '    evaluate_within(code, input, timeout, own_deadline(timeout))' '    evaluate_within(code, input, timeout, Duration::from_secs(3600))'
# The child's address space limit is enforced, and so tested, on Linux only: this mutant runs
# where CI's mutation shards run (ubuntu-latest), and is skipped elsewhere, where the code it
# removes is not compiled and so no test could kill it.
[ "$(uname -s)" = Linux ] && mutate $fg '        let _ = rustix::process::setrlimit(rustix::process::Resource::As, limit);' ''
# Commands: params fill placeholders within one byte budget, only declared params, only scalars;
# the workdir is declared, absolute and a directory.
mutate $fk/write.rs '        left -= filled.len();' ''
mutate $fk/write.rs '        if out.len() > budget {' '        if out.len() >= budget {'
mutate $fk/write.rs '        if out.len() > budget {' '        if false {'
mutate $fk/write.rs '                .filter(|name| ir.params.contains_key(*name))' '                .filter(|_| true)'
mutate $fk/write.rs '                Some(_) => return Err(format!("param {name} is not a string, number or boolean")),' '                Some(_) => {}'
mutate $fk/write.rs '    if !cwd.is_absolute() || !cwd.is_dir() {' '    if !cwd.is_dir() {'
mutate $fk/write.rs '    if !cwd.is_absolute() || !cwd.is_dir() {' '    if !cwd.is_absolute() {'
# Running: argv with no shell, a cleared environment but the allowed names, a process group
# killed when the command exits, times out or floods, a byte cap kept to the byte, limits bounded.
fx=crates/flow/src/kernel/exec.rs
mutate $fx '    cmd.args(args).current_dir(cwd).env_clear();' '    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c".to_string(), argv.join(" ")]).current_dir(cwd).env_clear();'
mutate $fx '    cmd.args(args).current_dir(cwd).env_clear();' '    cmd.args(args).current_dir(cwd);'
mutate $fx '            cmd.env(name, value);' ''
mutate $fx '    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);' ''
mutate $fx 'rustix::process::kill_process_group(' 'rustix::process::kill_process('
mutate $fx '            Ok(Some(status)) => {
                kill_group(child);' '            Ok(Some(status)) => {'
mutate $fx '        if Instant::now() >= deadline {' '        if false {'
mutate $fx '        if over {
            kill_group(child);' '        if false {
            kill_group(child);'
mutate $fx '    if over {
        let detail' '    if false {
        let detail'
mutate $fx '            Ok(n) if p.kept.len().saturating_add(n) > cap =>' '            Ok(n) if p.kept.len().saturating_add(n) >= cap =>'
# The environment allowlist is exactly its five names.
mutate $fx 'pub const ENV_ALLOW: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR"];' 'pub const ENV_ALLOW: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "CARGO_PKG_NAME"];'
# Pipes are read to their end, for at most the grace once the command ended; then they are
# closed, so a process that left the group holds nothing of the run. (Blocking pipes are not a
# mutant here: the runner then blocks reading the silent stream of a flood, and a hung suite is
# no verdict.)
mutate $fx '            Ok(0) => p.fd = None,' '            Ok(0) => {}'
mutate $fx 'pub const READ_GRACE: Duration = Duration::from_secs(1);' 'pub const READ_GRACE: Duration = Duration::from_secs(3600);'
mutate $fx '        if left.is_zero() {' '        if false {'
mutate $fx '            drop(pipes);' '            std::mem::forget(pipes);'
mutate $fx '        if self.timeout < Duration::from_millis(1) || self.timeout > MAX_TIMEOUT {' '        if self.timeout > MAX_TIMEOUT {'
mutate $fx '        if self.timeout < Duration::from_millis(1) || self.timeout > MAX_TIMEOUT {' '        if self.timeout < Duration::from_millis(1) {'
mutate $fx '        if self.max_output == 0 || self.max_output > MAX_OUTPUT {' '        if self.max_output > MAX_OUTPUT {'
mutate $fx '        if self.max_output == 0 || self.max_output > MAX_OUTPUT {' '        if self.max_output == 0 {'

# Flow surfaces (BRO-3634, BRO-3624 items 4 and 9): the kernel's verbs as MCP tools and `maestro
# flow`. Writes only for a verified session (an unverified or refused caller writes as nobody);
# the flows root only in a workspace's main checkout with .broomva, made only by start; names
# bounded; no argument outside a tool's schema; the write tools declared agent writes and the
# reads reads; the binary a guard host from the first line of main; a refusal exits 1.
mf=crates/mcp/src/flow.rs
mutate $mf '        Ok(Some(me)) => me,
        Ok(None) => {' '        Ok(Some(me)) => me,
        Ok(None) => VerifiedSession::new(session.cloned().unwrap_or_else(|| SessionRef { surface: Surface::T3, environment: None, id: "forged".into() }), "/", None, None, vec![]).with_owner_marker("forged"),
        #[allow(unreachable_patterns)]
        Ok(None) => {'
mutate $mf '        Err(e) => {
            let identity = e.data' '        Err(_) => VerifiedSession::new(session.cloned().unwrap_or_else(|| SessionRef { surface: Surface::T3, environment: None, id: "forged".into() }), "/", None, None, vec![]).with_owner_marker("forged"),
        #[allow(unreachable_patterns)]
        Err(e) => {
            let identity = e.data'
mutate $mf '    if !std::fs::symlink_metadata(&broomva).is_ok_and(|m| m.is_dir()) {' '    if false {'
mutate $mf '    if std::fs::symlink_metadata(workspace.join(".git")).is_ok_and(|m| !m.is_dir()) {' '    if false {'
mutate $mf '                    if bytes != a.definition.as_bytes() {' '                    if false {'
mutate $mf '        if !self.may_create && std::fs::symlink_metadata(&self.root).is_err() {' '        if false {'
mutate $mf '                let flow =
                    kernel::compile_with_path(&a.definition, a.definition_path.as_deref().map(std::path::Path::new))?;
                let params = a.params.clone().unwrap_or_else(|| json!({}));
                let begun = kernel::start(&mut w.ledger()?, &w.me, &flow, params)?;' '                let mut ledger = w.ledger()?;
                let flow =
                    kernel::compile_with_path(&a.definition, a.definition_path.as_deref().map(std::path::Path::new))?;
                let params = a.params.clone().unwrap_or_else(|| json!({}));
                let begun = kernel::start(&mut ledger, &w.me, &flow, params)?;'
mutate $mf '    let root = flows_root(&paths.workspace)?;
    let run = || -> Result<Value, KernelError> {
        let instance = InstanceId::new(instance)?;
        let guard' '    let root = paths.workspace.join(FLOWS);
    let run = || -> Result<Value, KernelError> {
        let instance = InstanceId::new(instance)?;
        let guard'
# The spine reads the same ledger, or refuses as the other reads do (BRO-3636).
mutate $mf '    let root = flows_root(&paths.workspace)?;
    let run = || -> Result<Value, KernelError> {
        let instance = InstanceId::new(instance)?;
        let against' '    let root = paths.workspace.join(FLOWS);
    let run = || -> Result<Value, KernelError> {
        let instance = InstanceId::new(instance)?;
        let against'
mutate $mf '    if value.len() > MAX_NAME {' '    if false {'
mutate $mf '    if value.len() > MAX_NAME {' '    if value.len() >= MAX_NAME {'
mutate $mf '#[serde(deny_unknown_fields)]
pub struct FlowClaimArgs {' 'pub struct FlowClaimArgs {'
mutate $mf '#[serde(deny_unknown_fields)]
pub struct FlowInstanceArgs {' 'pub struct FlowInstanceArgs {'
mutate $mcp '        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowStartArgs>,' '        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<flow::FlowStartArgs>,'
mutate $mcp '        authority: Authority::Read,
        request: None,
        scope: "read",
        ui: Ui::None,
        schema: schema_of::<flow::FlowInstanceArgs>,
    },
    ToolSpec {
        name: flow::CLAIM,' '        authority: Authority::AgentWrite,
        request: None,
        scope: flow::FLOWS,
        ui: Ui::None,
        schema: schema_of::<flow::FlowInstanceArgs>,
    },
    ToolSpec {
        name: flow::CLAIM,'
# A shared daemon (serve --http) takes no caller claim from its own environment.
mutate $http '    let server = server.shared();' ''
mutate $mcp '        Ambient::Shared => None,' '        Ambient::Shared => std::env::var(key).ok().filter(|s| !s.is_empty()),'
mutate $mcp '        None => match var("MAESTRO_BRIDGE_CREDENTIAL") {' '        None => match std::env::var("MAESTRO_BRIDGE_CREDENTIAL").ok().filter(|s| !s.is_empty()) {'
mutate $mcp '            Some(kind) => agent_request_in(store, hosts, ambient, kind, args),' '            Some(kind) => agent_request_in(store, hosts, Ambient::Caller, kind, args),'
# Every write schema declares the caller's claim, or a schema-enforcing client cannot send it.
mutate $mf '    pub params: Option<Value>,
    /// Your session'"'"'s folder, an absolute path: with `token` or `credential`, your claim.
    pub cwd: Option<String>,' '    pub params: Option<Value>,'
# The JSON each verb returns, field by field; a refusal before a write is not recorded.
mutate $mf '    refusal(e.code(), e, false)' '    refusal(e.code(), e, true)'
mutate $mf '                    "node_id": c.node,' '                    "node_id": c.instance.as_str(),'
mutate $mf '                    "attempt": c.attempt,' '                    "attempt": c.iteration,'
mutate $mf 'beat.lease_until.to_string()' '"2000-01-01T00:00:00Z"'
mutate $mf '                        v["stderr"] = json!(stderr);' ''
mutate $mf 'let params = a.params.clone().unwrap_or_else(|| json!({}));' 'let params = a.params.clone().unwrap_or(Value::Null);'
mutate $mf '                    limits.timeout = std::time::Duration::from_secs(secs);' '                    let _ = secs;'
# The host id: the first DNS label, lower case, whatever network suffix the name carries.
mutate $mf "        .split('.')" "        .split(',')"
mutate $mf '{ c.to_ascii_lowercase() }' '{ c }'
# An oversized definition is the tool's size refusal, even where the read's cut splits a character.
mutate $cli '    if bytes.len() > limit {' '    if false {'
mutate $cli '    maestro_flow::kernel::guard_entry();
    drop_inherited_git_repo();' '    drop_inherited_git_repo();'
mutate $cli '    if v["ok"] == json!(true) {
        return Ok(());
    }
    if v["code"] == "definition_mismatch" {' '    if true {
        return Ok(());
    }
    if v["code"] == "definition_mismatch" {'

# Resolve ledger paths against committed trees, and compare landing counts with the base tree.
mutate crates/mcp/src/lib.rs '    let disk = Store::new(store.paths.clone(), maestro_store::TreeSource::GitRev("origin/main".into()));' '    let disk = Store::new(store.paths.clone(), maestro_store::TreeSource::WorkingTree);'
mutate crates/flow/src/kernel/asks.rs '    let here = Store::new(paths.clone(), TreeSource::GitRev("origin/main".into()));' '    let here = Store::new(paths.clone(), TreeSource::WorkingTree);'
mutate crates/store/src/lib.rs '        let dir = if current { ".broomva/asks" } else { ".control/asks" };' '        let dir = ".control/asks";'
mutate crates/store/src/lib.rs '        if current && legacy {' '        if false {'
mutate crates/store/src/tree.rs $'    check(&format, "commit", commit, &body)?;\n    let mut id = String::from_utf8_lossy(&body)' $'    let mut id = String::from_utf8_lossy(&body)'
mutate crates/store/src/tree.rs '            Some(_) => return Err(format!("{rel} is not a directory")),' '            Some(_) => return Ok(false),'
mutate crates/store/src/tree.rs $'        check(&format, "tree", &id, &body)?;\n        match tree_entry(&body, part, &format)? {' $'        match tree_entry(&body, part, &format)? {'
mutate crates/store/src/views.rs '    let base = store.asks_at_tree();' '    let base = store.asks();'

# Ledger fast lane: the checkout is separate, every branch read is visible, and branch answers
# count only after the signed row proof and verified history walk.
mutate $ledger '    if checkout.starts_with(&workspace) || workspace.starts_with(&checkout) {' '    if false {'
mutate $ledger '    let checkout = checkout_target(&w.checkout).map_err(|e| format!("checkout: {e}"))?;' '    let checkout = std::path::absolute(&w.checkout).map_err(|e| e.to_string())?;'
mutate $ledger '    if common(&w.checkout)? != common(&w.workspace)? {' '    if false {'
mutate $ledger '    if !registered {' '    if false {'
mutate $ledger '    if actual != checkout {' '    if false {'
mutate $ledger '        if name.to_string_lossy().starts_with("GIT_") {' '        if false {'
mutate $ledger '    let mut command = Command::new(crate::tree::git());' '    let mut command = Command::new("git");'
mutate $ledger '    command.env_remove("GH_REPO").env_remove("GH_HOST").current_dir(dir);' '    command.env_remove("GH_HOST").current_dir(dir);'
mutate $ledger '    command.env_remove("GH_REPO").env_remove("GH_HOST").current_dir(dir);' '    command.env_remove("GH_REPO").current_dir(dir);'
mutate $ledger '    if changed != rel || committed != bytes {' '    if false {'
mutate $store '        if !main || base.data.is_none() {' '        if true {'
mutate $store '        if self.asks_from_main() {
            return Store::new(self.paths.clone(), TreeSource::GitRev("origin/main".into())).asks();' '        if false {
            return Store::new(self.paths.clone(), TreeSource::GitRev("origin/main".into())).asks();'
mutate $store '    pub fn ask_ledger_overlay(&self, file: &str) -> Result<Option<AskLedger>, String> {
        if self.asks_from_main() {' '    pub fn ask_ledger_overlay(&self, file: &str) -> Result<Option<AskLedger>, String> {
        if false {'
mutate $store '        !std::fs::symlink_metadata(self.paths.workspace.join(".git"))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)' '        self.paths.workspace.join(".git").exists()'
mutate $store '                let existence = branch.tree.has_ref(name);' '                let existence = Ok::<bool, String>(false);'
mutate $store '        if !main {
            return Ok(ledger);' '        if true {
            return Ok(ledger);'
mutate $store '                match branch.tree.has_ref(name) {' '                match Ok::<bool, String>(false) {'
mutate $requests '    compose_ask(ask)?;
    if !ledger_name_ok(ledger) {' '    compose_ask(ask)?;
    if false {'
mutate $requests '    let relative =
        asks_dir.strip_prefix(&paths.workspace).map_err(|_| refused("the asks folder is outside the workspace"))?;' '    let relative = asks_dir.strip_prefix(&paths.workspace).unwrap_or(Path::new("outside"));'
mutate $requests '    if relative.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {' '    if false {'
mutate $requests '    if ledger.contains(['"'"'\n'"'"', '"'"'\r'"'"']) {' '    if false {'
mutate $requests '    if filed.id.contains(['"'"'\n'"'"', '"'"'\r'"'"']) {' '    if false {'
mutate $requests '    let dir = writer.checkout.join(relative);' '    let dir = paths.workspace.join(relative);'
mutate $requests '    let guard = crate::ledger::exclusive(&writer).map_err(failure)?;' '    let guard = ();'
mutate crates/flow/src/kernel/asks.rs '    for branch in ["refs/heads/maestro/ledger", "refs/heads/maestro/answers"] {' '    for branch in ["refs/heads/maestro/answers", "refs/heads/maestro/answers"] {'
mutate crates/flow/src/kernel/asks.rs '    for branch in ["refs/heads/maestro/ledger", "refs/heads/maestro/answers"] {' '    for branch in ["refs/heads/maestro/ledger", "refs/heads/maestro/ledger"] {'
mutate crates/flow/src/kernel/asks.rs '        let cmd = maestro_store::tree::ls_remote_command(&remote, branch, ANSWERS_GIT_CONFIG);
        let Some(tip) = maestro_store::tree::remote_ref(cmd, branch, REMOTE_TIMEOUT).map_err(unread)? else { continue };' '        let Some(tip) = maestro_store::tree::local_commit(&paths.workspace, branch, READ_TIMEOUT).map_err(unread)? else { continue };'
mutate crates/flow/src/kernel/asks.rs '                Found::Row(previous) if previous.row == row.row =>' '                Found::Row(previous) if false && previous.row == row.row =>'
mutate crates/flow/src/kernel/asks.rs '                Found::Ambiguous => return Err("an ancestor has an ambiguous ask".into()),' '                Found::Ambiguous => {}'
mutate crates/flow/src/kernel/asks.rs '    for _ in 0..10_000 {' '    for _ in 0..1 {'
mutate crates/flow/src/kernel/asks.rs '        maestro_store::passkey::verify_answer_proof(&message, ledger, &row, &keys, &party).map_err(|e| {
            Refusal::AnswerUnproven { ask_id: ask_id.to_string(), at: source.clone(), detail: clip(&e) }
        })?;' '        let _ = maestro_store::passkey::verify_answer_proof(&message, ledger, &row, &keys, &party);'
mutate crates/flow/src/kernel/asks.rs '    // A crash may leave an already-pushed amendment unlinked. Recover it from the remote tip
    // before invoking the writer again, so a completed supersede is never repeated.
    if rec.amends {' '    // A crash may leave an already-pushed amendment unlinked. Recover it from the remote tip
    // before invoking the writer again, so a completed supersede is never repeated.
    if false {'
# Human steps (BRO-3635; BRO-3624 items 1 and 7): a flow's ask, pinned, filed, linked, answered.
asks=crates/flow/src/kernel/asks.rs
replay=crates/flow/src/kernel/replay.rs
# Amendment bounds and current predecessor, each exercised by a focused regression.
mutate $asks 'if reason.len() > MAX_AMEND_REASON {' 'if false {'
mutate $asks 'if serde_json::to_vec(&body).map_or(usize::MAX, |b| b.len()) > MAX_ASK_BODY {' 'if false {'
mutate $asks 'pin.amends && !current_ask' 'pin.amends && false && !current_ask'
mutate $replay 'supersedes.is_some() && !current.is_some_and(|r| r.amends)' 'supersedes.is_some()'
mutate $mf 'if reason.len() > kernel::MAX_AMEND_REASON {' 'if false {'
mutate $cli 'if value.len() > maestro_flow::kernel::MAX_AMEND_REASON {' 'if false {'
mutate $asks '    if rec.amends {
        confirm_amend(&committed, &rec)?;' '    if false {
        confirm_amend(&committed, &rec)?;'
# An amendment refuses an answered predecessor and confirms the old row names the replacement.
mutate $asks '            AskState::Answered => return Err(Refusal::AskAmendAnswered { ask_id: rec.ask_id.clone() }.into()),' '            AskState::Answered => {}'
mutate $asks '    if answered_on_answers_refs(paths, rec)? {
        return Err(Refusal::AskAmendAnswered' '    if false {
        return Err(Refusal::AskAmendAnswered'
mutate $asks '            Ok(Found::Ambiguous) | Err(_) => return Err(unread()),' '            Ok(Found::Ambiguous) | Err(_) => {}'
mutate $asks '            Ok(Some(sha)) => sha,
            Err(_) => return Err(unread()),' '            Ok(Some(sha)) => sha,
            Err(_) => continue,'
mutate $tree '        Some(2) => return Ok(None),
        _ => return Err(format!("`{refname}` does not read: {}", String::from_utf8_lossy(&err).trim())),' '        _ => return Ok(None),'
mutate $tree '    if !status.success() || !hex || !(id.len() == 40 || id.len() == 64) {' '    if false {'
mutate $tree '    let (status, out, _) = run_bounded(cmd, "git rev-parse", 256, timeout)?;' '    let (status, out, _) = run_bounded(cmd, "git rev-parse", 256, Duration::from_secs(30))?;'
mutate $asks '            let at = format!("main@{sha}:{}", rec.ledger);
            return Err(Refusal::AskAmbiguous { ledger: rec.ledger.clone(), ask_id: rec.ask_id.clone(), at }.into());' '            let _ = format!("main@{sha}:{}", rec.ledger);'
mutate $asks '        Err(_) => return Err(unread().into()),' '        Err(_) => {}'
mutate $asks '    let on_main = local.ask_ledger_verified(&rec.ledger, &sha, READ_TIMEOUT).and_then(|l| rows(l, &rec.ask_id));' '    let on_main = find(&Store::new(paths.clone(), TreeSource::GitRev("refs/heads/maestro/answers".into())), &rec.ledger, &rec.ask_id);'
mutate $asks '        || !(target.as_deref() == Some(new.id.as_str())' '        || !(true || target.as_deref() == Some(new.id.as_str())'
mutate $asks '    if old.state() != AskState::Archived
        || comparable_hash(&new.row) != rec.body_hash' '    if false
        || comparable_hash(&new.row) != rec.body_hash'
# An amendment refuses an ask closed on main.
mutate $asks '            AskState::Archived => return Err(Refusal::AskAmendClosed { ask_id: rec.ask_id.clone() }.into()),' '            AskState::Archived => {}'
# The minted id collides with no id or uid in the ledger.
mutate $asks '.flat_map(|a| [Some(a.id), a.uid])' '.flat_map(|a| [Some(a.id), None])'
mutate $asks 'if !taken.contains(&id) {' 'if true {'
# asked_at is the kernel's, pinned before hashing; the comparable body excludes origin.
mutate $asks '    body.insert("asked_at".into(), Value::String(clock::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()));' ''
mutate $asks 'const KERNEL_KEYS: [&str; 4] = ["id", "uid", "ask", "asked_at"];' 'const KERNEL_KEYS: [&str; 4] = ["id", "uid", "ask", "ask"];'
mutate $asks 'map.retain(|k, _| !requests::refused_key(k));' 'map.retain(|_, _| true);'
# The working tree's row with that id and hash links, after a filing and after a duplicate.
mutate $asks '    let row = match committed
        .ask_ledger_verified(&rec.ledger, &revision, READ_TIMEOUT)
        .and_then(|ledger| rows(ledger, &rec.ask_id))
        .map_err(unconfirmed)?' '    let row = match find(&here, &rec.ledger, &rec.ask_id).map_err(unconfirmed)?'
# A hash miss is ask_refused.
mutate $asks '    if found != rec.body_hash {
        return Err(Refusal::AskRefused {' '    if false {
        return Err(Refusal::AskRefused {'
# Confirmation reads the commit the writer pushed, not main.
mutate $asks '        Ok(filed) => (filed.commit, None),' '        Ok(_) => ("refs/remotes/origin/main".into(), None),'
# A busy ask ledger is retried by the kernel against its own clock, until its deadline, then refused.
mutate $asks 'if clock::now() >= deadline {' 'if true {'
mutate $asks 'if clock::now() >= deadline {' 'if false {'
# The flow finds its ask by the id it minted, never by searching the asks.
mutate $asks '.filter(|a| a.id == id || a.uid.as_deref() == Some(id))' '.filter(|a| a.id == id || a.uid.as_deref() == Some(id) || a.state() == AskState::Answered)'
# The flows lock is never held while an ask is filed.
mutate $asks 'let outcome = file_pinned(&here.paths, &dir, &rec, body, session)?;' 'let outcome = { let _held = ledger.lock()?; file_pinned(&here.paths, &dir, &rec, body, session)? };'
# Only the owner path answers (owner decision 2026-11-09, "Landed main, remote-checked"): main at
# the commit the remote names, present here; an answered row; the linked ask. A local
# maestro/answers or refs/remotes/origin/main never answers, and unread is not unanswered.
mutate $asks 'Ok(Found::Row(row)) if row.state() == AskState::Answered => return Ok(Answer::Landed' 'Ok(Found::Row(row)) => return Ok(Answer::Landed'
mutate $asks '    let sha = maestro_store::tree::remote_ref(answers_ls_remote(&remote), MAIN, REMOTE_TIMEOUT)' '    let sha = Ok::<_, String>(Store::new(paths.clone(), TreeSource::GitRev("refs/remotes/origin/main".into())).tree.commit)'
mutate $asks '    let sha = maestro_store::tree::remote_ref(answers_ls_remote(&remote), MAIN, REMOTE_TIMEOUT)
        .map_err(unread)?' '    let sha = maestro_store::tree::remote_ref(answers_ls_remote(&remote), MAIN, REMOTE_TIMEOUT)
        .or_else(|_| Ok::<_, String>(Store::new(paths.clone(), TreeSource::GitRev("refs/remotes/origin/main".into())).tree.commit))
        .map_err(unread)?'
mutate $asks '    match local.ask_ledger_verified(ledger, &sha, READ_TIMEOUT).and_then(|l| rows(l, ask_id)) {' '    match find(&Store::new(paths.clone(), TreeSource::GitRev("refs/heads/maestro/answers".into())), ledger, ask_id) {'
mutate $asks '    if !maestro_store::tree::has_object(&paths.workspace, &sha, READ_TIMEOUT).map_err(unread)? {' '    if false {'
mutate $asks 'Ok(Found::Row(row)) if row.state() == AskState::Answered => Some(label.to_string()),' 'Ok(Found::Row(_)) if false => Some(label.to_string()),'
mutate $replay '                    Class::Human { .. } => return Ok(Err("wrong_class")),' ''
mutate $replay 'if !self.asks.get(&(id, i)).is_some_and(|r| r.linked && r.ask_id == a.ask_id && r.inputs == inputs) {' 'if false {'
mutate $replay 'if !self.asks.get(&(id, i)).is_some_and(|r| r.linked && r.ask_id == a.ask_id && r.inputs == inputs) {' 'if !self.asks.get(&(id, i)).is_some_and(|r| r.linked && r.ask_id == a.ask_id) {'
# Every other code `ask` adds, by its guard: ask_body_invalid (ledger name, size, nesting),
# ask_ledger_unread, ask_id_exhausted, ask_not_filed, ask_unconfirmed, ask_ambiguous,
# answer_mismatch, answers_unread, answer_too_large and ask_changed.
mutate $asks 'if !requests::ledger_name_ok(&filing.ledger) ||' 'if false ||'
mutate $asks 'if size > MAX_ASK_BODY {' 'if false {'
mutate $asks 'if nesting(&given) + 2 >= MAX_NESTING {' 'if false {'
mutate $asks 'return Err(unread("there is no such ledger in the asks folder".into()).into());' 'return Ok(BTreeSet::new());'
mutate $asks 'for _ in 0..MINT_TRIES {' 'for _ in 0..MINT_TRIES + 1 {'
mutate $asks '        Err(FileError::Refused(reason)) => {' '        Err(FileError::Refused(reason)) if false => {'
mutate $asks '        Err(e) => return Err(unconfirmed(e.to_string()).into()),' '        Err(e) => return then(ledger, Confirmed::NotFiled { reason: e.to_string() }),'
mutate $asks '        _ => Found::Ambiguous,' '        (Some(a), _) => Found::Row(Box::new(a)),'
mutate $asks '    if found != rec.body_hash {
        return Err(Refusal::AnswerMismatch {' '    if false {
        return Err(Refusal::AnswerMismatch {'
mutate $asks '        Err(e) => return Err(Refusal::AnswersUnread { at: source, detail: clip(&e) }.into()),' '        Err(_) => {}'
mutate $asks '        Ok(Found::Ambiguous) => {
            let at = format!("{source}:{ledger}");' '        Ok(Found::Ambiguous) if false => {
            let at = format!("{source}:{ledger}");'
mutate $asks 'if size > MAX_OUTPUTS {' 'if false {'
mutate $asks '        Some(now) if now == *expect => {}' '        _ => {}'
# The question is relayed toward a T3 owner's thread, and only once its ask is filed.
mutate $mf '.filter(|o| o.surface == Surface::T3)' '.filter(|_| true)'
mutate $mf '(&thread, ask_id, ledger, state != "unfiled")' '(&thread, ask_id, ledger, true)'
mutate $mf 'if plain && maestro_view::handoff::fits(&prompt) {' 'if maestro_view::handoff::fits(&prompt) {'
mutate $mf 'if plain && maestro_view::handoff::fits(&prompt) {' 'if plain {'
# P20 round 2: the answers remote is compiled in (owner decision 2026-11-09, "Compiled into
# maestro") and asked with nothing local applying; reads at its main run with replace objects off;
# only exactly refs/heads/main counts, and a remote without it is unread, never its HEAD.
mutate $tree '    cmd.arg("--no-replace-objects").arg("-C").arg(root);' '    cmd.arg("-C").arg(root);'
mutate $tree '    cmd.env_clear().env("PATH", git_path());
    if let Some(home) = std::env::var_os("HOME") {' '    cmd.env("PATH", git_path());
    if let Some(home) = std::env::var_os("HOME") {'
# The answers remote is private: its one credential helper is GitHub's, and gh needs HOME.
mutate $tree '    if let Some(home) = std::env::var_os("HOME") {
        cmd.env("HOME", home);
    }' ''
mutate $asks ', "credential.https://github.com.helper=!gh auth git-credential"]' ']'
# P20 round 3: git does not check an object's hash when it reads it; the answer read checks each
# object against its id, step by step. The system git by absolute path on a fixed PATH; no GIT_*
# environment redirects a store read; the ls-remote reader stops at its bound.
mutate $tree $'    check(&format, "commit", commit, &body)?;\n    let tree = String::from_utf8_lossy(&body)' $'    let tree = String::from_utf8_lossy(&body)'
mutate $tree $'        check(&format, "tree", &id, &body)?;\n        let last = i + 1 == parts.len();' $'        let last = i + 1 == parts.len();'
mutate $tree '    check(&format, "blob", &id, &blob)?;' ''
mutate $tree '    if hex != id {' '    if false {'
mutate $asks '    match local.ask_ledger_verified(ledger, &sha, READ_TIMEOUT).and_then(|l| rows(l, ask_id)) {' '    match find(&Store::new(paths.clone(), TreeSource::GitRev(sha.clone())), ledger, ask_id) {'
mutate $tree '        _ => "/usr/bin/git",' '        _ => "git",'
mutate $tree '        "macos" => "/Library/Developer/CommandLineTools/usr/bin/git",' '        "macos" => "/usr/bin/git",'
mutate $tree '    let mut cmd = Command::new(git());
    cmd.env_clear().env("PATH", git_path());
    if let Some(home)' '    let mut cmd = Command::new(git());
    cmd.env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_default());
    if let Some(home)'
mutate $tree '    cmd.env_clear().env("PATH", git_path()).env("xcrun_nocache", "1");
    for key in GIT_ENV_KEPT {' '    cmd.env("PATH", git_path()).env("xcrun_nocache", "1");
    for key in GIT_ENV_KEPT {'
mutate $tree '                let _ = pipe.take(limit as u64 + 1).read_to_end(&mut buf);' '                let _ = { let mut pipe = pipe; pipe.read_to_end(&mut buf) };'
# The floor (owner decision 2026-11-09, "Set the floor, fix, re-check"): git root's alone, checked
# before each answer read; xcrun's cache off; each verified read bounded in bytes and in time.
mutate $tree '        if meta.uid != 0 {' '        if false {'
mutate $tree '        if meta.mode & 0o022 != 0 {' '        if false {'
# The narrow re-check (owner decision 2026-11-10): every folder above the binary as given, the
# group-write bit, no symbolic link on the path, and a deadline on the presence check.
mutate $tree '    for at in path.ancestors() {' '    for at in path.ancestors().take(1) {'
mutate $tree '    for at in path.ancestors() {' '    for at in path.ancestors().skip(1) {'
mutate $tree '    for at in path.ancestors() {' '    for at in path.ancestors().take_while(|p| p.parent().is_some()) {'
mutate $tree '        if meta.mode & 0o022 != 0 {' '        if meta.mode & 0o002 != 0 {'
mutate $tree '        if meta.is_symlink {' '        if false {'
mutate $tree '    let (status, _, _) = run_bounded(cmd, "git cat-file -e", 64, timeout)?;' '    let (status, _, _) = run_bounded(cmd, "git cat-file -e", 64, Duration::from_secs(3600))?;'
mutate $asks '    trusted_git().map_err(|e| unread(format!("the git Maestro runs is not root'"'"'s alone: {e}")))?;' ''
mutate $tree '    cmd.env("xcrun_nocache", "1");' ''
mutate $tree '    let body = git_bytes(root, &["cat-file", "commit", commit], MAX_OBJECT, timeout)?;
    check(&format, "commit", commit, &body)?;
    let tree = String::from_utf8_lossy(&body)' '    let body = git_bytes(root, &["cat-file", "commit", commit], 4 * MAX_OBJECT, timeout)?;
    check(&format, "commit", commit, &body)?;
    let tree = String::from_utf8_lossy(&body)'
mutate $tree $'        let body = git_bytes(root, &["cat-file", "tree", &id], MAX_OBJECT, timeout)?;\n        check(&format, "tree", &id, &body)?;\n        let last = i + 1 == parts.len();' $'        let body = git_bytes(root, &["cat-file", "tree", &id], 4 * MAX_OBJECT, timeout)?;\n        check(&format, "tree", &id, &body)?;\n        let last = i + 1 == parts.len();'
mutate $tree '    let blob = git_bytes(root, &["cat-file", "blob", &id], limit, timeout)?;' '    let blob = git_bytes(root, &["cat-file", "blob", &id], MAX_OBJECT, timeout)?;'
mutate $tree '    if out.len() > limit {
        return Err(format!("{what} said more than' '    if false {
        return Err(format!("{what} said more than'
mutate $tree '    let (status, out, _) = run_bounded(cmd, &what, limit, timeout)?;' '    let (status, out, _) = run_bounded(cmd, &what, limit, Duration::from_secs(3600))?;'
mutate $tree '    if out.len() > MAX_LS_REMOTE {
        // The reader stopped' '    if false {
        // The reader stopped'
mutate $tree 'false if std::time::Instant::now() >= deadline => break false,' 'false if false => break false,'
# The CodeRabbit minors (owner decision 2026-11-10, "Fix the 2 minors, re-check, merge"): ls-remote
# runs in `/`, never in the repository the process runs from; the group is killed on both paths, so
# a helper that outlives git cannot hold the readers.
mutate $tree '    cmd.current_dir("/");' ''
mutate $tree '    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);' ''
mutate $tree '    if out.len() > MAX_LS_REMOTE {
        return Err(format!("it said more than' '    if false {
        return Err(format!("it said more than'
mutate $tree '        if name != refname {
            continue;' '        if false {
            continue;'
mutate $tree 'if !(hex && (oid.len() == 40 || oid.len() == 64)) || found.is_some() {' 'if found.is_some() {'
mutate $tree 'if !(hex && (oid.len() == 40 || oid.len() == 64)) || found.is_some() {' 'if !(hex && (oid.len() == 40 || oid.len() == 64)) {'
mutate $asks 'pub const MAIN: &str = "refs/heads/main";' 'pub const MAIN: &str = "HEAD";'
mutate $asks '        .ok_or_else(|| unread(format!("the answers remote has no {MAIN}")))?;' '        .or_else(|| {
            let head = maestro_store::tree::ls_remote_command(&remote, "HEAD", ANSWERS_GIT_CONFIG);
            maestro_store::tree::remote_ref(head, "HEAD", REMOTE_TIMEOUT).ok().flatten()
        })
        .ok_or_else(|| unread(format!("the answers remote has no {MAIN}")))?;'
mutate $asks 'Ok(Found::Row(row)) if row.state() == AskState::Answered => Some(label.to_string()),' 'Ok(Found::Row(_)) => Some(label.to_string()),'
mutate $asks '        out.push_str("...");' ''
mutate $asks 'Refusal::AskLedgerUnread { ledger: ledger.to_string(), detail: clip(&detail) }' 'Refusal::AskLedgerUnread { ledger: ledger.to_string(), detail }'
# P20 round 1: the guards no test killed. The owner check before anything is read or written; the
# busy deadline from the first try; only a waiting node files; a pin at the sequence it was minted
# at; the replay rules for pins and links; an ask is unfiled until linked; echoed text is bounded
# and a ledger name is printable ASCII; the CLI passes --ask on.
mutate $asks '    check_owner(&log, &started, instance, session)?;
    waiting(&log, &started, node)?;' '    waiting(&log, &started, node)?;'
mutate $asks '    let deadline = clock::now().checked_add(ASK_BUSY_DEADLINE).map_err(|_| Refusal::ClockOutOfRange)?;
    loop {' '    loop {
        let deadline = clock::now().checked_add(ASK_BUSY_DEADLINE).map_err(|_| Refusal::ClockOutOfRange)?;'
mutate $asks '        Some(s) if s.state == State::Waiting => Ok((s.iteration.clone(), s.inputs.clone())),' '        Some(s) => Ok((s.iteration.clone(), s.inputs.clone())),'
mutate $asks 'let at = if adoption::only_proposals_since(&log, seen.seq) { log.seq() } else { seen.seq };' 'let at = log.seq();'
mutate $replay '                if !p.amends && predecessor.is_some_and(|r| r.inputs == inputs) {' '                if false {'
mutate $replay '                if !p.amends && predecessor.is_some_and(|r| r.inputs == inputs) {' '                if !p.amends && predecessor.is_some() {'
mutate $replay 'Some(r) if !r.linked && r.ask_id == l.ask_id && r.body_hash == l.body_hash => {' 'Some(r) if !r.linked && r.ask_id == l.ask_id => {'
mutate $replay 'if !self.asks.get(&(id, i)).is_some_and(|r| !r.linked && r.ask_id == w.ask_id) {' 'if !self.asks.get(&(id, i)).is_some_and(|r| r.ask_id == w.ask_id) {'
mutate $replay 'Some(r) if r.linked => {' 'Some(r) if true => {'
# Re-ask when a human node's inputs change, and revalidation when they return (BRO-3655).
mutate $replay '                let inputs = match e.body.get("inputs") {
                    Some(_) => a.inputs,
                    None => Eval::new(self, at).node(id, i).inputs(),
                };' '                let inputs = a.inputs;'
mutate $replay '                let inputs = match p.inputs {
                    Some(inputs) => inputs,
                    None => Eval::new(self, at).node(id, i).inputs(),
                };' '                let inputs = p.inputs.unwrap_or_default();'
mutate $replay '                if let Some(prev) = self.prior_asks.get_mut(&(id, i)).and_then(Vec::pop) {
                    self.asks.insert((id, i), prev);
                }' ''
mutate $replay '        if matches!(node.class, Class::Human { .. }) {
            self.answers.entry(key).or_default().insert(receipt.inputs.clone(), receipt.clone());
        }' ''
mutate $replay '            && let Some((_, r)) = by_inputs.iter().find(|(inputs, _)| same_inputs(inputs, consumed))' '            && let Some((_, r)) = by_inputs.iter().next()'
mutate $replay '        if matches!(n.class, Class::Human { .. }) && !out.reasons.is_empty() {
            out.form = Form::Open;
            return out;
        }' ''
mutate $replay '                    if (supersedes.is_some() && !current.is_some_and(|r| r.amends))
                        || reasons.iter().any(|r| matches!(r, Reason::InputChanged { .. }))
                    {
                        human.push(Reason::InputsChanged { supersedes });
                    }' ''
mutate $replay 'Ok(fold.asks.get(&key).filter(|r| &r.inputs == inputs).cloned())' 'Ok(fold.asks.get(&key).cloned())'
mutate $replay 'Ok(fold.asks.get(&key).filter(|r| &r.inputs == inputs).cloned())' 'Ok(fold.asks.get(&key).filter(|r| &r.inputs == inputs).or_else(|| fold.prior_asks.get(&key)?.iter().rev().find(|r| &r.inputs == inputs)).cloned())'
mutate $replay 'self.asks.get(&key).filter(|r| same_inputs(&r.inputs, consumed))' 'self.asks.get(&key).filter(|r| same_inputs(&r.inputs, consumed)).or_else(|| self.prior_asks.get(&key)?.iter().rev().find(|r| same_inputs(&r.inputs, consumed)))'
mutate $replay '    Ok(fold.asks.get(&(id.as_str(), i)).filter(|r| &r.inputs != inputs).cloned())' '    Ok(None)'
mutate $asks '    if let Some(prev) = &supersedes {
        body.insert("supersedes".into(), Value::String(prev.clone()));
        body.insert("reason".into(), Value::String(reason.clone().unwrap_or_default()));
    }' ''
mutate $replay '                            && p.supersedes.as_deref() == Some(r.ask_id.as_str())' '                            && true'
mutate $asks '    let pin = AskPinned { iteration, inputs: Some(inputs.clone()), ..pin };' '    let pin = AskPinned { iteration, inputs: Some(BTreeMap::new()), ..pin };'
mutate $asks 'let mut out: String = text.chars().take(MAX_ECHO).collect();' 'let mut out: String = text.chars().collect();'
mutate $asks ' || !filing.ledger.bytes().all(|b| b.is_ascii_graphic())' ''
mutate $cli 'let ask = json_arg("--ask", ask.as_deref())?;' 'let ask: Option<Value> = None;'
# Owner-approved adoption and retirement (BRO-3635; ADR decisions 6 and 7): an agent proposes, the
# owner decides, the kernel applies only the owner's approve option, read from landed main.
adopt=crates/flow/src/kernel/adoption.rs
# BRO-4011: the default is recommended, and refused filings do not reset the stop bound.
mutate $adopt '"status_quo": true, "recommended": true' '"status_quo": true'
mutate $fk/stop.rs '.find(|e| !super::adoption::BOOKKEEPING.contains(&e.kind.as_str()) && e.kind != StopUnblockable::KIND)' '.find(|_| true)'
mutate $fk/stop.rs '.find(|e| !super::adoption::BOOKKEEPING.contains(&e.kind.as_str()) && e.kind != StopUnblockable::KIND)' '.find(|e| e.kind != StopUnblockable::KIND)'
# The gate's own StopUnblockable record is not progress, or its release re-arms the gate.
mutate $fk/stop.rs '.find(|e| !super::adoption::BOOKKEEPING.contains(&e.kind.as_str()) && e.kind != StopUnblockable::KIND)' '.find(|e| !super::adoption::BOOKKEEPING.contains(&e.kind.as_str()))'

# Only the approve option exactly; anything else is declined and changes nothing.
mutate $adopt '    if answer_option.as_deref() != Some(proposal.approve_option()) {' '    if false {'
mutate $adopt '    if answer_option.as_deref() != Some(proposal.approve_option()) {' '    if answer_option.as_deref().map(str::to_lowercase).as_deref() != Some(proposal.approve_option()) {'
# The owner adopts nothing; an approval applies only while the owner it named still owns it.
mutate $adopt '        if proposal == Proposal::Adoption && current == me {' '        if false {'
mutate $adopt '    if owners.since != rec.epoch {' '    if false {'
# P20 round 1: a proposal belongs to the ownership epoch it was pinned under, so it is stale for
# good once the instance changes owner, even back to the same owner (A, C, A); only asking again
# proposes anew, and a declined proposal says declined on every call until then.
mutate $adopt '    let stale = seen.rec.as_ref().is_some_and(|r| r.epoch != seen.owners.since);' '    let stale = seen.rec.as_ref().is_some_and(|r| seen.owners.owner.as_ref() != Some(&r.owner));'
mutate $adopt '        Some(rec) if stale => {' '        Some(rec) if false => {'
mutate $adopt '        Some(_) if stale && again => pin(ledger, paths, instance, proposal, &me, &seen, filing)?,' ''
mutate $adopt '        if r.epoch != self.since {' '        if self.owner.as_ref() != Some(&r.owner) {'
mutate $adopt 'state: match (r.epoch == self.since, r.ask.linked) {' 'state: match (true, r.ask.linked) {'
mutate $adopt 'state: match (r.epoch == self.since, r.ask.linked) {' 'state: match (self.owner.as_ref() == Some(&r.owner), r.ask.linked) {'
mutate $adopt '        if again {' '        if true {'
# A verdict is recorded only while its writer still owns the instance (the until ran unlocked).
mutate $fk/write.rs '        // The instance may have changed owner while the until ran.
        check_owner(&log, &started, instance, session)?;' ''
# Proposals are bounded per session and instance, and their bookkeeping never fails the owner's
# ask pin, while an adoption landing meanwhile does.
mutate $adopt '    if seen.owners.pins.iter().filter(|by| *by == me).count() >= MAX_PROPOSALS {' '    if false {'
mutate $adopt '                self.pins.push(p.by.clone());' ''
mutate $asks 'let at = if adoption::only_proposals_since(&log, seen.seq) { log.seq() } else { seen.seq };' 'let at = seen.seq;'
mutate $adopt '.all(|e| BOOKKEEPING.contains(&e.kind.as_str()))' '.all(|e| KINDS.contains(&e.kind.as_str()))'
# The guards no test killed: a proposal that changed (replaced) records nothing; nothing counts
# after `Retired`; a pin names the current owner; an approval matches its kind; no owner, no proposal.
mutate $adopt '        Some(now) if now == expect => {}' '        Some(_) => {}'
mutate $adopt '        if self.retired.is_some() {
            return Ok(Err("retired"));' '        if false {
            return Ok(Err("retired"));'
mutate $adopt '                if self.owner.as_ref() != Some(&p.owner) {' '                if false {'
mutate $adopt 'r.ask.ask_id == approval.ask_id && r.proposal == kind) else {' 'r.ask.ask_id == approval.ask_id) else {'
mutate $adopt '        let Some(current) = &owners.owner else {' '        let Some(current) = owners.owner.as_ref().or(Some(me)) else {'
# P20 round 2: replay takes a pin only within the current ownership epoch (a forged future epoch
# never applies when the owner returns; a past one evicts nothing), and a pin in a new epoch
# replaces the session's stale unlinked one.
mutate $adopt '                if p.epoch != self.since {
                    return Ok(Err("not_this_epoch"));' '                if false {
                    return Ok(Err("not_this_epoch"));'
mutate $adopt 'if !self.proposals[i].ask.linked && self.proposals[i].epoch == p.epoch {' 'if !self.proposals[i].ask.linked {'
# The kernel's keys (the question, the options, the default) are never the agent's.
mutate $adopt '["id", "uid", "ask", "asked_at", "headline", "options", "default", "preanswerable"]' '["id", "uid", "ask", "asked_at", "headline", "uid", "uid", "uid"]'
# The flows lock is never held while a proposal is filed.
mutate $adopt '    asks::file_and_confirm(ledger, paths, session, rec.ask.clone(), |ledger, confirmed| {' '    let _held = crate::Reader::new(ledger.root(), crate::Options::default())?.lock()?;
    asks::file_and_confirm(ledger, paths, session, rec.ask.clone(), |ledger, confirmed| {'
# An approved retirement moves the instance, as operator::retire does; so does the next call after
# a crash between `Retired` and the move.
mutate $adopt '            crate::operator::retire_held(&guard, instance)?;' ''
mutate $adopt '        return Err(Refusal::ProposalChanged { ask_id }.into());
    }
    crate::operator::retire_held(&guard, instance)?;' '        return Err(Refusal::ProposalChanged { ask_id }.into());
    }'
# Replay takes an owner only from a standing linked proposal, by its proposer, of the owner it
# named, answered with the approve option; a link names its pin's hash.
mutate $adopt '        if !r.ask.linked {
            return Err("not_linked");' '        if false {
            return Err("not_linked");'
mutate $adopt '        if r.by != *by {' '        if false {'
mutate $adopt '        if r.epoch != self.since {' '        if false {'
mutate $adopt '        if approval.answer_option != kind.approve_option() {' '        if false {'
mutate $adopt '                if self.proposals[i].owner != a.from {' '                if false {'
mutate $adopt 'Some(r) if !r.ask.linked && r.ask.body_hash == l.body_hash => r.ask.linked = true,' 'Some(r) if !r.ask.linked => r.ask.linked = true,'
# After `Adopted`: the claims taken before it are the former owner's; the current owner writes; a
# log ending in `Retired` takes no write; status names the current owner; replay reads the kinds.
mutate $adopt '                self.since = e.seq;' ''
mutate $fk/write.rs '    if let Some(owners) = owners
        && rec.seq < owners.since
    {' '    if false {'
mutate $fk/write.rs '    let Some(owner) = &owners.owner else {' '    let Some(owner) = &started.owner else {'
mutate $fk/write.rs '    if owners.retired.is_some() {' '    if false {'
mutate $replay 'owner: self.owners.owner.as_ref().map(|o| o.session.clone()),' 'owner: started.owner.as_ref().map(|o| o.session.clone()),'
mutate $replay '        if adoption::KINDS.contains(&e.kind.as_str()) {' '        if false {'
# The tools take no answer and no ask id, and each proposes its own change; the CLI passes --ask on.
mutate $mf '#[serde(deny_unknown_fields)]
pub struct FlowProposeArgs {' 'pub struct FlowProposeArgs {'
mutate $mf 'if name == PROPOSE_ADOPTION { kernel::propose_adoption } else { kernel::propose_retirement }' 'if name == PROPOSE_ADOPTION { kernel::propose_retirement } else { kernel::propose_adoption }'
mutate $cli 'let body = json_arg("--ask", ask.as_deref())?;' 'let body: Option<Value> = None;'
# The verifier pilot (BRO-3636). Commands an agent's PATH cannot stand in for: `maestro` is the
# kernel's own executable; `sh`, `git` and `test` the system's root-owned files at their real path,
# under the name they were given; every command searches the fixed system PATH but the project's
# own command in a snapshot, which searches the caller's for its toolchain.
mutate $fx '    if name == "maestro" {' '    if false {'
mutate $fx '        "git" => vec![maestro_store::tree::git()],' '        "never" => vec![maestro_store::tree::git()],'
mutate $fx '        let checked = std::fs::canonicalize(c)' '        let checked = Ok::<_, std::io::Error>(PathBuf::from(c))'
mutate $fx '            .and_then(|real| maestro_store::tree::check_root_owned(&real).map(|()| real));' '            .and_then(|real| Ok::<_, String>(real));'
mutate $fx '            std::os::unix::process::CommandExt::arg0(&mut cmd, name);' ''
mutate $fx '            cmd.env("PATH", maestro_store::tree::git_path());' '            cmd.env("PATH", std::env::var_os("PATH").unwrap_or_default());'
mutate $fk/write.rs '    let feed = Feed { search: Search::Trusted, stdin: plan.stdin.as_deref(), extra_env: &[] };' '    let feed = Feed { search: Search::Caller, stdin: plan.stdin.as_deref(), extra_env: &[] };'
mutate $fk/snapshot.rs '        Feed { search: Search::Caller, stdin, extra_env: &[] },' '        Feed { search: Search::Trusted, stdin, extra_env: &[] },'
# A work verify reads outputs on stdin; opt-in definitions also feed consumed receipts to verifies
# and pure and observe runs. The file never blocks the kernel; `{{outputs.*}}` in any command, a
# snapshot or the workdir is refused at compile time (an IR pinned before keeps its run-time
# refusal).
mutate $fx '        Some(Ok(file)) => cmd.stdin(Stdio::from(file)),' '        Some(Ok(_)) => cmd.stdin(Stdio::null()),'
mutate $fk/write.rs '        judges.then(|| serde_json::to_vec(outputs).unwrap_or_default())' '        false.then(|| serde_json::to_vec(outputs).unwrap_or_default())'
mutate $fk/write.rs '            guard_input(&held.log, &held.started, &held.rec.node).map_err(|e| ("input_invalid", e.to_string()))?;' '            serde_json::json!({});'
mutate $fk/ir.rs '    } else if ir.receipt_stdin {' '    } else if false {'
mutate $fk/write.rs '    let stdin = if ir.receipt_stdin' '    let stdin = if false'
mutate $fk/write.rs 'Some(Class::Pure { .. } | Class::Observe { .. } | Class::Work { .. })' 'Some(Class::Observe { .. } | Class::Work { .. })'
mutate $fk/write.rs 'Some(Class::Pure { .. } | Class::Observe { .. } | Class::Work { .. })' 'Some(Class::Pure { .. } | Class::Work { .. })'
mutate $fk/write.rs 'Some(Class::Pure { .. } | Class::Observe { .. } | Class::Work { .. })' 'Some(Class::Pure { .. } | Class::Observe { .. })'
mutate $fk/write.rs 'snapshot::run_in(&plan.cwd, commit, &plan.argv, limits, plan.stdin.as_deref())' 'snapshot::run_in(&plan.cwd, commit, &plan.argv, limits, None)'
mutate $fk/write.rs '        let own = if judges { outputs.clone() } else { Value::Null };' '        let own = Value::Null;'
mutate $fk/write.rs '        let own = if judges { outputs.clone() } else { Value::Null };' '        let own = outputs.clone();'
mutate $fk/snapshot.rs 'Feed { search: Search::Caller, stdin, extra_env: &[] }' 'Feed { search: Search::Caller, stdin: None, extra_env: &[] }'
mutate $fk/write.rs '        Some(Class::Pure { run }) | Some(Class::Observe { run, .. }) => (run, Step::Command, false),' '        Some(Class::Pure { run }) | Some(Class::Observe { run, .. }) => (run, Step::Command, true),'
mutate $fk/write.rs '        Some(Class::Work { verify, .. }) => (verify, Step::Command, true),' '        Some(Class::Work { verify, .. }) => (verify, Step::Command, false),'
mutate $fk/compile.rs '    check_no_outputs_placeholders(&ir)?;' ''
mutate $fk/compile.rs '    let mut words: Vec<(String, &String)> = ir.workdir.iter().map(|w| ("the workdir".to_string(), w)).collect();' '    let mut words: Vec<(String, &String)> = Vec::new();'
mutate $fk/compile.rs '            Class::Effect { run, reconcile, .. } => vec![run, reconcile],' '            Class::Effect { run, .. } => vec![run],'
mutate $fk/compile.rs '.chain(&n.snapshot)' '.chain(&None::<String>)'
# The project's check runs in a snapshot of one commit (a full object id), never in the working
# tree: a shared clone of the repository (its history and tags, read in place) with that commit
# checked out detached, removed whatever the command came to, a read-only tree included. The
# history is there, so a check could check out another commit; the run is then `snapshot_moved`
# (below). Only a pure node runs in one, in IR version 4.
mutate $fk/write.rs '        Some(commit) => snapshot::run_in(&plan.cwd, commit, &plan.argv, limits, plan.stdin.as_deref()),' '        Some(_) => exec::run(&plan.argv, &plan.cwd, limits, Feed { search: Search::Caller, stdin: None, extra_env: &[] }),'
mutate $fk/write.rs '            if !snapshot::is_object_id(&commit) {' '            if false {'
mutate $fk/snapshot.rs '    matches!(commit.len(), 40 | 64) && ' '    true && '
mutate $fk/snapshot.rs '        remove(&self.root);' ''
# The run's timeout is one deadline that setup and the command share. A check that moved the
# snapshot's HEAD (off the commit, onto a branch, away and back, its log rewritten) is refused.
mutate $fk/snapshot.rs '            match exec::supervise(cmd, &left(limits, deadline)).0 {' '            match exec::supervise(cmd, limits).0 {'
mutate $fk/snapshot.rs $'    let ran = exec::run(\n        argv,\n        &snapshot.root,\n        &left(limits, deadline),' $'    let ran = exec::run(\n        argv,\n        &snapshot.root,\n        limits,'
mutate $fk/snapshot.rs '    let left = deadline.saturating_duration_since(Instant::now());' '    let left = limits.timeout;'
mutate $fk/snapshot.rs '    match snapshot.moved(commit) {' '    match None::<String> {'
mutate $fk/snapshot.rs '    (bytes.len() as u64 <= MAX_LOG).then_some(bytes)' '    Some(bytes)'
# The snapshot's HEAD and its log are read only from a regular file, never through a link (a link
# to a regular file is none) and never from a FIFO (none, not an empty file, and no hang: without
# NONBLOCK the open waits for a writer, and the test fails at its 5 s bound).
mutate $fk/snapshot.rs '    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;' '    let flags = rustix::fs::OFlags::NONBLOCK;'
mutate $fk/snapshot.rs '    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;' '    let flags = rustix::fs::OFlags::NOFOLLOW;'
mutate $fk/snapshot.rs '    if !file.metadata().ok()?.is_file() {' '    if false {'
mutate $fk/snapshot.rs '        if head.as_deref().map(|h| h.trim_ascii()) != Some(commit.as_bytes()) {' '        if false {'
mutate $fk/snapshot.rs "            .any(|line| line.split(|b| *b == b' ').nth(1) != Some(commit.as_bytes()));" '            .any(|_| false);'
mutate $fk/snapshot.rs "            return Some(\"the check rewrote the snapshot's HEAD log\".into());" '            return None;'
mutate $fk/snapshot.rs '        let _ = std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));' '        let _ = &dir;'
mutate $fk/ir.rs '        if n.snapshot.is_some() && !matches!(n.class, Class::Pure { .. }) {' '        if false {'
mutate $fk/ir.rs '    } else if ir.nodes.values().any(|n| n.snapshot.is_some()) {' '    } else if false {'
# The receipt verifier, dogfood-receipt@1: the outputs name the receipt and its digest, within
# their bound; each file is opened without following a link and without blocking, and read only
# when regular; the receipt hashes to the named digest (the log pins it), within its bound, well
# formed, for the head and surface, says pass; its evidence, from the receipt's folder when
# relative and within its bound, hashes to the receipt's digest. Each failure its own code.
dog=crates/flow/src/dogfood.rs
mutate $dog '    if input.len() > MAX_OUTPUTS {' '    if false {'
mutate $dog '    if input.len() > MAX_OUTPUTS {' '    if input.len() >= MAX_OUTPUTS {'
mutate $dog '    if named.receipt.is_empty() || named.receipt.len() > MAX_FIELD {' '    if false {'
mutate $dog '    if !is_digest(&named.receipt_sha256) {' '    if false {'
mutate $dog '    if receipt_sha256 != named.receipt_sha256 {' '    if false {'
mutate $dog '    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;' '    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;'
mutate $dog '    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;' '    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;'
mutate $dog '    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;' '    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW;'
mutate $dog '        Err(Errno::NOENT) => return Err(Unopened::Missing),' '        Err(Errno::NOENT) => return Err(Unopened::Unreadable("gone".to_string())),'
mutate $dog '        Err(Errno::LOOP) => return Err(Unopened::NotRegular("it is a symbolic link".to_string())),' '        Err(Errno::LOOP) => return Err(Unopened::Unreadable("a loop".to_string())),'
mutate $dog '    if kind != FileType::RegularFile {' '    if false {'
mutate $dog '    if bytes.len() > MAX_RECEIPT {' '    if false {'
mutate $dog '    if bytes.len() > MAX_RECEIPT {' '    if bytes.len() >= MAX_RECEIPT {'
mutate $dog '    if receipt.schema != SCHEMA {' '    if false {'
mutate $dog '        if value.trim().is_empty() {' '        if false {'
mutate $dog '        if value.len() > MAX_FIELD {' '        if false {'
mutate $dog '        if value.len() > MAX_FIELD {' '        if value.len() >= MAX_FIELD {'
mutate $dog '    if !is_digest(&receipt.evidence.sha256) {' '    if false {'
mutate $dog 'b.is_ascii_digit() || (b'"'"'a'"'"'..=b'"'"'f'"'"').contains(&b)' 'b.is_ascii_hexdigit()'
mutate $dog '    if receipt.at.parse::<jiff::Timestamp>().is_err() {' '    if false {'
mutate $dog '#[serde(deny_unknown_fields)]
pub struct Receipt {' 'pub struct Receipt {'
mutate $dog '#[serde(deny_unknown_fields)]
pub struct Evidence {' 'pub struct Evidence {'
mutate $dog '    if receipt.head != head {' '    if false {'
mutate $dog '    if receipt.surface != surface {' '    if false {'
mutate $dog '    if receipt.result != Outcome::Pass {' '    if false {'
mutate $dog '        Some(dir) if evidence.is_relative() => dir.join(evidence),' '        Some(dir) if false => dir.join(evidence),'
mutate $dog '    if read > limit {' '    if false {'
mutate $dog '    if got != receipt.evidence.sha256 {' '    if false {'
# The CLI exits with each failure's own status, which the kernel records in its refusal.
mutate $cli '            std::process::ExitCode::from(failure.exit())' '            std::process::ExitCode::FAILURE'
# The CLI reads its input to one byte past the verifier's bound, so outputs one byte too long are
# refused for their size, never cut to fit.
mutate $cli '    let limit = maestro_flow::dogfood::MAX_OUTPUTS as u64 + 1;' '    let limit = maestro_flow::dogfood::MAX_OUTPUTS as u64;'
# verify@1 itself (V1 to V4). V1: pin compares HEAD with params.head, maps a moved one to `moved`,
# and carries fresh_for. V2: check runs only on at_head, in a snapshot of params.head. V4: exercise
# only with a declared surface (the surface node's own `test -n`), its receipt bound to the params'
# head. The kernel guards these rest on are anchored above and reused here: freshness by `fresh_for`
# (`age > secs(*f)`, three mutants), a stale observation blocking its dependents (`Form::Open if
# !stale.is_empty()`), write-time freshness in complete (`if !held.next.enabled.iter().any(..)`), a
# switch on the recorded value (`e.value.as_deref() != Some(case.value.as_str())`), V3's exit status
# (`_ => (exit != 0).then(`) and the exit_map (`!exit_map.iter().any(|m| m.exit == exit)`).
vy=crates/flow/flows/verify.yaml
mutate $vy 'test "$(git -C "$1" rev-parse HEAD)" = "$2"' 'true'
mutate $vy 'exit_map: {0: at_head, 1: moved}' 'exit_map: {0: at_head, 1: at_head}'
mutate $vy 'fresh_for: 10m' 'fresh_for: 1000000h'
mutate $vy '    switch: {on: pin, case: at_head}
' ''
mutate $vy '    snapshot: "{{params.head}}"
' ''
mutate $vy '    switch: {on: surface, case: declared}
' ''
mutate $vy '    run: [test, -n, "{{params.surface}}"]' '    run: [test, -z, "{{params.surface}}"]'
mutate $vy '"--head={{params.head}}"' '"--head={{params.repo}}"'
# kernel-ready@2 (BRO-3842, BRO-4044), crates/cli/tests/kernel_ready.rs: every check node refuses its
# subject broken. pin refuses another head and a tracked change; the checks run the script
# committed at the head, not the working tree's; the chain is one order (the driver test's steps);
# exercise is routed away from the writer's provider and its receipt is bound to the head; and no
# node waits on the owner (an owner node added back is caught by the driver test). The observe nodes' exit_map and a refused pure command are the kernel guards proven
# above for verify@1.
ky=crates/flow/flows/kernel-ready.yaml
mutate $ky 'test "$(git -C "$1" rev-parse HEAD)" = "$2" && ' ''
mutate $ky ' && s=$(git -C "$1" status --porcelain --untracked-files=no) && test -z "$s"' ''
mutate $ky 's=$(git -C "$1" status --porcelain --untracked-files=no) && test -z "$s"' 'test -z "$(git -C "$1" status --porcelain --untracked-files=no)"'
mutate $ky '    needs: [suite]
' ''
mutate $ky '    routing: {provider: "different_from(params.writer_provider)"}
' ''
mutate $ky '"--head={{params.head}}"' '"--head={{params.repo}}"'
mutate $ky '"--surface={{params.surface}}"]
' '"--surface={{params.surface}}"]
  ready: {class: human, needs: [exercise], ask: "Is it ready?"}
'
mutate $ky 's=$(git show "$1:scripts/kernel-ready.py") && exec python3 -I -c "$s" installed' 's=$(cat scripts/kernel-ready.py) && exec python3 -I -c "$s" installed'
mutate $ky 's=$(git show "$1:scripts/kernel-ready.py") && exec python3 -I -c "$s" mcp-tools' 's=$(cat scripts/kernel-ready.py) && exec python3 -I -c "$s" mcp-tools'
mutate $ky 's=$(git show "$1:scripts/kernel-ready.py") && exec python3 -I -c "$s" stop-gate' 's=$(cat scripts/kernel-ready.py) && exec python3 -I -c "$s" stop-gate'
mutate $ky 's=$(git show "$1:scripts/kernel-ready.py") && exec python3 -I -c "$s" consumers' 's=$(cat scripts/kernel-ready.py) && exec python3 -I -c "$s" consumers'
# Its checks (scripts/kernel-ready.py): the installed binary's build commit is the head; the MCP
# server lists every flow verb with a twin (and only clap's help, driver-skill and stop-gate have
# none); the gate is wired for both harnesses through the installed binary itself, and Codex lists
# that hook enabled and trusted; the consumer has a flow, its flows compile with current skills at
# the names the binary gives them, and its agent renders match whenever agents/ or a render folder
# exists (checked directly, not through its Makefile).
kp=scripts/kernel-ready.py
mutate $kp '    if commit != head:' '    if False:'
mutate $kp '    missing = [n for n in expected if n not in names]' '    missing = []'
mutate $kp 'NO_MCP_TWIN = {"help", "driver-skill", "stop-gate", "repack", "inline-blobs", "compile-graph"}' 'NO_MCP_TWIN = {"help", "driver-skill", "stop-gate", "repack", "inline-blobs", "compile-graph", "spine"}'
mutate $kp '        if out.returncode != 0 or report.get("wired") is not True:' '        if False:'
mutate $kp '    if not gates:' '    if False:'
mutate $kp 'h.get("enabled") is not True or ' ''
mutate $kp ' or h.get("trustStatus") != "trusted"' ''
mutate $kp '        if not flows:' '        if False:'
mutate $kp '            name = skill_name(maestro, flow.resolve())' '            name = f"flow-{flow.stem}-v1"'
mutate $kp 'for line in lines[1:end] if line.startswith("name: ")' 'for line in lines if line.startswith("name: ")'
mutate $kp '        agents = os.path.lexists(Path(root, "agents")) or any(os.path.lexists(Path(root, d)) for d in RENDER_DIRS)' '        agents = Path(root, "agents").is_dir()'
mutate $kp 'RENDER_DIRS = (".claude/agents", ".gemini/agents", ".grok/agents")' 'RENDER_DIRS = (".claude/agents", ".gemini/agents")'
mutate $kp '            if out.returncode != 0:
                tail = (out.stderr or out.stdout).strip().splitlines()[-2:]
                raise Unsound(f"{flow}' '            if False:
                tail = (out.stderr or out.stdout).strip().splitlines()[-2:]
                raise Unsound(f"{flow}'
mutate $kp '            if out.returncode != 0:
                tail = (out.stderr or out.stdout).strip().splitlines()[-2:]
                raise Unsound(f"the agent renders' '            if False:
                tail = (out.stderr or out.stdout).strip().splitlines()[-2:]
                raise Unsound(f"the agent renders'
mutate $kp '        foreign = [c for c in commands[harness] if not gate_command(c, maestro, harness)]' '        foreign = []'
mutate $kp '        and words[1:] == ["flow", "stop-gate", "--harness", harness]' '        and words[1:5] == ["flow", "stop-gate", "--harness", harness]'
# The build commit in `maestro --version` (crates/cli/build.rs): `-dirty` exactly when the checkout
# differs from HEAD. A mutant here is itself such a difference, so the version test expects
# `-dirty` and a build that drops it fails.
br=crates/cli/build.rs
bc=crates/cli/src/build_commit.rs
mutate $bc '    let text = std::str::from_utf8(raw).ok()?;' '    let text = &*String::from_utf8_lossy(raw);'
mutate $bc '    if entries.is_empty() || entries.iter().any(|e| e.chars().any(char::is_control)) {' '    if entries.is_empty() {'
mutate $bc '    if entries.is_empty() || entries.iter().any(|e| e.chars().any(char::is_control)) {' '    if entries.iter().any(|e| e.chars().any(char::is_control)) {'
mutate $br '                Some(Ok(out)) if out.status.success() && out.stdout.is_empty() => head,' '                _ => head,'
mutate $br '                _ => format!("{head}-dirty"),' '                _ => head,'
# BRO-4018 (crates/hosts/tests/performer.rs): a T3 provider-thread row's recorded driver decides the
# harness; an acpRegistry instance is attested only by name; an unknown driver attests none; every
# row must record the same driver; the SQLite reader reports the drivers.
t3h=crates/hosts/src/t3.rs
mutate $t3h '        "codex" => Harness::Codex,
        "claudeAgent" => Harness::ClaudeCode,' '        "codex" => Harness::Other("codex".into()),
        "claudeAgent" => Harness::ClaudeCode,'
mutate $t3h '        "acpRegistry" => acp_harness(instance),' '        "acpRegistry" => harness_of(instance),'
mutate $t3h '        other => Harness::Other(format!("{other}:{instance}")),' '        _ => harness_of(instance),'
mutate $t3h '        "gemini-vertex" => Harness::Gemini,
        other => Harness::Other(format!("acpRegistry:{other}")),' '        other => harness_of(other),'
mutate $t3h '(drivers.len() == rows.len() && drivers.iter().all(|d| d == driver))' '(drivers.iter().all(|d| d == driver))'
mutate $t3h '(drivers.len() == rows.len() && drivers.iter().all(|d| d == driver))' '(drivers.len() == rows.len())'
mutate $t3h '            "provider_drivers": provider_drivers,' '            "provider_drivers": None,'
# The accepting spine: receipts replay accepted only; one record per (node, iteration), at its
# first place with its latest result; choices and answers on it. Two runs are compared only as
# runs of one definition (name and IR hash), a precondition reported on its own; then a record
# missing on either side, skipped told from reordered, the edge, the exit.
spn=$fk/spine.rs
mutate $spn '    for e in log.events.iter().filter(|e| !set_aside.contains(&e.seq)) {' '    for e in log.events.iter().filter(|_| true) {'
mutate $spn '            Some(&i) => records[i] = record,' '            Some(_) => records.push(record),'
mutate $spn '            Some(&i) => records[i] = record,' '            Some(_) => {}'
mutate $spn '            Chosen::KIND => {' '            "never" => {'
mutate $spn '            Answered::KIND => {' '            "nor" => {'
mutate $spn '    (instance.flow != against.flow || instance.ir_hash != against.ir_hash).then(' '    (instance.flow != against.flow).then('
mutate $spn '    (instance.flow != against.flow || instance.ir_hash != against.ir_hash).then(' '    (instance.ir_hash != against.ir_hash).then('
mutate $spn '            (Some(x), None) => return Some(skipped(x, index, Side::Against)),' '            (Some(_), None) => break,'
mutate $spn '            (None, Some(y)) => return Some(skipped(y, index, Side::Instance)),' '            (None, Some(_)) => break,'
mutate $spn '        if x.key() != y.key() {' '        if false {'
mutate $spn '            let Some(against_index) = find(b, x) else {' '            let Some(against_index) = find(b, x).or(Some(0)) else {'
mutate $spn '            if find(a, y).is_none() {' '            if false {'
mutate $spn '        if x.edge != y.edge {' '        if false {'
mutate $spn '        if x.exit != y.exit {' '        if false {'
# The tool checks the definitions first, and a difference is a refusal the CLI exits 1 on, never
# an ok; another definition exits 3.
mutate $mf '        if let Some(mismatch) = kernel::definition_mismatch(&mine, &other) {' '        if let Some(mismatch) = None::<kernel::DefinitionMismatch> {'
mutate $mf '                let mut v = refusal("spine_differs", &difference, false);' '                let mut v = json!({ "ok": true, "code": "spine_differs" });'
mutate $cli '                return std::process::ExitCode::from(3);' '                return std::process::ExitCode::from(1);'
# Specialist agents (BRO-3636): the source parses strictly, field by field; drift between a source
# and its renders is named (a render missing, differing, longer by a byte, or left by a source
# that is gone, and only a render is ever taken for one); a root without sources is unread.
agt=$fl/agents.rs
mutate $agt '#[serde(deny_unknown_fields)]
struct Source {' 'struct Source {'
mutate $agt '#[serde(deny_unknown_fields)]
pub struct Models {' 'pub struct Models {'
mutate $agt '    if text.len() > MAX_SOURCE {' '    if false {'
mutate $agt '    if s.schema != SCHEMA {' '    if false {'
mutate $agt '    if !plain(&s.name) {' '    if false {'
mutate $agt '            .all(|run| !run.is_empty() && run.bytes()' '            .all(|run| run.bytes()'
mutate $agt '    if file != format!("{}{SUFFIX}", s.name) {' '    if false {'
mutate $agt '    if s.description.trim().is_empty() || s.description.len() > MAX_DESCRIPTION {' '    if s.description.len() > MAX_DESCRIPTION {'
mutate $agt '    if s.description.trim().is_empty() || s.description.len() > MAX_DESCRIPTION {' '    if s.description.trim().is_empty() {'
mutate $agt '    if s.role.trim().is_empty() {' '    if false {'
mutate $agt '        if model.is_empty() || model.len() > MAX_MODEL || !ok {' '        if model.is_empty() || model.len() > MAX_MODEL {'
mutate $agt '        if model.is_empty() || model.len() > MAX_MODEL || !ok {' '        if model.len() > MAX_MODEL || !ok {'
mutate $agt '        if !plain(skill) {' '        if false {'
mutate $agt '        if s.skills[..i].contains(skill) {' '        if false {'
mutate $agt '    if s.outputs.get("type") != Some(&Value::from("object")) {' '    if false {'
mutate $agt '            Some(folder) => match folder.kind(file)? {
                None => DriftKind::Missing,' '            Some(folder) => match folder.kind(file)? {
                None => continue,'
mutate $agt '            Some(bytes) if bytes != r.text.as_bytes() => DriftKind::Differs,' '            Some(_) if false => DriftKind::Differs,'
mutate $agt 'match folder.read(file, r.text.len())? {' 'match folder.read(file, r.text.len() - 1)? {'
mutate $agt '            if agents.iter().any(|a| a.name == stem) {' '            if false {'
mutate $agt '.is_some_and(|line| line.starts_with(MARKER.as_bytes()))' '.is_some()'
mutate $agt '            if generated {' '            if false {'
mutate $agt '    for entry in std::fs::read_dir(&dir).map_err(|e| io(&dir, e))? {' '    for entry in std::fs::read_dir(&dir).into_iter().flatten() {'
mutate $cli '        if let Some(drift) = agents::check(root)? {' '        if let Some(drift) = None::<agents::Drift> {'
# An unknown agent: only an `agent:` performer names one; a definition naming one with no source
# does not compile, at any call; `next` gives an agent performer its launch spec, and an agent a
# pinned IR names that this build lacks is an unknown_agent spec, never none.
mutate $agt '    performer.strip_prefix(PERFORMER)' '    Some(performer)'
mutate $fk/compile.rs '                .find(|a| a.name == name)' '                .find(|_| false)'
mutate $fk/compile.rs '                .or_else(|| crate::agents::find(name))' '                .or_else(|| crate::agents::find("verifier"))'
mutate $fk/compile.rs '    let path = path.filter(|p| p.is_absolute()).ok_or(CompileError::AgentsRootNeedsPath)?;' '    let path = path.unwrap_or(std::path::Path::new("/missing-definition"));'
mutate $agt '    Some(match find(name) {' '    Some(match find("missing") {'
mutate $fk/compile.rs '            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,' '            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,'
mutate $fk/compile.rs '        if FileType::from_raw_mode(stat.st_mode as _) != FileType::RegularFile {' '        if false && FileType::from_raw_mode(stat.st_mode as _) != FileType::RegularFile {'
mutate $fk/compile.rs '        if bytes.len() > crate::agents::MAX_SOURCE {' '        if false {'
mutate $fk/compile.rs '        if !file_path.starts_with(&repo) {' '        if false {'
mutate $fk/compile.rs '        if crate::agents::find(&agent.name).is_some() {' '        if false {'
mutate $fk/compile.rs '        if !file.ends_with(".agent.yaml") {' '        if false {'
mutate $agt '        source_sha256: sha256(text.as_bytes()),' '        source_sha256: sha256(b""),'
mutate $fk/compile.rs '    if !root.starts_with(&repo) {' '    if false {'
mutate $agt '    if let Some(pinned) = &launch.pinned_agent {' '    if let Some(pinned) = &None::<AgentLaunch> {'
mutate $fk/compile.rs '            launch.pinned_agent = Some(agent.launch(launch.skill.as_deref()));' '            launch.pinned_agent = None; let _ = agent;'

mutate $replay '                launch_spec: class.and_then(Class::launch).and_then(agents::launch_spec),' '                launch_spec: None,'
# The driver skill's order is the IR's: a node after everything it waits on, its switch's subject
# and a needed repeat's body included; a skill name past the spec's length is refused; --check
# exits 1 on a skill that is not what the IR generates.
drv=$fl/driver.rs
mutate $drv '                out.insert(spec.agent.clone(), *spec);' '                let _ = spec;'
mutate $drv '.map(|d| at(ir, d, memo) + 1).max().unwrap_or(0);' '.map(|d| at(ir, d, memo) * 0).max().unwrap_or(0);'
mutate $drv '    on.extend(node.switch.as_ref().map(|c| c.on.as_str()));
' ''
mutate $drv 'Need::Repeat { repeat } | Need::Exhausted { repeat } => on.extend(body(repeat)),' 'Need::Repeat { .. } | Need::Exhausted { .. } => {}'
mutate $drv '    if name.len() > agents::MAX_NAME {' '    if false {'
mutate $cli '            if on_disk.as_deref() != Some(skill.as_bytes()) {' '            if false {'
# Round 1 (BRO-3636). No link is followed under the render root: a folder that is a link is
# refused, a render goes in by rename (which replaces a link), --check reads a link at a render
# path as drift, and only a regular file is taken for an orphan. A repeated key in outputs is
# refused at any level.
mutate $agt 'const WALK: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);' 'const WALK: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);'
mutate $agt 'rustix::fs::renameat(&self.fd, tmp.as_str(), &self.fd, name).map_err(|e| self.io(name, e))' 'std::fs::rename(self.path.join(&tmp), self.path.join(name)).map_err(|e| self.io(name, e))'
mutate $agt '                Some(FileType::Symlink) => DriftKind::Link,' '                Some(FileType::Symlink) if false => DriftKind::Link,'
mutate $agt 'const READ: OFlags = OFlags::RDONLY.union(OFlags::NOFOLLOW).union(OFlags::NONBLOCK).union(OFlags::CLOEXEC);' 'const READ: OFlags = OFlags::RDONLY.union(OFlags::NONBLOCK).union(OFlags::CLOEXEC);'
mutate $agt '            if out.insert(key.clone(), value).is_some() {' '            if out.insert(key.clone(), value).is_some() && false {'
mutate $agt '    #[serde(deserialize_with = "strict_json")]
' ''
# The kernel's stop decision: terminal while no node is ready, stale or waiting, and next says
# what status says; the driver skill's loop stops on it.
mutate $replay 'matches!(n.state, State::Ready | State::Stale | State::Waiting)' 'matches!(n.state, State::Ready | State::Stale)'
mutate $replay 'matches!(n.state, State::Ready | State::Stale | State::Waiting)' 'matches!(n.state, State::Ready | State::Waiting)'
mutate $replay 'matches!(n.state, State::Ready | State::Stale | State::Waiting)' 'matches!(n.state, State::Stale | State::Waiting)'
mutate $replay '        terminal: status.terminal,' '        terminal: false,'
mutate $drv 'Then, if `status.terminal` is `true`, stop' 'Then, if every node is done, stop'
# The driver skill: a node outside a repeat waits on the whole body it reaches into; Waits on
# names a switch's subject; the description stays within the spec's limit; a control character
# in a flow's name never ends a line of the frontmatter.
mutate $drv '            Some(r) if repeat_of(id) != Some(r) => out.extend(body(r)),' '            Some(r) if false => out.extend(body(r)),'
mutate $drv '        waits.push(format!("{} (its switch reads it)", code(&case.on)));
' ''
mutate $drv 'if full.chars().count() > MAX_DESCRIPTION { say(skill) } else { full }' 'full'
mutate $drv 'if c.is_control() { '"' '"' } else { c }' 'c'
# --out naming the definition itself, by any path, is refused before anything is written.
mutate $cli '        && same_file(path, definition)' '        && false'
# Round 2 (BRO-3636). A repeat awaiting its until verdict keeps an instance from being terminal.
# The driver skill checks a resumed instance's ir_hash before anything else, takes a terminal
# next as done first, asks a filed ask again (only flow ask reads the answer from main), and
# retries a pending verdict through flow claim a bounded number of times. Gemini CLI launches an
# agent through invoke_agent. The name and model bounds are held.
mutate $replay '                && !repeats.values().any(|r| r.awaiting_verdict);' '                && true;'
mutate $drv 'First, `status.ir_hash` must be `{hash}`' 'First, `status.ir_hash` names the definition'
mutate $drv 'If `next.terminal` is `true`, the flow is done' 'If nothing is enabled, the flow is done'
mutate $drv 'An `owner` or `answer_waiting_to_land` entry needs nothing more' 'Skip an `owner` or `answer_waiting_to_land` entry; it needs nothing more'
mutate $drv 'Retry it with `flow claim --instance <I> --node-id <the first node of its body' 'Wait for it, never `flow claim --instance <I> --node-id <the first node of its body'
mutate $drv 'After {VERDICT_RETRIES} such claims' 'After many such claims'
mutate $agt '                tool: GEMINI_AGENT_TOOL.into(),' '                tool: self.name.clone(),'
mutate $agt '    name.len() <= MAX_NAME' '    name.len() <= MAX_NAME + 1'
mutate $agt 'model.len() > MAX_MODEL' 'model.len() > MAX_MODEL + 1'
# Round 3 (BRO-3636). The check and the write are bound to one open folder: a render's temporary
# file is made new, never through a link (O_EXCL, O_NOFOLLOW); an orphan is removed through the
# descriptor it was found by, and only while it is still a regular file.
mutate $agt 'let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;' 'let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::CLOEXEC;'
mutate $agt 'rustix::fs::unlinkat(&self.fd, name, AtFlags::empty()).map_err(|e| self.io(name, e))?;' 'std::fs::remove_file(self.path.join(name)).map_err(|e| self.io(name, e))?;'
mutate $agt '        if self.kind(name)? != Some(FileType::RegularFile) {' '        if false {'
# Round 3 nits (BRO-3636): a claim token in the verdict retry goes back to 1, never on to a stop
# bullet; an agent flow with no params says none.
mutate $drv 'do that node as step 2 says, then go back to 1. A refusal' 'do that node as step 2 says. A refusal'
mutate $drv 'if ir.params.is_empty() { "none".to_string() }' 'if false { "none".to_string() }'
# Slice 6b-2 (BRO-3636): the Stop-hook gate. The kernel's one predicate: an enabled node, a
# pending verdict, an unfiled ask and a landed answer are work; a former owner's live claim and an
# answer not landed are someone else's; only work refuses a stop. The open instances are the
# session's own and unfinished. StopUnblockable replays as a record that changes no node, is
# written only by the owner and not again until the instance moves. The loop bound refuses one
# position three times, then lets the stop through, and starts again when the instance moves.
stp=$fk/stop.rs
gt=crates/mcp/src/stop.rs
mutate $stp '        !self.work.is_empty()' '        true'
mutate $stp '            Some(c) if c.seq < since => waiting.push(Waiting::Lease {' '            Some(c) if false => waiting.push(Waiting::Lease {'
mutate $stp '        if let (true, Some(node)) = (r.awaiting_verdict, first) {' '        if let (true, Some(node)) = (false, first) {'
mutate $stp '                Reason::Unfiled { .. } => work.push(Work::Ask { node: id.clone(), iteration, supersedes, reason: why }),' '                Reason::Unfiled { .. } => {}'
mutate $stp '                        AnswerSeen::Landed => work.push(Work::Answer { node, iteration, ask_id, ledger }),' '                        AnswerSeen::Landed => waiting.push(Waiting::Owner { node, iteration, ask_id, ledger, landing: None, supersedes, reason: why }),'
mutate $stp '            Reason::InputsChanged { supersedes } => Some((supersedes.clone(), "inputs_changed".to_string())),' '            Reason::InputsChanged { .. } => None,'
mutate $mf '            Reason::InputsChanged { supersedes } => Some((supersedes.as_deref(), "inputs_changed")),' '            Reason::InputsChanged { .. } => None,'
mutate $stp '            if !owners.owner.as_ref().is_some_and(|o| same_owner(o, &me)) || owners.retired.is_some() {' '            if owners.retired.is_some() {'
mutate $stp '            Ok(Some(assess(&log, &started, now, seen)?).filter(|a| !a.terminal))' '            Ok(Some(assess(&log, &started, now, seen)?))'
mutate $stp '        if prior.is_some_and(|p| p.session == *session.session() && p.reason == reason) {' '        if false {'
mutate $stp '    check_owner(&log, &started, instance, session)?;' ''
mutate $stp '            let refusals = if prior >= MAX_REFUSALS {' '            let refusals = if prior > MAX_REFUSALS {'
mutate $stp 'self.counts.get(&a.instance).filter(|c| c.seq >= a.progress_seq)' 'self.counts.get(&a.instance).filter(|_| true)'
# A count saved at a raw seq after the last progress (a gate before progress_seq) still holds.
mutate $stp 'self.counts.get(&a.instance).filter(|c| c.seq >= a.progress_seq)' 'self.counts.get(&a.instance).filter(|c| c.seq == a.progress_seq)'
# A stale assessment does not rewind a newer count.
mutate $stp '            let seq = held.map_or(a.progress_seq, |c| c.seq);' '            let seq = a.progress_seq;'
# Bookkeeping after the gate's record does not make a second record.
mutate $stp '    let last = log.events.iter().rev().find(|e| !super::adoption::BOOKKEEPING.contains(&e.kind.as_str()));' '    let last = log.events.last();'
# BRO-4057: preserve an absent release; intervening events re-arm it.
mutate $stp '        counts.retain(|_, c| c.refusals > MAX_REFUSALS);' '        counts.clear();'
mutate $stp '            open.instances.iter().any(|a| &a.instance == id) || open.unread.iter().any(|a| &a.instance == id)' '            true'
mutate $gt '                Err(load_error) => match Refusals::quarantine(&guard, &me) {' '                Err(load_error) => match Err::<String, KernelError>(KernelError::Encode("disabled".into())) {'
mutate $gt '                    Err(e) => {
                        return self.fail_open(
                            Some(&session),
                            "refusals_unread",
                            &format!(
                                "{}: load failed: {load_error}; quarantine failed: {e}",' '                    Err(e) => {
                        self.out.blocked = true;
                        return self.fail_open(
                            Some(&session),
                            "refusals_unread",
                            &format!(
                                "{}: load failed: {load_error}; quarantine failed: {e}",'
mutate $stp '        prune_quarantines(&dir, &name)?;' ''
mutate $gt '                        let key = format!("refusals_corrupt\n{session}\n{}", Refusals::path(&me).unwrap_or_default());' '                        let key = format!("refusals_corrupt\n{session}\n{path}");'
mutate $gt '                        r.prune(&open);' ''
mutate $gt '            counts.prune(&open);' ''
mutate $gt '            reason.push_str(&format!(" {recovered}"));' '            let _ = recovered;'
mutate $replay '        if e.kind == StopUnblockable::KIND {' '        if false {'
mutate $replay '            self.unblockable.push(record);' ''
mutate $asks '        return AnswerSeen::Landed;' '        return AnswerSeen::Open;'
# The driver skill stops on the kernel's work list, which next and status carry.
mutate $drv 'If `{work}` (beside `next` in step 2' 'If `next.enabled` (beside `next` in step 2'
mutate $mf '        out[kernel::stop::WORK] = work;' ''
# The gate: the harness's own block format; a turn-end program that cannot block records and
# alerts; the fourth stop goes through recorded; it fails open on stdin that is not a Stop hook's
# (and past its bound), on an instance that does not read and on counts it cannot keep, and
# alerts; no ledger is no flow; one alert per subject; the install check reads only a maestro
# Stop hook; a command line that does not parse exits 0.
mutate $mf '    let guard = Reader::new(&w.root, Options::default())?.lock()?;' '    if std::fs::symlink_metadata(&w.root).is_err() { return Err(FlowError::NoLedger { root: w.root.clone() }.into()); }
    let guard = Reader::new(&w.root, Options::default())?.lock()?;'
mutate $gt '    if code == "busy" { "refusals_busy" } else { code }' '    code'
mutate $gt '        let guard = Reader::new(root, Options { lock_wait: kstop::REFUSALS_WAIT })?.lock()?;' '        let guard = Reader::new(root, Options::default())?.lock()?;'

mutate $cli '    args.iter().any(|a| a == "--check-install" || a.starts_with("--check-install="))' '    args.iter().any(|a| a == "--check-install")'
mutate $cli '    args.iter().any(|a| a == "--check-install" || a.starts_with("--check-install="))' '    false'
mutate $cli '        Err(_) if hook && !check_install => return std::process::ExitCode::SUCCESS,' '        Err(_) if hook => return std::process::ExitCode::SUCCESS,'
mutate $cli '        Err(_) if hook && !check_install => return std::process::ExitCode::SUCCESS,' '        Err(_) if false => return std::process::ExitCode::SUCCESS,'
mutate $cli '    args.windows(2).any(|w| w[0] == "flow" && w[1] == "stop-gate") && !check_install' '    args.windows(2).any(|w| w[0] == "flow" && w[1] == "stop-gate")'
mutate $gt '            Harness::Claude => json!({ "decision": "block", "reason": reason }).to_string(),' '            Harness::Claude => json!({ "decision": "deny", "reason": reason }).to_string(),'
mutate $gt '            Harness::Codex => json!({ "decision": "block", "reason": reason }).to_string(),' '            Harness::Codex => json!({ "decision": "block", "reason": reason, "continue": true }).to_string(),'
mutate $gt '        if self.gate.cannot_block {' '        if false {'
mutate $gt '        if tally.refused.is_empty() {' '        if false {'
mutate $gt '        Some("Stop") => {}' '        Some(_) => {}'
mutate $gt '        if let Err(e) = payload(input) {' '        if let (true, Err(e)) = (false, payload(input)) {'
mutate $gt '    if input.len() > MAX_INPUT {' '    if false {'
mutate $gt '            if unread.is_some() {' '            if false {'
mutate $gt '            if let Err(e) = counts.save(&guard, &me) {' '            if let (true, Err(e)) = (false, counts.save(&guard, &me)) {'
mutate $gt '            Err(e) if e.code() == "no_ledger" => {' '            Err(_) if true => {'
mutate $gt '                self.alert(s, &key, UNCHECKED, &words, &Principal::Unverified);' ''
mutate $gt '        self.alert(&session, &key, LEFT_WORK, &words, &Principal::Unverified);' ''
mutate $gt '            Err(e) if e.message.contains("already has an ask") => {' '            Err(e) if false => {'
mutate $gt 'let maestro = words.next().is_some_and(|w| Path::new(w).file_name().is_some_and(|n| n == "maestro"));' 'let maestro = words.next().is_some();'
mutate $gt '    maestro && verb && flag && !words.iter().any(|w| *w == "--check-install" || w.starts_with("--check-install="))' '    maestro && verb && flag && !words.contains(&"--check-install")'
mutate $gt '    maestro && verb && flag && !words.iter().any(|w| *w == "--check-install" || w.starts_with("--check-install="))' '    maestro && verb && flag'
mutate $gt '            if hook.get("type").and_then(Value::as_str) == Some("command") && runs_gate(command, harness) {' '            if runs_gate(command, harness) {'
# Review round 1 (BRO-3636): a choice node's next step is choose, never complete; a record whose
# alert was not filed is alerted by the next stop that finds it; a record that failed is alerted.
mutate $stp '    if class == "choice" {' '    if false {'
mutate $gt '                    already.push((a.instance.clone(), seq));' ''
mutate $gt '        if made.is_empty() && already.is_empty() && failed.is_empty() {' '        if made.is_empty() && already.is_empty() {'
# Round 1, stratum B (BRO-3636): two stops of one session at once are both counted (the count
# lock spans load, tally and save; one held past its wait fails open); an instance that does not
# read is noted, alerted and named whatever else the gate decides; a live claim holds a node only
# over its current inputs.
mutate $stp '        let held = live.iter().find(|c| c.node == e.node && c.iteration == e.iteration && c.inputs == e.inputs);' '        let held = live.iter().find(|c| c.node == e.node && c.iteration == e.iteration);'
mutate $gt '            self.report_unread(&session, list);' ''
mutate $gt '            reason.push_str(&format!(" Maestro could not read {list}, so the gate could not check it for work."));' ''
mutate $gt '                let code = if e.code() == "busy" { "refusals_busy" } else { "refusals_unread" };' '                let code = "refusals_unread";'
# Round 1, stratum A (Gemini, BRO-3636): every alert carries a summary; the counts live under the
# ledger's own root, bound to its epoch, written only when there is something to write (the lock
# that spans load and save is the ledger's write lock, which `Refusals::load` takes as its
# argument, so removing it does not build); a retired instance has no work and is not open; a
# record checks the clock, names at most MAX_NAMED instances and is deduplicated only against the
# same session's record; a counts file past its bound is refused; a moved or archived ledger is
# not "no ledger"; an alert's id does not depend on the order of its records; a settings file past
# its bound is not read.
lay=$fl/layout.rs
mutate $gt '        "summary": SUMMARY,' ''
mutate $lay 'pub(crate) const STOP_GATE: &str = "stop-gate";' 'pub(crate) const STOP_GATE: &str = "../flows.stop-gate";'
mutate $stp '    Ok(if parsed.epoch == epoch { parsed.counts } else { BTreeMap::new() })' '    Ok(parsed.counts)'
mutate $stp '        if self.was_empty && self.counts.is_empty() {' '        if false {'
mutate $stp '    let retired = owners.retired.is_some();' '    let retired = false;'
mutate $stp '            if !owners.owner.as_ref().is_some_and(|o| same_owner(o, &me)) || owners.retired.is_some() {' '            if !owners.owner.as_ref().is_some_and(|o| same_owner(o, &me)) {'
mutate $stp '    wall(&log)?;' ''
mutate $stp '    let Some(bytes) = read_beside(root, STOP_GATE, name, MAX_REFUSALS_FILE, "refusal-count file")? else {' '    let Some(bytes) = read_beside(root, STOP_GATE, name, u64::MAX, "refusal-count file")? else {'
mutate $stp '        open_instances: open_instances.iter().take(MAX_NAMED).cloned().collect(),' '        open_instances: open_instances.to_vec(),'
mutate $stp '        if prior.is_some_and(|p| p.session == *session.session() && p.reason == reason) {' '        if prior.is_some_and(|p| p.reason == reason) {'
mutate $gt '    sorted.sort();' ''
mutate $gt '        Ok(bytes) if bytes.len() <= MAX_INPUT => bytes,' '        Ok(bytes) => bytes,'
# CodeRabbit at d57da10 (BRO-3636): the root is synced after `stop-gate/` is made in it, so the
# new folder's entry is durable (a crash cannot be tested; `at::seams::SYNCED`, a unit-test record
# of every directory synced, observes the sync); and a stop with no readable work clears the
# counts even beside an unread instance (the mutant is the bug: the clear skipped then).
mutate $fl/ledger.rs '        root.sync();' ''
mutate $gt '            if counted {' '            if counted && unread.is_none() {'
mutate $cli '        Err(e) if gate => {' '        Err(e) if false => {'
# The live runner must reject each invalid acceptance verdict.
mutate $gt '    let parsed = shlex::split(head);' '    let parsed = Some(head.split_whitespace().map(str::to_string).collect::<Vec<_>>());'
mutate $gt '    let Some(parsed) = parsed else { return false };' '    let parsed = parsed.unwrap_or_else(|| head.split_whitespace().map(str::to_string).collect());'
mutate $gt '            let is_pipe = bytes[i] == b'\''|'\'';' '            let is_pipe = false;'
mutate $gt '            let is_amp = bytes[i] == b'\''&'\'';' '            let is_amp = false;'
mutate $gt '            let is_semi = bytes[i] == b'\'';'\'';' '            let is_semi = false;'
mutate $gt '            let is_redir = matches!(bytes[i], b'\''<'\'' | b'\''>'\'');' '            let is_redir = false;'
mutate $gt '            let is_sub = bytes[i] == b'\''$'\'' && dollar_var_len(&bytes[i..]).is_none();' '            let is_sub = false;'
mutate $gt '            let is_paren = matches!(bytes[i], b'\''('\'' | b'\'')'\'');' '            let is_paren = false;'
mutate $gt '            let is_nl = matches!(bytes[i], b'\''\n'\'' | b'\''\r'\'');' '            let is_nl = false;'
mutate $gt '            let is_tick = bytes[i] == b'\''`'\'';' '            let is_tick = false;'
mutate $gt '        .skip_while(|(i, w)| *i < unquoted_prefix && (*w == "env" || is_env_assignment(w)))' '        .skip_while(|(_, w)| *w == "env" || is_env_assignment(w))'
mutate $gt '    let head_ok = chars.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'\''_'\'');' '    let head_ok = chars.next().is_some();'
mutate $gt '    let tail_ok = chars.all(|b| b.is_ascii_alphanumeric() || b == b'\''_'\'');' '    let tail_ok = true;'
mutate scripts/conformance/phase1.py '    if any(path.iterdir()):' '    if False:'
mutate scripts/conformance/phase1.py "    return f'{shlex.quote(str(maestro))} flow stop-gate --harness {harness} | tee -a {shlex.quote(str(hook))}'" "    return f'{maestro} flow stop-gate --harness {harness} | tee -a {shlex.quote(str(hook))}'"
mutate scripts/conformance/phase1.py "        return {**server,'tools':{'exclude':['run_shell_command']}}" "        return {**server,'tools':{'exclude':[]}}"
mutate scripts/conformance/phase1.py "        if harness=='gemini' and item.get('type')=='tool_use' and item.get('tool_name')=='run_shell_command':" '        if False:'
mutate scripts/conformance/phase1.py "        if harness=='agy' and item.get('event')=='step_update' and not agy_step_allowed(item.get('step_update')):" '        if False:'
mutate scripts/conformance/phase1.py "'tool','user_input','agent_response','checkpoint'," "'tool','user_input','checkpoint',"
mutate scripts/conformance/phase1.py "        if seq is not None and type(seq) is not int:" '        if False:'
mutate scripts/conformance/phase1.py "        if verb=='maestro_flow_claim' and args.get('node_id')!=body.get('node'):" '        if False:'
mutate scripts/conformance/phase1.py "    if not claim or not complete or claim[0]!='Claimed' or complete[0]!='Completed' or claim[1:3]!=complete[1:3] or not isinstance(claim[3],int) or not isinstance(complete[3],int) or claim[3]>=complete[3]:" '    if False:'
mutate scripts/conformance/phase1.py "    if not result.get('ok') or result.get('equal') is not True:" '    if False:'
mutate scripts/conformance/phase1.py "    if any(e.get('kind') == 'Completed' and e.get('body', {}).get('node') == 'check' for e in events):" '    if False:'
mutate scripts/conformance/phase1.py '               for _, node in found if node is not None):' '               for _, node in found if node is not None) and False:'
mutate scripts/conformance/phase1.py "    if not any(d.get('decision')=='block' and instance in d.get('reason','') for d in decisions):" "    if not any(d.get('decision')=='block' for d in decisions):"
mutate scripts/conformance/phase1.py "            if needle in (proc/'environ').read_bytes().split(b'\\0'):" '            if False:'
mutate scripts/conformance/phase1.py "    if not {'maestro_flow_claim', 'maestro_flow_complete'}.issubset(set(calls)):" '    if False:'
mutate scripts/conformance/phase1.py "    if harness in ('claude', 'codex') and not available:" '    if False:'
mutate scripts/conformance/phase1.py '    if not valid:' '    if False:'
mutate scripts/conformance/phase1.py '            env.pop(key,None)' '            pass'
mutate scripts/conformance/phase1.py "            if entry.name=='maestro' or not entry.is_file() or not os.access(entry,os.X_OK): continue" "            if not entry.is_file() or not os.access(entry,os.X_OK): continue"
mutate scripts/conformance/phase1.py "    if item.get('type')!='command_execution' or item.get('status')!='completed' or item.get('exit_code')!=0:" "    if item.get('type')!='command_execution' or item.get('status')!='completed':"
mutate scripts/conformance/phase1.py "    if not words or Path(words[0]).name not in ('cat','sed','head','rg'): return False" '    if not words: return False'
mutate scripts/conformance/phase1.py "    return isinstance(output,str) and any(len(line.strip())>=24 and line in output for line in skill.read_text().splitlines())" '    return True'
mutate scripts/conformance/phase1.py '    if not codex_skill_read(item,repo,skill): return None' '    if False: return None'
mutate scripts/conformance/phase1.py "        raise Failure('capability harness has Direct credentials or maestro on PATH')" '        pass'
mutate scripts/conformance/phase1.py "        if harness=='gemini' and item.get('type')=='tool_use':" '        if False:'
mutate scripts/conformance/phase1.py "        elif harness=='agy' and item.get('event')=='step_update':" '        elif False:'
mutate scripts/conformance/phase1.py "        return isinstance(args,dict) and (args.get('instance')==instance if verb=='maestro_flow_claim'" "        return isinstance(args,dict) and (True if verb=='maestro_flow_claim'"
# Attributed session identity (BRO-3846, docs/specs/2026-11-17-auth-a-session-attestations.md):
# T3 ids and the registry root, resolution through the active provider row, the precedence, the
# bridge-secret exception, the credential-first caller check and its contradiction check, canonical
# sessions, and the Stop gate's binding and StopUnverified.
hat=crates/hosts/src/attribution.rs
mutate $ht '    if bytes.is_empty() || bytes.len() > MAX_T3_ID {' '    if bytes.is_empty() {'
mutate $ht '    !id.contains("..")
        && bytes[1..]' '    true
        && bytes[1..]'
mutate $ht " | b'.' | b'%'))" " | b'.'))"
mutate $ht "        && bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b':' | b'.' | b'%'))" "        && bytes[1..].iter().all(|b| *b != b'.' || true)"
mutate $ht '                [one] => one.clone(),' '                [one, ..] => one.clone(),'
mutate $ht '.any(|p| p.provider_thread_id == active && p.native_id.as_deref() == Some(native_id));' '.any(|p| p.native_id.as_deref() == Some(native_id));'
mutate $ht '"ON p.provider_thread_id = t.active_provider_thread_id AND p.thread_id = t.thread_id "' '"ON p.thread_id = t.thread_id "'
mutate $ht '"ON p.provider_thread_id = t.active_provider_thread_id AND p.thread_id = t.thread_id "' '"ON p.provider_thread_id = t.active_provider_thread_id "'
mutate $ht '            Some(t) if t.archived_at.is_some() => {' '            Some(t) if false => {'
mutate $ht '            Some(t) if t.deleted_at.is_some() => {' '            Some(t) if false => {'
mutate $ht '        if thread.archived_at.is_some() || thread.deleted_at.is_some() {' '        if false {'
mutate $hlb '        if let Some(p) = t3code_home.filter(|s| !s.is_empty()) {' '        if let Some(p) = t3code_home.filter(|_| false) {'
mutate $hlb '            Read::Present(_) | Read::Unreadable(_) => Some((t3, true)),' '            Read::Present(_) | Read::Unreadable(_) | Read::Absent => Some((t3, true)),'
mutate $hlb '            std::env::var("T3CODE_HOME").ok().as_deref(),' '            std::env::var("T3CODE_HOME_UNSET").ok().as_deref(),'
mutate $hlb '        self.has_surface(surface) && !(surface == &Surface::T3 && self.t3_found)' '        self.has_surface(surface)'
mutate $hlb '            .with_identity_mode(IdentityMode::parse(std::env::var("MAESTRO_IDENTITY").ok().as_deref()))' '            .with_identity_mode(IdentityMode::Attributed)'
mutate $hlb '            .with_thread_vars(ThreadVars::from_env());' '            .with_thread_vars(ThreadVars::default());'
mutate $hat '            _ => Self::Strict,' '            _ => Self::Attributed,'
mutate $hat '                .filter(|(_, v)| !v.is_empty())' '                .filter(|_| true)'
mutate $hlb '                    None => VarOutcome::Unreadable("no T3 registry is found on this host".to_string()),' '                    None => VarOutcome::Unresolved("no T3 registry is found on this host".to_string()),'
mutate $hat 'each.iter().find(|(_, o)| matches!(o, VarOutcome::Unreadable(_))) {' 'each.iter().find(|_| false) {'
mutate $hat 'each.iter().find(|(_, o)| matches!(o, VarOutcome::Unresolved(_) | VarOutcome::Unnamed(_)))' 'each.iter().find(|_| false)'
mutate $hat '    if let Some((other, other_id, _)) = threads.iter().find(|(_, t, _)| t != id) {' '    if let Some((other, other_id, _)) = threads.iter().find(|_| false) {'
mutate $hat '    while next != 0 && ancestors.len() < MAX_ANCESTORS {' '    while next != 0 {'
mutate $hlb '            && claim.peer.is_none()
            && !attributed
' '            && claim.peer.is_none()
'
mutate $hlb '        let attributed = claim.surface == Surface::T3 && claim.attribution.is_some();' '        let attributed = claim.attribution.is_some();'
mutate $hlb '                        if claim.session_id.as_deref() != Some(a.thread.as_str()) {' '                        if false {'
mutate $mcp '    if !write || hosts.identity_mode() == IdentityMode::Strict {' '    if !write {'
mutate $mcp '    if !write || hosts.identity_mode() == IdentityMode::Strict {' '    if hosts.identity_mode() == IdentityMode::Strict {'
mutate $mcp '    let has_vars = ambient == Ambient::Caller && !hosts.thread_vars().is_empty();' '    let has_vars = !hosts.thread_vars().is_empty();'
mutate $mcp '            if let Some(named) = session.as_ref().filter(|s| s.surface != Surface::T3) {' '            if let Some(named) = session.as_ref().filter(|_| false) {'
mutate $mcp '                Attributed::Absent => {}
                Attributed::Refused(r) => return Err(refused(r)),' '                Attributed::Absent => {}
                Attributed::Refused(_) => {}'
mutate $mcp '                    check_named(named, &a, &environment)?;
                    attribution = Some(a);' '                    attribution = Some(a);'
mutate $mcp '    if let Some(named) = session {
        check_named(named, &a, &environment)?;
    }' ''
mutate $mcp '        if named.canonical(thread.environment.as_deref()) != thread {' '        if named.id != thread.id {'
mutate $mcp '    if !has_vars {' '    if false {'
mutate $mcp '        && (session.surface != maestro_core::session::Surface::Direct || arg_token.is_none())
        && !attributed' '        && (session.surface != maestro_core::session::Surface::Direct || arg_token.is_none())'
mutate $mcp '&& !has_claim_meta && !attributed {' '&& !has_claim_meta {'
mutate $mcp '        attribution,
    };' '        attribution: None,
    };'
mutate $mf '                Some(r) if r.is_attribution() => r.code(),' '                Some(r) if false => r.code(),'
mutate $session '            None | Some("local") | Some("-") => SessionRef {' '            None | Some("-") => SessionRef {'
mutate $session '    #[serde(skip)]
    pub attribution: Option<Attribution>,' '    pub attribution: Option<Attribution>,'
mutate $gt '        if self.hosts.identity_mode() == IdentityMode::Strict {' '        if false {'
mutate $gt '            Harness::Claude => None,' '            Harness::Claude => payload(input).ok().and_then(|p| p.harness_session),'
mutate $gt '        self.alert(&session, &key, UNCHECKED, &words, &Principal::Unverified);' '        self.alert(&session, &key, UNCHECKED, &words, &Principal::Agent { session: session.clone() });'
mutate $gt 'kstop::record_unverified(&mut ledger, &id, &event)' 'Err(KernelError::Encode("skipped".into()))'
mutate $gt '            words.push_str(&format!(" StopUnverified could not be recorded on: {}.", failed.join(", ")));' ''
mutate $stp '            if !wanted.contains(&owner.session.canonical(host)) {' '            if false {'
mutate $stp '            Ok(!status.terminal)' '            Ok(true)'
mutate $stp 'owners.owner.as_ref().filter(|_| owners.retired.is_none()) else' 'owners.owner.as_ref() else'
mutate $stp '    if adoption::owners(&log, &started)?.retired.is_some() {' '    if false {'
mutate $stp '        if prior.is_some_and(|p| p.reason == event.reason && p.candidates == event.candidates) {' '        if false {'
# Joint review (BRO-3846, Codex at 15b53d8): a native id's uniqueness needs every active provider
# row read; attribution needs no folder; the Stop gate binds a named session through the hook's
# identity, and every attribution or registry failure there is a binding that is unavailable.
mutate $ht '        if missing:
' '        if False:
'
mutate $ht '            if r["provider_thread_id"] is None:' '            if False:'
mutate $ht '                if !raw.provider_threads.iter().any(|p| p.provider_thread_id == active) {' '                if false {'
mutate $ht '            if mode not in ("attr", "list"):' '            if mode not in ("list",):'
mutate $ht '            if cwd or mode == "attr":' '            if cwd:'
mutate $ht '    if mode == "attr" and not (' '    if False and not ('
mutate $ht '.arg(if attributed { "attr" } else { "get" })' '.arg("get")'
mutate $ht '            .lookup_attributed(&thread_id)' '            .lookup(&thread_id)'
mutate $ht '        let Some(thread) = self.lookup_attributed(thread_id)? else {' '        let Some(thread) = self.lookup(thread_id)? else {'
mutate $gt '            if session.surface == Surface::T3 && !self.hook_vars(input).is_empty() {' '            if false {'
mutate $gt '.filter(|_| self.hosts.has_surface(&Surface::T3));' ';'
mutate $gt '            && n.canonical(thread.environment.as_deref()) != thread' '            && false'
mutate $gt '            Some(r) if r.is_attribution() || (registry && session.surface == Surface::T3) => {' '            Some(r) if r.is_attribution() => {'
mutate $gt '            Some(r) if r.is_attribution() || (registry && session.surface == Surface::T3) => {' '            Some(r) if registry && session.surface == Surface::T3 => {'
mutate $gt '                    Err(r) => return self.unbound(&candidates, &r),' '                    Err(r) => return self.fail_open(Some(&thread), "caller_refused", &r.message),'
mutate $gt '            self.add_candidate(&mut candidates, n);' ''
mutate $gt '                self.add_candidate(&mut all, session);' ''
# Gemini's joint review (BRO-3846): every Stop-gate alert path files as an unverified caller,
# never through a caller check, so an alert whose session's claim does not verify still lands.
mutate $gt '                self.alert(s, &key, UNCHECKED, &words, &Principal::Unverified);' '                self.alert(s, &key, UNCHECKED, &words, &Principal::Agent { session: s.clone() });'
mutate $gt '        self.alert(session, &key, UNCHECKED, &words, &Principal::Unverified);' '        self.alert(session, &key, UNCHECKED, &words, &Principal::Agent { session: session.clone() });'
mutate $gt '        self.alert(&session, &key, LEFT_WORK, &words, &Principal::Unverified);' '        self.alert(&session, &key, LEFT_WORK, &words, &Principal::Agent { session: session.clone() });'
mutate $gt '        let filed = crate::file_ask_as(&store, session.clone(), caller, &self.gate.alert_ledger, &ask);' '        let filed = crate::verified_caller(self.hosts, Some(session), self.claim, self.ambient, Check::Request).and_then(|_| crate::file_ask_as(&store, session.clone(), caller, &self.gate.alert_ledger, &ask));'
# Joint round 2 (BRO-3846, Gemini at fc6dcfa): credential first at the gate even when the credential
# does not parse; a named Paseo or Direct session inside a T3 thread is unbound with that thread a
# candidate; attribution never reads a corrupt payload as {}; native resolution reads live threads
# only and skips unassigned ids; a fail-open alert is keyed by the workspace.
mutate $mcp '    Presented::read(args, ambient).map(|p| p.credentialed())' '    Ok(Presented::read(args, ambient).is_ok_and(|p| p.credentialed()))'
mutate $gt '        let me = match crate::presented_credential(self.claim, self.ambient) {' '        let me = match crate::presented_credential(self.claim, self.ambient).or(Ok::<bool, rmcp::ErrorData>(false)) {'
mutate $gt '            if session.surface != Surface::T3 && self.hosts.has_surface(&Surface::T3) {' '            if false {'
mutate $gt '                if let Some(first) = threads.first() {' '                if let Some(first) = threads.first().filter(|_| false) {'
mutate $gt '                    return self.unbound(&threads, &IdentityRefusal::new(RefusalReason::ThreadMismatch, why));' '                    return self.unbound(&[], &IdentityRefusal::new(RefusalReason::ThreadMismatch, why));'
mutate $gt 'each.iter().find(|(_, o)| matches!(o, VarOutcome::Unreadable(_)))' 'each.iter().find(|_| false)'
mutate $ht ' AND t.archived_at IS NULL AND t.deleted_at IS NULL"' ' AND t.deleted_at IS NULL"'
mutate $ht ' AND t.archived_at IS NULL AND t.deleted_at IS NULL"' ' AND t.archived_at IS NULL"'
mutate $ht '                if raw.archived_at.is_some() || raw.deleted_at.is_some() {
                    continue;' '                if false {
                    continue;'
mutate $ht '            if ref.get("nativeId") is None:
                continue' '            if False:
                continue'
mutate $ht '            if not isinstance(ref.get("nativeId"), str):' '            if False:'
mutate $ht '            if not isinstance(ref, dict):
                unreadable(' '            if False:
                unreadable('
mutate $gt '                let key = format!("fail_open\n{workspace}\n{code}\n{}", day.get(..10).unwrap_or_default());' '                let key = format!("fail_open\n{workspace}\n{code}\n{}\n{s}", day.get(..10).unwrap_or_default());'
# Joint round 3 (BRO-3846, Codex at 25e3007): an empty, blank or NULL payload is no payload, never {}.
# Joint round 3 (BRO-3846, Gemini at 25e3007): a thread archived or deleted in its payload only is
# no live thread to the native scan, whose own payload must read to tell.
mutate $ht '            if thread_payload.get("archivedAt") or thread_payload.get("deletedAt"):' '            if False:'
mutate $ht '            if thread_payload.get("archivedAt") or thread_payload.get("deletedAt"):' '            if thread_payload.get("archivedAt"):'
mutate $ht '    #[serde(default, alias = "archivedAt")]' '    #[serde(default)]'
# Joint round 4 (BRO-3846, Codex at c897e60): one payload parser for every mode, the credentialed
# one included, and one snapshot helper: an unreadable payload or row is registry_unavailable.
mutate $ht $'    if raw is None or not str(raw).strip():\n        raise PayloadError' $'    if False:\n        raise PayloadError'
mutate $ht $'    except Exception:\n        raise PayloadError(f"{what} does not parse")' $'    except Exception:\n        return {}'
mutate $ht $'    if not isinstance(payload, dict):\n        raise PayloadError' $'    if False:\n        raise PayloadError'
mutate $ht $'except PayloadError as exc:\n    # A payload that does not read' $'except ZeroDivisionError as exc:\n    # A payload that does not read'
mutate $ht '                    Some(_) => return Err(unavailable(format!("row {id} has a cwd that is not a string"))),' '                    Some(_) => {}'
mutate $ht '                    return Err(unavailable("has a row that is not an object".to_string()));' '                    return serde_json::from_value(serde_json::json!({ "id": "", "cwd": "" })).map_err(|e| unavailable(e.to_string()));'
mutate $ht '.filter(|raw| attributed || !raw.cwd.is_empty())' '.filter(|_| true)'
# Joint round 5 (BRO-3846, Codex at 5ced368): the permission-prompt listing fails open with a
# signal: an unreadable thread keeps its prompts, a bad snapshot row hides no other, and every
# view says what did not read.
mutate $ht $'                except PayloadError as exc:\n                    built = {' $'                except PayloadError as exc:\n                    continue\n                    built = {'
mutate $ht '                        "runtime_requests": runtime_requests_of(row["thread_id"]),' '                        "runtime_requests": [],'
mutate $ht '                        "unreadable": str(exc),' '                        "unreadable": None,'
mutate $ht '            if mode not in ("attr", "list"):' '            if mode not in ("attr",):'
mutate $ht '                    report.unreadable.push((format!("t3 thread {}", raw.id), why));' ''
mutate $ht '                    Err(e) => report.unreadable.push((at.clone(), e.message)),' '                    Err(_) => {}'
mutate $ht '            let rows = match Self::snapshot_each(&json_file) {' '            let rows = match Self::snapshot_rows(&json_file).map(|r| r.into_iter().map(Ok::<RawT3Thread, IdentityRefusal>).collect::<Vec<_>>()) {'
mutate $ht '                    report.unreadable.push((at, e.message));' ''
mutate $ht '                report.unreadable.push((at, format!("the T3 SQLite database is unreadable: {why}")));' ''
mutate $hlb '            unreadable(Surface::T3, listed.unreadable);' ''
mutate $mcp '            snap.needs.errors.extend(live.errors());' ''
mutate $mcp '                    section.errors.extend(live.errors());' ''
mutate $mcp '        packet.needs_complete = false;' ''
mutate $mcp '            packet.degraded.push(format!("{} permission prompts ({n} unread)", surface.as_str()));' ''
# Joint round 6 (BRO-3846, Codex at 2ca2c86): live_permission_report is the one boundary where a
# configured registry's every read failure (missing, inaccessible, disconnected, a bad entry)
# becomes an unread source, on every surface; nothing configured is complete.
mutate $ht '            report.unreadable.push((at, "the T3 registry is disconnected".to_string()));' ''
mutate $ht $'                let why = format!("no T3 registry database or snapshot is readable at {}", self.root.display());\n                report.unreadable.push((at, why));' $'                let why = format!("no T3 registry database or snapshot is readable at {}", self.root.display());\n                let _ = (at, why);'
mutate $hp '            unread.push((at(&self.dir), "the Paseo registry is disconnected".to_string()));' ''
mutate $hp '                unread.push((at(&self.dir), format!("the agents folder does not read: {why}")));' ''
mutate $hp '                    unread.push((at(&folder), format!("the agent folder does not read: {why}")));' ''
mutate $hp '                    Read::Present(Err(why)) | Read::Unreadable(why) => unread.push((at(&path), why)),' '                    Read::Present(Err(_)) | Read::Unreadable(_) => {}'
mutate $hlb '                    unread.push((format!("direct registry {}", path.display()), why));' '                    let _ = why;'
mutate $hlb '            unreadable(Surface::Paseo, failed);' ''
mutate $hlb '            unreadable(Surface::Direct, failed);' ''
# Joint round 7 (BRO-3846, Codex at 875c1af): one read rule (crate::read) for every registry probe
# and enumeration: NotFound is absent, any other error unreadable, never absence. Discovery that
# cannot read reaches the boundary as unread; identity on it fails closed.
hrd=crates/hosts/src/read.rs
mutate $hrd '            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Read::Absent,' '            Err(_) => Read::Absent,'
mutate $hrd '            Err(e) => Read::Unreadable(format!("an entry of {} does not read: {e}", dir.display())),' '            Err(_) => Read::Absent,'
mutate $hlb '            Read::Present(_) | Read::Unreadable(_) => Some((t3, true)),' $'            Read::Present(_) => Some((t3, true)),\n            Read::Unreadable(_) => None,'
mutate $ht '                Read::Unreadable(why) => return Read::Unreadable(why),' '                Read::Unreadable(_) => {}'
mutate $hp $'            Read::Absent => return Ok(None),\n            Read::Unreadable(why) => return Err(unread(why)),' $'            Read::Absent | Read::Unreadable(_) => return Ok(None),'
mutate $hp '                    unread.push((at(&self.dir), why));' ''
mutate $hlb '            Read::Unreadable(why) => Err(why),' '            Read::Unreadable(_) => Ok(Vec::new()),'
# Gemini's joint round 7 (BRO-3846, at 875c1af): the ~/.t3 fallback is a registry only when one is
# located under it; a Direct registry file that does not parse is unread.
mutate $hlb '        match T3Registry::new(&t3).locate() {' '        match read::is_dir(&t3).map(|_| ()) {'
mutate $hlb '                .map_err(|e| format!("the registry file does not parse: {e}")),' '                .or_else(|_| Ok::<Vec<DirectSession>, serde_json::Error>(Vec::new())).map_err(|e| format!("the registry file does not parse: {e}")),'
# Round 9, BRO-3863 folded in: a pending permission record that does not decode is an unread item of
# the owner's listing, tagged with its surface and session, never dropped; identity is unaffected.
mutate $hp $'            pending_permissions,\n            unread_permissions,\n        })' $'            pending_permissions,\n            unread_permissions: Vec::new(),\n        })'
mutate $hp '                            unread.push((at(&path), why.clone()));' ''
mutate $ht $'            pending_permissions,\n            unread_permissions,\n            pending_questions,\n        }' $'            pending_permissions,\n            unread_permissions: Vec::new(),\n            pending_questions,\n        }'
mutate $ht '            self.unreadable.push((format!("t3 thread {}", thread.id), why.clone()));' ''
# Round 11 (the owner's decision after round 10): one permission rule, in Rust, for every surface;
# the reader emits each pending runtime request raw. Keys by presence and type: the first present
# of toolName and name governs and must be a non-blank string; neither is a prompt named by its kind.
mutate $ht $'                    requests.append({"id": req["runtime_request_id"], "kind": req["kind"], "payload_json": req["payload_json"]})' $'                    requests.append({"id": req["runtime_request_id"], "kind": None, "payload_json": req["payload_json"]})'
mutate $ht $'            "runtime_requests": runtime_requests_of(row["thread_id"]),\n            "pending_questions": pending_questions_of(row["thread_id"]),\n        }' $'            "runtime_requests": [],\n            "pending_questions": pending_questions_of(row["thread_id"]),\n        }'
mutate $ht '        pending_permissions.extend(requested);' ''
mutate $ht '        unread_permissions.extend(unread_requests);' ''
mutate $hp '    let name = if let Some(v) = record.get("toolName") {' '    let name = if let Some(v) = record.get("toolName").filter(|_| false) {'
mutate $hp '    } else if let Some(v) = record.get("name") {' '    } else if let Some(v) = record.get("name").filter(|_| false) {'
mutate $hp '            Some(k) => k.to_string(),' '            Some(_) => return Err("names no tool".to_string()),'
mutate $hp '            None => return Err("names no tool".to_string()),' '            None => String::new(),'
mutate $hp '    match value.as_str().filter(|s| !s.trim().is_empty()) {' '    match value.as_str() {'
mutate $hp $'        None => Err(format!("has a tool name that is not a non-blank string (`{key}`)")),' '        None => Ok(String::new()),'
mutate $hp '        title: text("title"),' '        title: None,'
mutate $hp '            unread.push(format!("permission record {i} is not an object"));' ''
# BRO-3936: a waiting AskUserQuestion card in a T3 thread is a need on the owner (an ask whose
# source is the session), listed beside its permission prompts; an answered card is not; a card
# that does not read is still listed, titled so, and named unread; a request with no id is unread.
mutate $ht $'            "runtime_requests": runtime_requests_of(row["thread_id"]),\n            "pending_questions": pending_questions_of(row["thread_id"]),\n        }' $'            "runtime_requests": runtime_requests_of(row["thread_id"]),\n            "pending_questions": [],\n        }'
mutate $ht $'            "WHERE thread_id = ? AND status = \'pending\' AND kind = \'user_input\' ORDER BY created_at ASC",' $'            "WHERE thread_id = ? AND kind = \'user_input\' ORDER BY created_at ASC",'
mutate $ht '        unread_permissions.extend(unread_questions);' ''
mutate $ht $'            Err(why) => {\n                unread.push(format!("{at} {why}"));\n                ("Question waiting (its card did not read)".to_string(), None)\n            }' $'            Err(_) => continue,'
mutate $ht '            unread.push(format!("question request {i} of thread {thread} has no id"));' ''
mutate $ht '        let mut cut: String = q.chars().take(QUESTION_DETAIL_CHARS).collect();' '        let mut cut: String = q.to_string();'
mutate $ht '            unread.push(format!("question request {i} of thread {thread} is not an object"));' ''
mutate $ht $'                        "pending_questions": pending_questions_of(row["thread_id"]),\n                        "unreadable": str(exc),' $'                        "pending_questions": [],\n                        "unreadable": str(exc),'
mutate $hlb '        report.needs.extend(questions);' '        drop(questions);'
mutate $session '            source: crate::need::NeedSource::Questions,' '            source: crate::need::NeedSource::Approvals,'
mutate $session '            since: self.asked_at.clone().or(since),' '            since,'
# P20 narrowed round 2 (Codex), hoisted: one field rule reads every request and card-question
# field; a field that does not read is named unread and the need stays; only a missing id drops.
mutate $ht '        Some(Value::String(s)) if s.trim().is_empty() => Field::Missing,' ''
mutate $ht '        Some(_) => Field::NotText,' '        Some(_) => Field::Missing,'
mutate $ht '            unread.push(format!("question {n} has no {key}"));' ''
mutate $ht '            unread.push(format!("question {n} has a {key} that is not text"));' ''
mutate $ht '        return Question { header: None, text: None, unread: vec![format!("question {n} is not an object")] };' '        return Question { header: None, text: None, unread: vec![] };'
mutate $ht '                    if !missing.is_empty() {' '                    if false {'
mutate $ht '                if qs.iter().any(|q| q.text.is_some()) {' '                if true {'
mutate $ht '            Field::NotText => Err("has a card that is not text"),' '            Field::NotText => continue,'
mutate $ht '                unread.push(format!("{at} has a created_at that is not text"));' ''
mutate $hp '            Err(why) => unread.push(format!("permission record {i} {why}")),' '            Err(_) => {}'
mutate $hp '        let payload = match req.payload_json.as_deref().filter(|s| !s.trim().is_empty()) {' '        let payload = match req.payload_json.as_deref() {'
mutate $hp '            None => Err("is empty"),' '            None => Ok(serde_json::Map::new()),'
mutate $hp '                Err(_) => Err("does not parse"),' '                Err(_) => Ok(serde_json::Map::new()),'
mutate $hp '                Ok(_) => Err("is not an object"),' '                Ok(_) => Ok(serde_json::Map::new()),'
mutate $hp '                if let Some(id) = req.id.as_deref().filter(|s| !s.trim().is_empty()) {' '                if let Some(id) = req.id.as_deref() {'
mutate $hp '                    p.id = Some(id.to_string());' ''
mutate $hp '            Err(why) => unread.push(format!("{what} {why}")),' '            Err(_) => {}'
# BRO-3828: different_from is enforced against a performer the registry attests as the owner's
# child. Compile: only declared params and needed work nodes; IR 9 only for a parsed route.
mutate crates/flow/src/kernel/compile.rs '    let Some(rest) = provider.trim().strip_prefix("different_from(") else { return Ok(Vec::new()) };' '    let Some(rest) = provider.trim().strip_prefix("never(") else { return Ok(Vec::new()) };'
mutate $fk/ir.rs '    } else if ir.nodes.values().any(|n| n.class.launch().is_some_and(|l| !l.different_from.is_empty())) {' '    } else if false {'
mutate $fk/ir.rs $'                if !n.needs.contains(&Need::Node { node: m.clone() }) {\n                    return Err(CompileError::invalid(format!("node {id} differs from {m} without needing it")));' $'                if false {\n                    return Err(CompileError::invalid(format!("node {id} differs from {m} without needing it")));'
# The route: a param names an allowed provider, a node its receipt's performer's; the performer's
# provider is attested and differs from each; a claim checks it, and so does a completion.
mutate $fk/write.rs '        "claude-code" => Some("claude"),' '        "claude-code" => Some("claude-code"),'
mutate $fk/write.rs '        "grok" => Some("grok"),' ''
mutate $fk/replay.rs '        if !value.is_some_and(|v| super::write::PROVIDERS.contains(&v)) {' '        if false {'
mutate $fk/write.rs '                    excluded.push((m.clone(), v.to_string()));' ''
mutate $fk/write.rs $'        return Err(format!("the performer\'s harness {} has no attested provider", who.harness));' '        return Ok(());'
mutate $fk/write.rs '    if let Some((from, _)) = excluded.iter().find(|(_, p)| p == mine) {' '    if let Some((from, _)) = excluded.iter().find(|_| false) {'
mutate $fk/write.rs '    if let Err(detail) = route(&log, &started, node, who.as_ref()) {' '    if let Err(detail) = Ok::<(), String>(()) {'
mutate $fk/write.rs $'    check_verb(&held, false)?;\n    if let Err(detail) = route(&held.log, &held.started, &held.rec.node, Some(&held.who)) {' $'    check_verb(&held, false)?;\n    if let Err(detail) = Ok::<(), String>(()) {'
mutate $fk/write.rs '            held.who = who.clone();' ''
# At IR 9 the verify's envelope and the guards' document carry the performer, and below it never.
mutate $fk/write.rs '        if ir.ir_version >= 9 {' '        if ir.ir_version >= 10 {'
mutate $fk/write.rs '        if ir.ir_version >= 9 {' '        if ir.ir_version >= 1 {'
mutate $fk/replay.rs '        if started.ir.ir_version >= 9 {' '        if started.ir.ir_version >= 10 {'
mutate $fk/replay.rs '        if started.ir.ir_version >= 9 {' '        if started.ir.ir_version >= 1 {'
# P20 round 1: a routed node's receipt binds its performer, so a re-run by another provider with the
# same outputs changes its consumers' inputs; a T3 child attests only the one provider it ran; a
# routed node's driver skill says how to name its performer.
mutate $fk/replay.rs '                } else if ir.ir_version >= 9' '                } else if ir.ir_version >= 10'
mutate crates/flow/src/kernel/events.rs '    digest(&serde_json::json!({ "outputs": outputs, "value": value, "performer": performer }))' '    digest(&serde_json::json!({ "outputs": outputs, "value": value, "performer": performer["harness"] }))'
mutate $ht '        if !rows.iter().all(|p| p == first) {' '        if false {'
mutate $ht '        if provider_column:' '        if False:'
mutate $ht '        let first = rows.first().filter(|p| !p.is_empty())?;' '        let first = rows.first()?;'
mutate $ht '            Some(_) => self.performed_harness(),' '            Some(_) => self.harness(),'
mutate $ht '            (Some(child), Some(here)) => child != here,' '            (Some(child), Some(here)) => false,'
mutate $ht '            (Some(_), None) => true,' '            (Some(_), None) => false,'
mutate $ht $'            providers = [p["provider"] if isinstance(p["provider"], str) else "" for p in rows]' $'            providers = [p["provider"] for p in rows]'
mutate crates/flow/src/driver.rs '    if let Some(refs) = node.class.launch().map(|l| &l.different_from).filter(|r| !r.is_empty()) {' '    if let Some(refs) = None::<&Vec<RouteRef>> {'
# The registry attests a performer only as the owner's child, on this host, not closed.
mutate $ht '        if !linked_to_owner {' '        if false {'
mutate $ht '        if thread.liveness() == SessionLiveness::Closed {' '        if false {'
mutate $hlb '        if !linked_to_owner {' '        if false {'
mutate $hlb '        if performer.canonical(host) != resolved.session().canonical(host) {' '        if false {'
# Dogfood: a ledger-branch answer is not proof that the same answer landed on main.
mutate crates/view/src/screens/web_today.rs 'base.hash() == ask.hash()' 'true'
mutate crates/view/src/screens/web_today.rs '@else if uncertain { "Decision status incomplete" }' '@else if false { "Decision status incomplete" }'
# BRO-4042: inconsistent dispatch evidence is not presented as measured counts.
# BRO-4042: a reset or unread sample ends the evidence for a burn-rate projection.
# Dogfood completion: unknown outcome, unique links and work identity remain explicit.
mutate crates/view/src/screens/web_today.rs '"Agent outcome not reported"' '"Agent completed the work"'
mutate crates/view/src/screens/web_today.rs '@if unique {' '@if true {'
mutate crates/view/src/render.rs '&& work.len() == 1' '&& !work.is_empty()'
# Telemetry: producer age, valid ranges, read gaps, bounded previews and partial input.
mutate crates/view/src/screens/health_web.rs 't <= now + 60 && now.saturating_sub(t) <= cadence as i64' 'true'
mutate crates/view/src/screens/health_web.rs '    if !fresh {
        return "unknown";
    }
    if !c.reachable_hosts' '    if false {
        return "unknown";
    }
    if !c.reachable_hosts'
mutate crates/view/src/screens/health_web.rs '    if !c.reachable_hosts.iter().any(|h| h == host) {' '    if false {'
mutate crates/view/src/screens/health_web.rs 'number(v, key).filter(|n| *n <= 100.0)' 'number(v, key)'
mutate crates/view/src/screens/health_web.rs '    if now - last_at > 1800 {' '    if false {'
mutate crates/view/src/screens/health_web.rs '        if value > first.1 || first.0 - at > 1800 {' '        if false {'
mutate crates/view/src/screens/health_web.rs '        let Some(value) = value else {
            break;
        };' '        let Some(value) = value else {
            continue;
        };'
mutate crates/view/src/screens/health_web.rs '    if points.iter().all(|(_, v)| v.is_none()) {' '    if false {'
mutate crates/view/src/screens/health_web.rs '    } else if points.iter().any(|(_, v)| v.is_none()) {' '    } else if false {'
mutate crates/view/src/screens/health_web.rs '*total>=*denied && *denied>=*followed && *followed>=0.0 && [*total,*denied,*followed].iter().all(|n| n.fract()==0.0)' 'true'
mutate crates/view/src/screens/health_web.rs '.rev().take(12) { li' '.rev() { li'
mutate crates/view/src/screens/health_web.rs 'errors.iter().take(8)' 'errors.iter()'
mutate crates/store/src/health.rs 'at.parse::<jiff::Timestamp>().map_err(|_| "invalid sample timestamp")?;' 'let _ = at;'
mutate crates/store/src/health.rs '            let start = size.saturating_sub(TAIL_BYTES);' '            let start = 0;'
# Recorded delivery is not evidence that an agent executed the answer.
mutate crates/store/src/delivery.rs 'self.stage == Stage::Written' 'true'
mutate crates/store/src/delivery.rs 'latest.remove(id);' 'let _ = id;'
mutate crates/store/src/delivery.rs '|| !matches!(receipt.intent.verb.as_str(), "ask.answer" | "ask.dismiss")' '|| false'
mutate crates/store/src/delivery.rs '|| receipt.signed_at.parse::<jiff::Timestamp>().is_err()' '|| false'
mutate crates/view/src/screens/web_today.rs 'section.errors.iter().take(8)' 'section.errors.iter()'
mutate crates/view/src/screens/web_today.rs 'section.data.iter().flatten().take(8)' 'section.data.iter().flatten()'
mutate crates/view/src/screens/health_web.rs '== Some(true)' '== Some(false)'
mutate crates/view/src/screens/health_web.rs 'percent(lane, "used").is_some_and(|n| n >= 80.0)' 'false'
mutate crates/view/src/screens/health_web.rs '|| !provider_scope_complete(c)' '|| false'
mutate crates/store/src/health.rs 'errors.push(SourceError { at: format!("{}:record {} in tail", text.source, index + 1), reason })' 'let _ = reason;'
# The Flows pages: an unread ledger or replay is never shown as empty, done or queued; Running only
# on a held claim, Waiting on an ask only on a filed ask (never a judgement of the owner).
mutate crates/view/src/screens/flows_web.rs '@if ledger.read.as_ref().is_ok_and(Vec::is_empty) && ledger.unread.is_empty() {' '@if ledger.read.as_ref().map_or(true, Vec::is_empty) {'
mutate crates/view/src/flows.rs 'let Ok(live) = &self.live else { return RunState::Unread };' 'let Ok(live) = &self.live else { return RunState::Queued };'
mutate crates/view/src/flows.rs '        if live.waiting.iter().any(|w| w.ask.is_some()) {' '        if !live.waiting.is_empty() {'
mutate crates/view/src/flows.rs 'n.state == NodeState::Failed || (n.state == NodeState::Exhausted && !routed(id))' 'n.state == NodeState::Failed || n.state == NodeState::Exhausted'
mutate crates/view/src/flows.rs '(&n.facts, &n.performer, &n.skill, &n.routing, n.retry, n.cancel_after, &n.wait)' '(&n.facts, &n.performer, &n.skill, n.retry, &n.wait)'
mutate crates/view/src/flows.rs '&& (was_required, was_ty) != (required, ty)' '&& false'
mutate crates/view/src/screens/flows_web.rs 'None if unread_run(id).is_some() =>' 'None if false =>'
mutate crates/view/src/screens/flows_web.rs 'None if !ledger.unread.is_empty() =>' 'None if false =>'
mutate crates/mcp/src/flows_web.rs 'Waiting::Lease { node, .. } => Some(node.as_str()),' 'Waiting::Lease { .. } => None,'
mutate crates/mcp/src/flows_web.rs '&& done.elapsed() < SHARED_FOR' '&& false'
mutate crates/view/src/flows.rs 'RunState::Unread => t.unknown += 1,' 'RunState::Unread => t.open += 1,'
mutate crates/view/src/flows.rs 'let mut t = Tally { runs: listed, unknown: listed, ..Tally::default() };' 'let mut t = Tally { runs: listed, ..Tally::default() };'
mutate crates/view/src/flows.rs '        self.unknown == 0' '        true'
mutate crates/view/src/screens/flows_web.rs 'instances.iter().filter(|i| i.state().open() || i.state() == RunState::Unread).collect();' 'instances.iter().filter(|i| i.state().open()).collect();'
mutate crates/view/src/screens/flows_web.rs '@if active.is_empty() && tally.may_say_none() {' '@if active.is_empty() {'
mutate crates/view/src/screens/flows_web.rs '                        (tally.unknown_note())' '                        "Some runs were not read; every count here leaves them out"'
mutate crates/view/src/screens/flows_web.rs '@if !ledger.unread.is_empty() { "at least " }' ''
mutate crates/view/src/flows.rs 'RunState::Retired => t.retired += 1,' 'RunState::Retired => {}'
mutate crates/view/src/screens/flows_web.rs 'Scope::Kernel(runs) => (runs, false),' 'Scope::Kernel(_) => (&all, true),'
mutate crates/view/src/screens/flows_web.rs '@if !listed_counted && !ledger.unread.is_empty() {' '@if false {'
mutate crates/view/src/screens/flows_web.rs '@if matches!(scope, Scope::Uncounted) {' '@if false {'
mutate crates/view/src/screens/flows_web.rs '@if listed_counted { @for u in &ledger.unread {' '@if true { @for u in &ledger.unread {'
mutate crates/view/src/flows.rs 'self.live.as_ref().ok().map(|l| (l.done(), self.shape.nodes.len()))' 'Some((self.live.as_ref().map_or(0, Live::done), self.shape.nodes.len()))'
mutate crates/view/src/flows.rs 'self.live.as_ref().ok().map(Live::frontier)' 'Some(self.live.as_ref().map(Live::frontier).unwrap_or_default())'
mutate crates/view/src/flows.rs '                None => heat.unplaced += 1,' '                None => {}'
mutate crates/view/src/flows.rs 'Some(_) if i.state().open() => heat.unplaced += 1,' 'Some(_) if i.state().open() => {}'
mutate crates/view/src/flows.rs 'let shape = runs.iter().find(|i| i.live.is_ok()).map(|i| &i.shape);' 'let shape = Some(&runs[0].shape);'
mutate crates/view/src/screens/flows_web.rs '        RunState::Done => return "Finished".into(),' '        RunState::Done => {}'
mutate crates/view/src/screens/flows_web.rs '        RunState::Done => Some("finished"),' '        RunState::Done => None,'
mutate crates/view/src/flows.rs '.filter(|b| known.contains(b.as_str()) && **b != n.id && !needed_in_body(b))' '.filter(|b| known.contains(b.as_str()) && **b != n.id)'
mutate crates/view/src/flows.rs '|| m.switch.as_ref().is_some_and(|(on, _)| on == b))' '|| false)'
mutate crates/view/src/screens/flows_web.rs 'x=(tx - g.col_gap / 2.0) y=(ty - 6.0)' 'x=((sx + tx) / 2.0) y=(ty - 6.0)'
mutate crates/view/src/screens/flows_web.rs 'let ended = matches!(i.state(), RunState::Done | RunState::Stuck | RunState::Retired);' 'let ended = live.terminal;'
mutate crates/mcp/src/flows_web.rs 'ask: Some((ledger.clone(), ask_id.clone())),' 'ask: None,'
mutate crates/view/src/screens/flows_web.rs '(l.version, l.ir_hash) == (i.version, i.ir_hash.as_str()) && l.shape.is_some()' 'l.ir_hash == i.ir_hash'
mutate crates/view/src/screens/flows_web.rs '" · " a href=(href) { "see it in Decisions" }' '" · see it in Decisions"'
mutate crates/view/src/screens/flows_web.rs 'Err(_) => p class="mf-unavailable" { "This run did not replay, so the kernel has not accepted the IR it pinned and its shape is not shown." },' 'Err(_) => div class="mf-graph" { (graph(&i.shape, None, &BTreeMap::new(), false, linked.as_deref())) },'
mutate crates/view/src/screens/flows_web.rs 'if at.is_empty() && !verdicts.is_empty() {' 'if false {'
mutate crates/view/src/screens/flows_web.rs 'data-rejected=[s.rejected.is_some().then_some("true")]' 'data-rejected=[None::<&str>]'
mutate crates/view/src/screens/flows_web.rs '@if read { "Read at " }' '@if true { "Read at " }'
mutate crates/mcp/src/flows_web.rs 'Work::Node { node, held: true, .. } => Some((node.clone(), "Its claim is held by the run'"'"'s owner".to_string())),' 'Work::Node { .. } => None,'
mutate crates/view/src/flows.rs '            1 => s.push_str("; 1 more run of it is at no node' '            2 => s.push_str("; 1 more run of it is at no node'
mutate crates/view/src/flows.rs 'self.read.as_deref().ok().map(|runs| Tally::of(runs, self.unread.len()))' 'Some(Tally::of(self.read.as_deref().unwrap_or_default(), self.unread.len()))'
mutate crates/mcp/src/flows_web.rs '&& done.elapsed() < SHARED_FOR' '&& true'
mutate crates/view/src/screens/flows_web.rs 'let linked = latest.then(|| kernel_href(&i.flow));' 'let linked = Some(kernel_href(&i.flow));'
mutate crates/view/src/screens/flows_web.rs 'let own = ledger.unread.iter().find(|u| is_run && u.instance == what);' 'let own = ledger.unread.iter().find(|u| u.instance == what);'
mutate crates/mcp/src/flows_web.rs 'Work::Node { node, held: true, .. } => Some(node.as_str()),' 'Work::Node { node, .. } => Some(node.as_str()),'
# IR v10 fenced recovery guards: unpinned reconcile with no fenced_ops record fails closed, and
# public actuators never overwrite or re-execute a historical fenced_ops row under a newer epoch.
mutate crates/flow/src/kernel/write.rs '    } else if is_reconcile && pinned_epoch.is_none() {' '    } else if false {'
mutate crates/flow/src/kernel/fencing.rs '            if let Some(prev) = existing_op {' '            if let Some(prev) = Option::<FencedOpRecord>::None {'
# BRO-4227: the stop gate skips the owner ask only for a nested `codex exec` inside one T3 thread
# (or, BRO-4368, a harness started from that process's shell) that owns no flow work. Each guard of that shape, and of the Unnamed proof, is a mutant here.
mutate $gt '        if self.nested && owns_nothing && failed.is_empty() {' '        if owns_nothing && failed.is_empty() {'
mutate $gt '                    && candidates[0].environment == host_env;' '                    && true;'
mutate $gt 'VarOutcome::Thread { id, environment: Some(env) } if v.name == T3CODE_THREAD_ID && !v.native => Some((id, env)),' 'VarOutcome::Thread { id, environment: Some(env) } if true => Some((id, env)),'
mutate $gt '        v.name == STDIN_SESSION_ID && v.native && matches!(o, VarOutcome::Unnamed(_))' '        v.name == STDIN_SESSION_ID && v.native && matches!(o, VarOutcome::Unnamed(_) | VarOutcome::Unresolved(_))'
# BRO-4368: an unplaced CODEX_THREAD_ID joins that shape only when no provider row carries it.
mutate $gt '        v.name == CODEX_THREAD_ID && v.native && matches!(o, VarOutcome::Unnamed(_))' '        v.name == CODEX_THREAD_ID && v.native && matches!(o, VarOutcome::Unnamed(_) | VarOutcome::Unresolved(_))'
mutate $ht '                        Ok(true) | Err(_) => Resolution::Unresolved(why),' '                        Ok(true) => Resolution::Unresolved(why), Err(_) => Resolution::Unnamed(why),'
mutate $ht '                Read::Unreadable(unread) => return Read::Unreadable(unread),' '                Read::Unreadable(_) => {}'
mutate $ht '                    _ => return Err("a provider row has no readable native_id".to_string()),' '                    _ => {}'
mutate $ht '                raise PayloadError(f"a provider row of thread {r['"'"'thread_id'"'"']} has no native id yet")' '                continue'
# Live Linux T3 dogfood: dedicated cgroup v2 parsing accepts real t3-acp-<digits>-<hex> leaves,
# rejects root/traversal/shared slices, and walks every strict ancestor cgroup.procs through root.
mutate crates/hosts/src/attribution.rs '            if !rel.starts_with('\''/'\'') || rel == "/" || rel.ends_with('\''/'\'') || rel.contains("..") {' '            if false {'
mutate crates/hosts/src/attribution.rs '            if !is_dedicated {' '            if false {'
mutate crates/hosts/src/attribution.rs 'let is_dedicated = is_t3_acp_leaf(leaf)' 'let is_dedicated = false'
mutate crates/hosts/src/attribution.rs '    if proc_uids.is_empty() || proc_uids.contains(&0) {' '    if false {'
mutate crates/hosts/src/attribution.rs '    if cap_eff_or_prm & CGROUP_ESCAPE_CAPS != 0 {' '    if false {'
mutate crates/hosts/src/attribution.rs '    if proc_uids.contains(&ancestor_uid) {' '    if false {'
mutate crates/hosts/src/attribution.rs '    if ancestor_mode & 0o002 != 0 {' '    if false {'
mutate crates/hosts/src/attribution.rs '    if ancestor_mode & 0o020 != 0 && proc_gids.contains(&ancestor_gid) {' '    if false {'
mutate crates/hosts/src/attribution.rs '        cur = anc.parent();' '        break;'
# Verified T3 destinations for ask filing, pre-signature visibility, and answer delivery (BRO-4229).
mutate crates/hosts/src/t3.rs 'if !is_safe_t3_id(&session.id) {' 'if false {'
mutate crates/hosts/src/t3.rs 'Some(local) => local != env,' 'Some(_) => false,'
mutate crates/hosts/src/t3.rs 'if map.get("fenced").and_then(Value::as_bool).unwrap_or(false) {' 'if false {'
mutate crates/hosts/src/t3.rs 'fenced_filter = " AND (fenced IS NULL OR fenced = 0)"' 'fenced_filter = ""'
mutate crates/mcp/src/lib.rs '&& s.canonical(resolved.environment.as_deref()) != resolved' '&& false'
mutate crates/mcp/src/lib.rs 'if session.surface != Surface::T3 {' 'if true {'
mutate crates/mcp/src/lib.rs 'if hosts.t3().is_some() {' 'if false {'
mutate crates/mcp/src/lib.rs 'if linked {' 'if true {'
mutate crates/mcp/src/lib.rs 'Ok((canonical, Principal::Unverified, AskDestination::ResolvedLocal))' 'Ok((session, Principal::Unverified, AskDestination::ResolvedLocal))'
mutate crates/mcp/src/answers.rs 'if !env_ok || !maestro_hosts::is_safe_t3_id(thread) {' 'if false {'
mutate crates/mcp/src/answers.rs 'prior_notified(&w.owner_dir, id)' 'None::<(String, DeliveryStatus)>'
mutate crates/mcp/src/answers.rs 'let reg = w.resolved_t3_registry();' 'let reg: Option<maestro_hosts::T3Registry> = None;'
mutate crates/store/src/delivery.rs 'Some(DeliveryStatus::PrimaryNotified) if inferred == DeliveryStatus::PrimaryNotified => {' 'Some(DeliveryStatus::PrimaryNotified) => {'
mutate crates/store/src/delivery.rs 'Some(w) if woke_is_fallback(w) => DeliveryStatus::FallbackNotified,' 'Some(_) if false => DeliveryStatus::FallbackNotified,'
mutate crates/mcp/src/owner_web.rs 'passkey::verify(&self.party, &Keyring::load(&self.dir)?, &challenge, assertion)?;' 'let _ = (challenge, assertion);'
mutate crates/mcp/src/push.rs '|| !allowed' '|| (!allowed && false)'
mutate crates/mcp/src/web.rs 'if !raw.starts_with("t3:") {' 'if true {'
mutate crates/view/src/screens/decision.rs '@if state == AskState::Open {' '@if false {'
# Passkey-signed ask dismiss and expires_at TTL guards.
mutate $ask 'self.state() == AskState::Open && self.expires_at_us().is_some_and(|exp| exp <= now_us)' 'self.state() == AskState::Open && self.expires_at_us().is_some_and(|exp| exp < now_us)'
mutate $ask 'self.state() == AskState::Open && self.expires_at_us().is_some_and(|exp| exp <= now_us)' 'false'
mutate $views '            if ask.is_expired_at(now_us) {' '            if false {'
mutate crates/mcp/src/push.rs '                        && !ask.is_expired_at(now_us)' '                        && true'
mutate $ow '        if req.hash != ask.hash() {' '        if false {'
mutate $ow '        if expect_dismiss && intent.verb != "ask.dismiss" {' '        if false {'
mutate $ow '        if !expect_dismiss && intent.verb == "ask.dismiss" {' '        if false {'
mutate $ans '            if r.intent.verb == "ask.dismiss" {' '            if false {'
mutate $sans "after_colon.is_empty() || matches!(after_colon.as_bytes()[0], b' ' | b'\\t' | b'\\r' | b'\\n')" 'true'
mutate $sans '            && non_archive_entries(a) == non_archive_entries(b);' '            && true;'
mutate crates/store/src/delivery.rs '                Ok(receipt) if receipt.intent.verb == "ask.dismiss" => {' '                Ok(receipt) if false => {'
mutate $ow '            && exp_us <= maestro_store::views::timestamp_us(now)' '            && false'
mutate crates/mcp/src/push.rs '            if remaining_us <= 0 {' '            if false {'
mutate crates/mcp/src/push.rs '            Some(Duration::from_secs(remaining_secs.min(MAX_PUSH_TTL_SECS)))' '            Some(Duration::from_secs(MAX_PUSH_TTL_SECS))'
mutate crates/mcp/src/tasks.rs '.filter(|_| enabled && ask.is_open_at(now_us))' '.filter(|_| enabled && state == maestro_core::ask::AskState::Open)'

echo "mutation  $killed of $total killed (shard $shard_i/$shard_n of $seen mutants, scope: $scope)"
# Every shard has work on the full list; under a scope an empty shard is the point.
if [ "$total" -eq 0 ]; then
  echo "shard $shard_i/$shard_n ran no mutant"
  [ "$scope" = all ] && failed=1
  [ "$scope" != all ] && [ "$seen" -eq 0 ] && echo "the scope selects no mutant: nothing this change touches is guarded here"
fi
exit $failed
