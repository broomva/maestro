#!/usr/bin/env python3
"""Which mutants a pull request runs (BRO-4350).

A mutant's verdict changes only when the guarded code or the tests that kill it change. A pull
request therefore runs:

- the mutants of each crate whose `src/` or `tests/` it changes;
- also those crates' workspace dependencies and every mutant outside the crates (scripts that
  tests read, such as scripts/kernel-ready.py), when it changes an existing file in a touched
  crate's `tests/` in any way: an insertion alone (`#[ignore]`, `|| true`, an early `return`)
  can switch a test off. Only a new test target (a new `tests/<name>.rs`) keeps the crate alone;
- the mutants of the crates whose mutants a change to scripts/mutation-check.sh adds or edits,
  when that change is confined to the list of mutants and the list stays declarations: `mutate`
  calls, path assignments (`name=crates/...`) to names the machinery does not use, and the one
  `[ "$(uname -s)" = Linux ] &&` condition. Anything else (a change to the machinery, another
  command, an assignment such as `failed=0`, a function) runs all;
- every mutant when it changes anything else that could move a verdict: the workflow, Cargo
  files, a crate's manifest, build script or other non-source file, a folder compiled into the
  crates, the scripts, or any path not known to be inert.

Inline unit tests in `src/` are taken to test their own crate; the full run on every push to main
covers the rare one that kills another crate's mutant, and any rule this scope gets wrong.

    scripts/mutant-scope.py --base HEAD^1 [--shards 56]   # prints MUTANT_SCOPE= and MUTANT_PACK=
    scripts/mutant-scope.py --selftest

MUTANT_SCOPE is `all`, `none`, or space-separated path prefixes (`crates/store/ ...`); MUTANT_PACK
is how many selected mutants each shard takes, or 0 for the i-mod-N deal over every mutant.
"""

import argparse
import json
import math
import re
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
MUTATION_CHECK = "scripts/mutation-check.sh"
# Mutants per shard when a scope packs them: about 25 minutes of mutants after the baseline.
PER_SHARD = 12
# Paths that cannot change a mutant's verdict: nothing compiles, includes or tests them.
INERT = (
    re.compile(r"^docs/"),
    re.compile(r"^[^/]+\.md$"),
    re.compile(r"^LICENSE$"),
    re.compile(r"^\.github/workflows/(?!ci\.yml$)[^/]+$"),
)
# What the mutant list may run: `mutate`, a path assignment, and the one platform condition.
PATH_ASSIGNMENT = re.compile(r"^([a-z][a-z0-9_]*)=((?:crates/|scripts/|\$([a-z][a-z0-9_]*)/)[A-Za-z0-9_./-]+)$")
PLATFORM = '[ "$(uname -s)" = Linux ]'
# A new test target keeps its crate alone: a file directly in tests/, not a module beside others.
NEW_TARGET = re.compile(r"^crates/[^/]+/tests/[^/]+\.rs$")


def crate_of(path, deps):
    m = re.match(r"^(crates/[^/]+)/", path)
    return m.group(1) if m and m.group(1) in deps else None


def scope_of(changed, deps, script_crates=None):
    """`all`, `none`, or the sorted path prefixes. `changed` is (path, status) pairs, status as
    `git diff --name-status` gives it (A added, M modified, D deleted). `deps` maps a crate folder (`crates/x`) to the crate folders it depends on.
    `script_crates` is what [`script_scope`] made of a change to mutation-check.sh."""
    if script_crates == "all":
        return "all"
    crates = set(script_crates or ())
    weakened = set()
    for path, status in changed:
        if path == MUTATION_CHECK and script_crates is not None:
            continue
        if any(p.search(path) for p in INERT):
            continue
        crate = crate_of(path, deps)
        if not crate:
            return "all"
        if path.startswith(f"{crate}/src/"):
            crates.add(crate)
        elif path.startswith(f"{crate}/tests/"):
            crates.add(crate)
            if not (status == "A" and NEW_TARGET.match(path)):
                weakened.add(crate)
        else:
            return "all"  # a manifest, a build script, assets, flows: read beyond the crate's own tests
    if not crates:
        return "none"
    selected = set(crates)
    seen = set()
    todo = list(weakened)
    while todo:
        crate = todo.pop()
        if crate in seen:
            continue
        seen.add(crate)
        for dep in deps.get(crate, ()):
            selected.add(dep)
            todo.append(dep)
    prefixes = sorted(f"{c}/" for c in selected)
    if weakened:
        prefixes.append("scripts/")
    return " ".join(prefixes)


def workspace_deps():
    """Each workspace crate folder and the workspace crate folders it depends on."""
    meta = json.loads(
        subprocess.run(
            ["cargo", "metadata", "-q", "--format-version", "1", "--no-deps", "--locked"],
            cwd=REPO, check=True, capture_output=True, text=True,
        ).stdout
    )
    folder = {p["name"]: str(Path(p["manifest_path"]).parent.relative_to(REPO)) for p in meta["packages"]}
    return {
        folder[p["name"]]: sorted(folder[d["name"]] for d in p["dependencies"] if d["name"] in folder)
        for p in meta["packages"]
    }


def split_script(text):
    """(machinery before the list, the list, machinery after it): the list runs from after the
    `mutate()` definition to the closing summary line."""
    lines = text.splitlines(keepends=True)
    start = next(i for i, line in enumerate(lines) if line.startswith("mutate() {"))
    end_def = next(i for i in range(start, len(lines)) if lines[i].startswith("}"))
    trailer = next(i for i, line in enumerate(lines) if line.startswith('echo "mutation '))
    return "".join(lines[: end_def + 1]), "".join(lines[end_def + 1 : trailer]), "".join(lines[trailer:])


class Machinery(Exception):
    """The list is more than declarations: another command, an assignment that is not a path or
    names a machinery variable, or a function (a redefined `mutate` included)."""


def machinery_names(head, tail):
    """Every variable the runner's machinery assigns or declares local: the list may not touch them."""
    text = head + tail
    names = set(re.findall(r"(?m)(?:^|[\s;(])([A-Za-z_][A-Za-z0-9_]*)=", text))
    for decl in re.findall(r"(?m)\blocal\s+([^\n;]+)", text):
        names.update(re.findall(r"([A-Za-z_][A-Za-z0-9_]*)(?:=|\s|$)", decl))
    return names


def mutants(text):
    """Every mutant the list declares, as the tuple of all its arguments, in order, as bash itself
    reads it: the list runs with a `mutate` that only prints. Raises [`Machinery`] when the list
    defines a function or runs any other command."""
    head, body, tail = split_script(text)
    reserved = machinery_names(head, tail)
    printer = "mutate() { printf 'M'; printf '\\037%s' \"$@\"; printf '\\036'; }"
    prelude = printer + "\ntrap 'printf \"C\\037%s\\036\" \"$BASH_COMMAND\"' DEBUG\n"
    epilogue = (
        "\ntrap - DEBUG\nprintf 'F\\037%s\\036' \"$(declare -F | awk '{print $3}' | tr '\\n' ' ')\"\n"
        "printf 'D\\037%s\\036' \"$(declare -f mutate)\"\n"
    )
    expected = subprocess.run(["bash", "-c", printer + "\ndeclare -f mutate"], check=True, capture_output=True, text=True).stdout
    out = subprocess.run(
        ["bash", "-s"], input=prelude + body + epilogue, cwd=REPO, check=True, capture_output=True, text=True
    ).stdout
    found = []
    declared = set()
    for record in out.split("\x1e")[:-1]:
        kind, *fields = record.split("\x1f")
        if kind == "M":
            found.append(tuple(fields))
        elif kind == "C":
            command = fields[0] if fields else ""
            assignment = PATH_ASSIGNMENT.match(command)
            if command.startswith("mutate ") or command in (PLATFORM, "trap - DEBUG"):
                continue
            # A path, or a path under another path variable the list itself declared.
            if assignment and assignment.group(1) not in reserved and assignment.group(3) not in reserved:
                if assignment.group(3) is None or assignment.group(3) in declared:
                    declared.add(assignment.group(1))
                    continue
            raise Machinery(command)
        elif kind == "F" and set((fields[0] if fields else "").split()) - {"mutate"}:
            raise Machinery(f"functions: {fields[0]}")
        elif kind == "D" and (fields[0] if fields else "") + "\n" != expected:
            raise Machinery("mutate is redefined")
    return found


def mutant_files(text):
    return [m[0] for m in mutants(text)]


def script_scope(old, new, deps):
    """For a change to mutation-check.sh: `all` when its machinery changed, the list runs any
    machinery, or a mutant it adds or edits is outside a known crate; else the crates of the
    mutants it adds or edits (a set, maybe empty)."""
    (old_head, _, old_tail), (new_head, _, new_tail) = split_script(old), split_script(new)
    if old_head != new_head or old_tail != new_tail:
        return "all"
    try:
        added = set(mutants(new)) - set(mutants(old))
    except Machinery:
        return "all"
    crates = {crate_of(m[0], deps) for m in added}
    return "all" if None in crates else crates


def pack_for(scope, files, shards):
    if scope in ("all", "none"):
        return 0
    count = sum(1 for f in files if any(f.startswith(p) for p in scope.split()))
    return max(PER_SHARD, math.ceil(count / shards))


def git(*args):
    return subprocess.run(["git", *args], cwd=REPO, check=True, capture_output=True, text=True).stdout


def changed_files(base):
    """(path, status) for every path changed between `base` and HEAD (A, M or D; no renames)."""
    changed = []
    for line in git("diff", "--name-status", "--no-renames", base, "HEAD").splitlines():
        status, path = line.split("\t", 1)
        changed.append((path, status[0]))
    return changed


def selftest():
    # A chain (cli -> mcp -> store -> core), so dependencies are reached only by walking.
    deps = {"crates/core": [], "crates/store": ["crates/core"], "crates/mcp": ["crates/store"],
            "crates/view": ["crates/store"], "crates/cli": ["crates/mcp", "crates/view"]}
    ok = lambda path, status="M": (path, status)  # noqa: E731
    wide = "crates/cli/ crates/core/ crates/mcp/ crates/store/ crates/view/ scripts/"
    cases = [
        ([ok("crates/store/src/paths.rs")], "crates/store/"),
        ([ok("crates/cli/tests/new_target.rs", "A")], "crates/cli/"),
        ([ok("crates/cli/tests/standalone.rs")], wide),
        ([ok("crates/cli/tests/gone.rs", "D")], wide),
        ([ok("crates/cli/tests/common/mod.rs", "A")], wide),
        ([ok("README.md"), ok("docs/x.md"), ok(".github/workflows/release.yml")], "none"),
        ([ok("crates/view/src/a.rs"), ok("AGENTS.md")], "crates/view/"),
        ([ok("scripts/mutation-check.sh")], "all"),
        ([ok(".github/workflows/ci.yml")], "all"),
        ([ok("Cargo.lock")], "all"),
        ([ok("crates/store/Cargo.toml")], "all"),
        ([ok("crates/cli/build.rs")], "all"),
        ([ok("crates/flow/flows/verify.yaml")], "all"),
        ([ok("agents/verifier.agent.yaml")], "all"),
        ([ok("crates/store/src/a.rs"), ok("fixtures/x.yaml")], "all"),
        ([ok("crates/unknown/src/a.rs")], "all"),
        ([ok("docs/nested/README.md"), ok("crates/README.md")], "all"),
    ]
    failed = 0
    for changed, want in cases:
        got = scope_of(changed, deps)
        if got != want:
            print(f"FAIL {[c[0] for c in changed]}: {got!r}, want {want!r}")
            failed += 1
    # Adding a changed path never takes a crate out of the scope (mcp reached, then touched too).
    weak = [ok("crates/cli/tests/a.rs")]
    if set(scope_of(weak, deps).split()) - set(scope_of(weak + [ok("crates/mcp/src/a.rs")], deps).split()):
        print("FAIL adding a path removed a crate from the scope"); failed += 1
    head = "set -e\nfailed=0\nmutate() { # the real one\n  local file=$1\n  echo run\n}\n"
    tail = 'echo "mutation  done"\nexit $failed\n'
    old = head + "store=crates/store/src/lib.rs\nmutate $store 'a' 'b'\nmutate crates/flow/src/x.rs 'c' 'd' 'stack overflow'\n" + tail
    checks = [
        (mutant_files(old), ["crates/store/src/lib.rs", "crates/flow/src/x.rs"], "the list is read as bash reads it"),
        (script_scope(old, old.replace(tail, "mutate crates/view/src/x.rs 'multi\nline' 'b'\n" + tail), deps), {"crates/view"}, "an added mutant scopes its crate"),
        (script_scope(old.replace("mutate $store 'a' 'b'\n", ""), old, deps), {"crates/store"}, "a mutant added back scopes its crate"),
        (script_scope(old, old.replace("mutate $store 'a' 'b'\n", ""), deps), set(), "a removed mutant scopes nothing"),
        (script_scope(old, old.replace(" 'stack overflow'", ""), {**deps, "crates/flow": []}), {"crates/flow"}, "a changed crash argument scopes its crate"),
        (script_scope(old, old.replace("echo run", "echo ran"), deps), "all", "a machinery change runs all"),
        (script_scope(old, old.replace(tail, "run_tests() { true; }\n" + tail), deps), "all", "a function in the list runs all"),
        (script_scope(old, old.replace(tail, "export LIMIT=1\n" + tail), deps), "all", "another command in the list runs all"),
        (script_scope(old, old.replace(tail, "mutate scripts/x.sh 'a' 'b'\n" + tail), deps), "all", "a mutant outside the crates runs all"),
        (script_scope(old, old.replace(tail, "failed=0\n" + tail), deps), "all", "a verdict reset runs all"),
        (script_scope(old, old.replace(tail, "mutate() { :; }\n" + tail), deps), "all", "a redefined mutate runs all"),
        (script_scope(old, old.replace(tail, "store=$HOME/x\n" + tail), deps), "all", "an assignment that is not a path runs all"),
        (script_scope(old, old.replace(tail, "sub=$failed/x\n" + tail), deps), "all", "a path under a machinery variable runs all"),
        (script_scope(old, old.replace(tail, 'other=crates/view/src/y.rs\nmutate $other \'e\' \'f\'\n' + tail), deps), {"crates/view"}, "a new path variable is a declaration"),
        (scope_of([ok(MUTATION_CHECK), ok("crates/core/src/a.rs")], deps, {"crates/view"}), "crates/core/ crates/view/", "script crates join the rest"),
        (scope_of([ok(MUTATION_CHECK)], deps, set()), "none", "only removals run nothing"),
        (pack_for("crates/store/", ["crates/store/a"] * 700, 56), 13, "the pack grows past 56 shards' worth"),
        (pack_for("crates/cli/", [], 56), PER_SHARD, "the pack is at least PER_SHARD"),
        (pack_for("all", [], 56), 0, "the full list deals i mod N"),
    ]
    for got, want, what in checks:
        if got != want:
            print(f"FAIL {what}: {got!r}, want {want!r}"); failed += 1
    # The real list: read without machinery, and every mutant names a file that exists.
    try:
        real = mutant_files((REPO / MUTATION_CHECK).read_text())
        unknown = sorted({f for f in real if not (REPO / f).is_file()})
        if not real or unknown:
            print(f"FAIL mutants name files that do not resolve: {unknown[:5]} of {len(real)}"); failed += 1
    except Machinery as e:
        real = []
        print(f"FAIL the real list runs machinery: {e}"); failed += 1
    total = len(cases) + 1 + len(checks) + 1
    print(f"mutant-scope selftest: {total - failed} passed, {failed} failed ({len(real)} mutants listed)")
    return 1 if failed else 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--base", help="the commit to compare HEAD with; its merge base with HEAD is used")
    ap.add_argument("--shards", type=int, default=56)
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args()
    if a.selftest:
        return selftest()
    if not a.base:
        ap.error("--base is required")
    # One base for the diff and for the old mutant list.
    base = git("merge-base", a.base, "HEAD").strip()
    deps = workspace_deps()
    changed = changed_files(base)
    new = (REPO / MUTATION_CHECK).read_text()
    script = None
    if MUTATION_CHECK in {path for path, _ in changed}:
        script = script_scope(git("show", f"{base}:{MUTATION_CHECK}"), new, deps)
    scope = scope_of(changed, deps, script)
    try:
        pack = pack_for(scope, mutant_files(new), a.shards)
    except Machinery:
        scope, pack = "all", 0
    print(f"MUTANT_SCOPE={scope}")
    print(f"MUTANT_PACK={pack}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
