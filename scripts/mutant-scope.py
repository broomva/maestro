#!/usr/bin/env python3
"""Which mutants a pull request runs (BRO-4350).

A mutant's verdict changes only when the guarded code or the tests that kill it change. A pull
request therefore runs:

- the mutants of each crate whose `src/` or `tests/` it changes;
- also those crates' workspace dependencies and every mutant outside the crates (scripts that
  tests read, such as scripts/kernel-ready.py), when it may weaken a test in a touched crate's
  `tests/`: it removes or edits a line there, or adds one carrying a weakening marker
  (`#[ignore`, `#[cfg`, `todo!`, `if false`, ...);
- the mutants of the crates whose mutants a change to scripts/mutation-check.sh adds or edits,
  when that change is confined to the list of mutants (any change to the machinery, or a list
  that defines a function or runs anything but `mutate`, assignments and `[` tests, runs all);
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
# An added test line that can switch a test off or hollow it out.
WEAKENING = re.compile(r"#!?\[\s*(ignore|cfg)\b|\b(todo|unimplemented)!|\bif\s+false\b|process::exit|\breturn\s*;")
# What the mutant list may run: `mutate`, assignments and `[` tests (one conditional mutant).
LIST_COMMAND = re.compile(r"^(mutate |[A-Za-z_][A-Za-z0-9_]*=|\[ )")


def crate_of(path, deps):
    m = re.match(r"^(crates/[^/]+)/", path)
    return m.group(1) if m and m.group(1) in deps else None


def scope_of(changed, deps, script_crates=None):
    """`all`, `none`, or the sorted path prefixes. `changed` is (path, lines removed, lines added)
    triples. `deps` maps a crate folder (`crates/x`) to the crate folders it depends on.
    `script_crates` is what [`script_scope`] made of a change to mutation-check.sh."""
    if script_crates == "all":
        return "all"
    crates = set(script_crates or ())
    weakened = set()
    for path, removed, added in changed:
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
            if removed or any(WEAKENING.search(line) for line in added):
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
    """The list runs something other than `mutate`, assignments and `[` tests."""


def mutants(text):
    """Every mutant the list declares, as the tuple of all its arguments, in order, as bash itself
    reads it: the list runs with a `mutate` that only prints. Raises [`Machinery`] when the list
    defines a function or runs any other command."""
    _, body, _ = split_script(text)
    prelude = (
        "mutate() { printf 'M'; printf '\\037%s' \"$@\"; printf '\\036'; }\n"
        "trap 'printf \"C\\037%s\\036\" \"$BASH_COMMAND\"' DEBUG\n"
    )
    epilogue = "\ntrap - DEBUG\nprintf 'F\\037%s\\036' \"$(declare -F | awk '{print $3}' | tr '\\n' ' ')\"\n"
    out = subprocess.run(
        ["bash", "-s"], input=prelude + body + epilogue, cwd=REPO, check=True, capture_output=True, text=True
    ).stdout
    found = []
    for record in out.split("\x1e")[:-1]:
        kind, *fields = record.split("\x1f")
        if kind == "M":
            found.append(tuple(fields))
        elif kind == "C":
            command = fields[0] if fields else ""
            if not LIST_COMMAND.match(command) and command != "trap - DEBUG":
                raise Machinery(command)
        elif kind == "F" and set((fields[0] if fields else "").split()) - {"mutate"}:
            raise Machinery(f"functions: {fields[0]}")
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
    """(path, lines removed, lines added) for every path changed between `base` and HEAD. A
    binary file counts as removed lines."""
    changed = []
    for line in git("diff", "--numstat", "--no-renames", base, "HEAD").splitlines():
        _, removed, path = line.split("\t", 2)
        added = []
        if "/tests/" in path:
            added = [
                l[1:] for l in git("diff", "-U0", "--no-renames", base, "HEAD", "--", path).splitlines()
                if l.startswith("+") and not l.startswith("+++")
            ]
        changed.append((path, 1 if removed == "-" else int(removed), added))
    return changed


def selftest():
    deps = {"crates/core": [], "crates/store": ["crates/core"], "crates/mcp": ["crates/store"],
            "crates/view": ["crates/store"], "crates/cli": ["crates/mcp", "crates/view", "crates/store", "crates/core"]}
    ok = lambda path, removed=0, added=(): (path, removed, list(added))  # noqa: E731
    cases = [
        ([ok("crates/store/src/paths.rs", 9)], "crates/store/"),
        ([ok("crates/cli/tests/standalone.rs", 0, ["    assert!(x);"])], "crates/cli/"),
        ([ok("crates/cli/tests/standalone.rs", 3)], "crates/cli/ crates/core/ crates/mcp/ crates/store/ crates/view/ scripts/"),
        ([ok("crates/cli/tests/kernel_ready.rs", 0, ["#[ignore]"])], "crates/cli/ crates/core/ crates/mcp/ crates/store/ crates/view/ scripts/"),
        ([ok("crates/cli/tests/a.rs", 0, ["    return;"])], "crates/cli/ crates/core/ crates/mcp/ crates/store/ crates/view/ scripts/"),
        ([ok("README.md", 4), ok("docs/x.md"), ok(".github/workflows/release.yml")], "none"),
        ([ok("crates/view/src/a.rs", 1), ok("AGENTS.md", 2)], "crates/view/"),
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
    # Adding a changed path never takes a crate out of the scope.
    weak = [ok("crates/cli/tests/a.rs", 1)]
    if set(scope_of(weak, deps).split()) - set(scope_of(weak + [ok("crates/mcp/src/a.rs")], deps).split()):
        print("FAIL adding a path removed a crate from the scope"); failed += 1
    head = "set -e\nmutate() { # the real one\n  echo run\n}\n"
    tail = 'echo "mutation  done"\nexit 0\n'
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
        (scope_of([ok(MUTATION_CHECK), ok("crates/core/src/a.rs", 1)], deps, {"crates/view"}), "crates/core/ crates/view/", "script crates join the rest"),
        (scope_of([ok(MUTATION_CHECK, 2)], deps, set()), "none", "only removals run nothing"),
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
    if MUTATION_CHECK in {path for path, _, _ in changed}:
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
