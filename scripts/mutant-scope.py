#!/usr/bin/env python3
"""Which mutants a pull request runs (BRO-4350).

A mutant's verdict changes only when the guarded code or the tests that kill it change. A pull
request therefore runs:

- the mutants of each crate whose `src/` or `tests/` it changes;
- for a crate's `assets/` (compiled into that crate via include_str!/include_bytes!, such as
  `crates/view/assets/*`), the mutants of that crate and every transitive reverse workspace
  dependent; if the asset is a test pin (`*.sha256`, read by `crates/view/tests/page.rs`), the
  crate's workspace dependencies and `scripts/` run too as for a modified test file;
- also those crates' workspace dependencies and every mutant outside the crates (scripts that
  tests read, such as scripts/kernel-ready.py), when it changes an existing file in a touched
  crate's `tests/` in any way: an insertion alone (`#[ignore]`, `|| true`, an early `return`)
  can switch a test off. Only a new test target (a new `tests/<name>.rs`) keeps the crate alone;
- every mutant when it changes anything else that could move a verdict: scripts/mutation-check.sh
  (its list is shell code, so no change to it can be read as harmless), the workflow, Cargo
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
# A new test target keeps its crate alone: a file directly in tests/, not a module beside others.
NEW_TARGET = re.compile(r"^crates/[^/]+/tests/[^/]+\.rs$")


def crate_of(path, deps):
    m = re.match(r"^(crates/[^/]+)/", path)
    return m.group(1) if m and m.group(1) in deps else None


def reverse_deps(deps):
    rdeps = {c: [] for c in deps}
    for crate, ds in deps.items():
        for dep in ds:
            rdeps.setdefault(dep, []).append(crate)
    return {c: sorted(set(rs)) for c, rs in rdeps.items()}


def scope_of(changed, deps):
    """`all`, `none`, or the sorted path prefixes. `changed` is (path, status) pairs, status as
    `git diff --name-status` gives it (A added, M modified, D deleted). `deps` maps a crate folder (`crates/x`) to the crate folders it depends on.
    """
    crates = set()
    weakened = set()
    asset_crates = set()
    for path, status in changed:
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
        elif path.startswith(f"{crate}/assets/"):
            crates.add(crate)
            asset_crates.add(crate)
            # Test pins inside assets/ (such as bridge.js.sha256, read by crates/view/tests/page.rs)
            # can weaken an existing test assertion just like editing tests/.
            if path.endswith(".sha256"):
                weakened.add(crate)
        else:
            return "all"  # a manifest, a build script, flows, bridge source: read beyond the crate
    if not crates:
        return "none"
    selected = set(crates)
    if asset_crates:
        rdeps = reverse_deps(deps)
        seen_r = set()
        todo_r = list(asset_crates)
        while todo_r:
            crate = todo_r.pop()
            if crate in seen_r:
                continue
            seen_r.add(crate)
            for rdep in rdeps.get(crate, ()):
                selected.add(rdep)
                todo_r.append(rdep)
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


def mutants(text):
    """Every mutant the list declares, as the tuple of all its arguments, in order, as bash reads
    it: the list runs with a `mutate` that only prints. Used to count and check mutants only; a
    change to the list is never read as harmless (any change to the script runs every mutant)."""
    _, body, _ = split_script(text)
    printer = "mutate() { printf 'M'; printf '\\037%s' \"$@\"; printf '\\036'; }\n"
    out = subprocess.run(["bash", "-s"], input=printer + body, cwd=REPO, check=True, capture_output=True, text=True).stdout
    return [tuple(r.split("\x1f")[1:]) for r in out.split("\x1e")[:-1] if r.startswith("M")]


def mutant_files(text):
    return [m[0] for m in mutants(text)]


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
    # A chain (cli -> mcp -> store -> core, cli -> view -> store, mcp -> view), so forward and
    # reverse dependencies are reached only by walking.
    deps = {"crates/core": [], "crates/store": ["crates/core"], "crates/mcp": ["crates/store", "crates/view"],
            "crates/view": ["crates/store"], "crates/cli": ["crates/mcp", "crates/view"]}
    ok = lambda path, status="M": (path, status)  # noqa: E731
    wide = "crates/cli/ crates/core/ crates/mcp/ crates/store/ crates/view/ scripts/"
    view_rdeps = "crates/cli/ crates/mcp/ crates/view/"
    view_pin = "crates/cli/ crates/core/ crates/mcp/ crates/store/ crates/view/ scripts/"
    cases = [
        ([ok("crates/store/src/paths.rs")], "crates/store/"),
        ([ok("crates/cli/tests/new_target.rs", "A")], "crates/cli/"),
        ([ok("crates/cli/tests/standalone.rs")], wide),
        ([ok("crates/cli/tests/gone.rs", "D")], wide),
        ([ok("crates/cli/tests/common/mod.rs", "A")], wide),
        ([ok("README.md"), ok("docs/x.md"), ok(".github/workflows/release.yml")], "none"),
        ([ok("crates/view/src/a.rs"), ok("AGENTS.md")], "crates/view/"),
        # Asset paths scope to the owning crate plus its transitive reverse workspace dependents.
        ([ok("crates/view/assets/view.css")], view_rdeps),
        ([ok("crates/view/assets/web.css")], view_rdeps),
        ([ok("crates/view/assets/new.css", "A")], view_rdeps),
        ([ok("crates/view/assets/old.css", "D")], view_rdeps),
        ([ok("crates/view/assets/view.css"), ok("crates/view/src/render.rs")], view_rdeps),
        ([ok("crates/view/assets/view.css"), ok("crates/core/src/ask.rs")], "crates/cli/ crates/core/ crates/mcp/ crates/view/"),
        # A test pin inside assets/ also runs workspace dependencies and scripts/.
        ([ok("crates/view/assets/bridge.js.sha256")], view_pin),
        # Negative cases: manifests, build scripts, non-asset crate subdirs, workflows, scripts, unknown paths still run all.
        ([ok("scripts/mutation-check.sh")], "all"),
        ([ok(".github/workflows/ci.yml")], "all"),
        ([ok("Cargo.lock")], "all"),
        ([ok("crates/store/Cargo.toml")], "all"),
        ([ok("crates/view/Cargo.toml")], "all"),
        ([ok("crates/cli/build.rs")], "all"),
        ([ok("crates/view/build.rs")], "all"),
        ([ok("crates/view/bridge/src/bridge.ts")], "all"),
        ([ok("crates/flow/flows/verify.yaml")], "all"),
        ([ok("agents/verifier.agent.yaml")], "all"),
        ([ok("crates/store/src/a.rs"), ok("fixtures/x.yaml")], "all"),
        ([ok("crates/unknown/src/a.rs")], "all"),
        ([ok("crates/unknown/assets/view.css")], "all"),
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
    asset = [ok("crates/view/assets/view.css")]
    if set(scope_of(asset, deps).split()) - set(scope_of(asset + [ok("crates/mcp/src/a.rs")], deps).split()):
        print("FAIL adding a path beside an asset removed a crate from the scope"); failed += 1
    # Live workspace invariant: no crate outside <x> reads <x>/assets/ directly from disk.
    live_deps = workspace_deps()
    cross_asset = []
    for crate_dir in sorted(live_deps):
        assets_dir = REPO / crate_dir / "assets"
        if not assets_dir.is_dir():
            continue
        needle = f"{Path(crate_dir).name}/assets/"
        for other_dir in sorted(live_deps):
            if other_dir == crate_dir:
                continue
            for p in (REPO / other_dir).rglob("*.rs"):
                if needle in p.read_text(errors="ignore"):
                    cross_asset.append(f"{p.relative_to(REPO)} references {needle}")
    if cross_asset:
        print(f"FAIL cross-crate direct asset reads break asset scoping: {cross_asset}"); failed += 1
    head = "set -e\nfailed=0\nmutate() { # the real one\n  local file=$1\n  echo run\n}\n"
    tail = 'echo "mutation  done"\nexit $failed\n'
    old = head + "store=crates/store/src/lib.rs\nmutate $store 'a' 'b'\nmutate crates/flow/src/x.rs 'c' 'd' 'stack overflow'\n" + tail
    checks = [
        (mutant_files(old), ["crates/store/src/lib.rs", "crates/flow/src/x.rs"], "the list is read as bash reads it"),
        (mutants(old)[1], ("crates/flow/src/x.rs", "c", "d", "stack overflow"), "a mutant keeps every argument"),
        (scope_of([ok(MUTATION_CHECK)], deps), "all", "any change to the mutation script runs all"),
        (scope_of([ok(MUTATION_CHECK), ok("crates/core/src/a.rs")], deps), "all", "with other changes too"),
        (pack_for("crates/store/", ["crates/store/a"] * 700, 56), 13, "the pack grows past 56 shards' worth"),
        (pack_for("crates/cli/", [], 56), PER_SHARD, "the pack is at least PER_SHARD"),
        (pack_for("all", [], 56), 0, "the full list deals i mod N"),
    ]
    for got, want, what in checks:
        if got != want:
            print(f"FAIL {what}: {got!r}, want {want!r}"); failed += 1
    # The real list: every mutant names a file that exists.
    real = mutant_files((REPO / MUTATION_CHECK).read_text())
    unknown = sorted({f for f in real if not (REPO / f).is_file()})
    if not real or unknown:
        print(f"FAIL mutants name files that do not resolve: {unknown[:5]} of {len(real)}"); failed += 1
    total = len(cases) + 3 + len(checks) + 1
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
    base = git("merge-base", a.base, "HEAD").strip()
    scope = scope_of(changed_files(base), workspace_deps())
    pack = pack_for(scope, mutant_files((REPO / MUTATION_CHECK).read_text()), a.shards)
    print(f"MUTANT_SCOPE={scope}")
    print(f"MUTANT_PACK={pack}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
