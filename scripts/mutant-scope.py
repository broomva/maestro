#!/usr/bin/env python3
"""Which mutants a pull request runs (BRO-4350).

A mutant's verdict changes only when the guarded code or the tests that kill it change. A pull
request therefore runs the mutants in the crates it touches. It adds those crates' workspace
dependencies when it removes or edits lines in a touched crate's `tests/` folder: those tests
kill a dependency's mutants (crates/cli's kill crates/store's), and only removing or editing a
test can let one survive, never adding one. Inline unit tests in `src/` are taken to test their
own crate; the full run on main covers the rare one that kills another crate's mutant.
It runs every mutant when it changes anything else that could move a verdict: the workflow,
Cargo files, a folder compiled into the crates, the scripts, or any path not known to be inert.
A change to `scripts/mutation-check.sh` that only adds, edits or removes mutants (its list
section) runs the crates of the mutants it adds or edits; a change to its machinery (before or
after the list) runs every mutant. Pushes to main run every mutant regardless (`.github/workflows/ci.yml`).

    scripts/mutant-scope.py --base origin/main [--shards 56]   # prints MUTANT_SCOPE= and MUTANT_PACK=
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
# Mutants per shard when a scope packs them: about 25 minutes of mutants after the baseline.
PER_SHARD = 12
# Paths that cannot change a mutant's verdict: nothing compiles, includes or tests them.
INERT = (
    re.compile(r"^docs/"),
    re.compile(r"^[^/]+\.md$"),
    re.compile(r"^LICENSE$"),
    re.compile(r"^\.github/workflows/(?!ci\.yml$)[^/]+$"),
)


def scope_of(changed, deps, script_crates=None):
    """`all`, `none`, or the sorted crate prefixes. `changed` is (path, lines removed or edited)
    pairs, as `git diff --numstat` gives them. `deps` maps a crate folder (`crates/x`) to the
    crate folders it depends on, transitively or not. `script_crates` is what [`script_scope`]
    made of a change to mutation-check.sh, which is then not itself a reason to run everything."""
    if script_crates == "all":
        return "all"
    crates = set(script_crates or ())
    weakened = set()
    for path, removed in changed:
        if path == MUTATION_CHECK and script_crates is not None:
            continue
        crate = crate_of(path, deps)
        if crate:
            crates.add(crate)
            if removed and path.startswith(f"{crate}/tests/"):
                weakened.add(crate)
        elif not any(p.search(path) for p in INERT):
            return "all"
    if not crates:
        return "none"
    closed = set(crates)
    todo = list(weakened)
    while todo:
        for dep in deps.get(todo.pop(), ()):
            if dep not in closed:
                closed.add(dep)
                todo.append(dep)
    return " ".join(sorted(f"{c}/" for c in closed))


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


MUTATION_CHECK = "scripts/mutation-check.sh"


def split_script(text):
    """(machinery before the list, the list, machinery after it): the list runs from after the
    `mutate()` definition to the closing summary line."""
    lines = text.splitlines(keepends=True)
    start = next(i for i, line in enumerate(lines) if line.startswith("mutate() {"))
    end_def = next(i for i in range(start, len(lines)) if lines[i].startswith("}"))
    trailer = next(i for i, line in enumerate(lines) if line.startswith('echo "mutation '))
    return "".join(lines[: end_def + 1]), "".join(lines[end_def + 1 : trailer]), "".join(lines[trailer:])


def mutants(text):
    """Every (file, old, new) the list declares, in order, as bash itself reads it: the list runs
    with a `mutate` that only prints, so variables, quoting and conditions are bash's."""
    _, body, _ = split_script(text)
    printer = "mutate() { printf '%s\\0%s\\0%s\\0' \"$1\" \"$2\" \"$3\"; }\n"
    out = subprocess.run(["bash", "-s"], input=printer + body, cwd=REPO, check=True, capture_output=True, text=True).stdout
    fields = out.split("\0")[:-1]
    return [tuple(fields[i : i + 3]) for i in range(0, len(fields), 3)]


def mutant_files(text):
    return [m[0] for m in mutants(text)]


def crate_of(path, deps):
    m = re.match(r"^(crates/[^/]+)/", path)
    return m.group(1) if m and m.group(1) in deps else None


def script_scope(old, new, deps):
    """For a change to mutation-check.sh: `all` when its machinery changed (or a new mutant is
    outside a known crate), else the crates of the mutants it adds or edits (a set, maybe empty)."""
    (old_head, _, old_tail), (new_head, _, new_tail) = split_script(old), split_script(new)
    if old_head != new_head or old_tail != new_tail:
        return "all"
    added = set(mutants(new)) - set(mutants(old))
    crates = {crate_of(m[0], deps) for m in added}
    return "all" if None in crates else crates


def pack_for(scope, files, shards):
    if scope in ("all", "none"):
        return 0
    count = sum(1 for f in files if any(f.startswith(p) for p in scope.split()))
    return max(PER_SHARD, math.ceil(count / shards))


def base_text(base, path):
    return subprocess.run(["git", "show", f"{base}:{path}"], cwd=REPO, check=True, capture_output=True, text=True).stdout


def changed_files(base):
    """(path, lines removed) for every path the branch changes since its merge base with `base`.
    A rename names both paths; a binary file counts as removed lines."""
    out = subprocess.run(
        ["git", "diff", "--numstat", "--no-renames", f"{base}...HEAD"], cwd=REPO, check=True,
        capture_output=True, text=True,
    ).stdout
    changed = []
    for line in out.splitlines():
        added, removed, path = line.split("\t", 2)
        changed.append((path, 1 if removed == "-" else int(removed)))
    return changed


def selftest():
    deps = {"crates/core": [], "crates/store": ["crates/core"], "crates/cli": ["crates/store", "crates/core"],
            "crates/view": ["crates/store"]}
    cases = [
        ([("crates/store/src/paths.rs", 9)], "crates/store/"),
        ([("crates/cli/tests/standalone.rs", 0)], "crates/cli/"),
        ([("crates/cli/tests/standalone.rs", 3)], "crates/cli/ crates/core/ crates/store/"),
        ([("crates/view/tests/a.rs", 1)], "crates/core/ crates/store/ crates/view/"),
        ([("README.md", 4), ("docs/x.md", 1), (".github/workflows/release.yml", 2)], "none"),
        ([("crates/view/src/a.rs", 1), ("AGENTS.md", 2)], "crates/view/"),
        ([("scripts/mutation-check.sh", 0)], "all"),
        ([(".github/workflows/ci.yml", 0)], "all"),
        ([("Cargo.lock", 0)], "all"),
        ([("agents/verifier.agent.yaml", 0)], "all"),
        ([("crates/store/src/a.rs", 0), ("fixtures/x.yaml", 0)], "all"),
        ([("crates/unknown/src/a.rs", 0)], "all"),
        ([("docs/nested/README.md", 0), ("crates/README.md", 0)], "all"),
    ]
    failed = 0
    for changed, want in cases:
        got = scope_of(changed, deps)
        if got != want:
            print(f"FAIL {changed}: {got!r}, want {want!r}")
            failed += 1
    head = "set -e\nmutate() { # the real one\n  echo run\n}\n"
    tail = 'echo "mutation  done"\nexit 0\n'
    old = head + "store=crates/store/src/lib.rs\nmutate $store 'a' 'b'\n" + tail
    if mutant_files(old) != ["crates/store/src/lib.rs"]:
        print("FAIL mutant_files"); failed += 1
    more = old.replace(tail, "mutate crates/view/src/x.rs 'multi\nline' 'b'\n" + tail)
    for got, want, what in [
        (script_scope(old, more, deps), {"crates/view"}, "an added mutant scopes its crate"),
        (script_scope(more, old, deps), set(), "a removed mutant scopes nothing"),
        (script_scope(old, old.replace("echo run", "echo ran"), deps), "all", "a machinery change runs all"),
        (script_scope(old, old.replace(tail, "mutate scripts/x.sh 'a' 'b'\n" + tail), deps), "all", "a mutant outside the crates runs all"),
        (scope_of([(MUTATION_CHECK, 0), ("crates/core/src/a.rs", 1)], deps, {"crates/view"}), "crates/core/ crates/view/", "script crates join the rest"),
        (scope_of([(MUTATION_CHECK, 2)], deps, set()), "none", "only removals run nothing"),
    ]:
        if got != want:
            print(f"FAIL {what}: {got!r}, want {want!r}"); failed += 1
    if pack_for("crates/store/", ["crates/store/a"] * 700, 56) != 13 or pack_for("crates/cli/", [], 56) != PER_SHARD:
        print("FAIL pack_for"); failed += 1
    if pack_for("all", [], 56) != 0:
        print("FAIL pack_for all"); failed += 1
    # Every real mutant names a file that exists, as bash expands it.
    real = mutant_files((REPO / MUTATION_CHECK).read_text())
    unknown = sorted({f for f in real if not (REPO / f).is_file()})
    if not real or unknown:
        print(f"FAIL mutants name files that do not resolve: {unknown[:5]} of {len(real)}"); failed += 1
    print(f"mutant-scope selftest: {len(cases) + 10 - failed} passed, {failed} failed ({len(real)} mutants listed)")
    return 1 if failed else 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--base")
    ap.add_argument("--shards", type=int, default=56)
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args()
    if a.selftest:
        return selftest()
    if not a.base:
        ap.error("--base is required")
    deps = workspace_deps()
    changed = changed_files(a.base)
    new = (REPO / MUTATION_CHECK).read_text()
    touched = {path for path, _ in changed}
    script = script_scope(base_text(a.base, MUTATION_CHECK), new, deps) if MUTATION_CHECK in touched else None
    scope = scope_of(changed, deps, script)
    pack = pack_for(scope, mutant_files(new), a.shards)
    print(f"MUTANT_SCOPE={scope}")
    print(f"MUTANT_PACK={pack}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
