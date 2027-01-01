#!/usr/bin/env python3
"""Which mutants a pull request runs (BRO-4350).

A mutant's verdict changes only when the guarded code or the tests that kill it change. A pull
request therefore runs:

- the mutants of each crate whose `src/` or `tests/` it changes;
- for an audited runtime asset in `AUDITED_ASSETS` (currently the CSS, JS, and icon assets under
  `crates/view/assets/` compiled into `crates/view/src/page.rs` and verified by `--selftest` not
  to be read directly by any crate's `tests/`), the mutants of that crate and every transitive
  reverse workspace dependent; any unlisted asset (including `bridge.js`, `bridge.js.sha256`,
  test fixtures, new assets, or another crate's `assets/` folder) falls back to `all`;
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
import tempfile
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
# Audited runtime assets compiled into their owning crate's src/ and never read directly by any
# crate's tests/ (verified by selftest). Any unlisted asset (including bridge.js.sha256, test
# fixtures, new asset files, or other crates' assets/) falls back to `all`.
AUDITED_ASSETS = {
    "crates/view": frozenset({
        "crates/view/assets/view.css",
        "crates/view/assets/web.css",
        "crates/view/assets/flows.css",
        "crates/view/assets/health.css",
        "crates/view/assets/today.css",
        "crates/view/assets/live.js",
        "crates/view/assets/navigation.js",
        "crates/view/assets/owner.js",
        "crates/view/assets/icon-180.png",
        "crates/view/assets/icon-192.png",
        "crates/view/assets/icon-512.png",
    }),
}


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
        elif path in AUDITED_ASSETS.get(crate, ()):
            crates.add(crate)
            asset_crates.add(crate)
        else:
            return "all"  # a manifest, a build script, unaudited assets, flows, bridge source: fail closed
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


INCLUDE_MACRO_RE = re.compile(r"\binclude_(?:str|bytes)\s*!\s*[\(\[\{]")
INCLUDE_LITERAL_RE = re.compile(
    r'\binclude_(?:str|bytes)\s*!\s*(?:\(\s*"([^"\\]*)"\s*\)|\[\s*"([^"\\]*)"\s*\]|\{\s*"([^"\\]*)"\s*\})'
)
ASSETS_COMPONENT_RE = re.compile(r"(?:^|[/\\])assets(?:[/\\]|$)")


def _decode_rust_string(body):
    """Decode Rust normal/byte/c string escapes to their runtime text value."""
    simple = {"n": "\n", "r": "\r", "t": "\t", "\\": "\\", "0": "\0", "'": "'", '"': '"'}
    out = []
    i = 0
    n = len(body)
    while i < n:
        ch = body[i]
        if ch != "\\" or i + 1 >= n:
            out.append(ch)
            i += 1
            continue
        nxt = body[i + 1]
        if nxt in simple:
            out.append(simple[nxt])
            i += 2
        elif nxt == "\n" or (nxt == "\r" and i + 2 < n and body[i + 2] == "\n"):
            # Rust string line continuation: `\` + newline + following horizontal/vertical whitespace.
            i += 3 if nxt == "\r" else 2
            while i < n and body[i] in (" ", "\t", "\n", "\r"):
                i += 1
        elif nxt == "x" and i + 3 < n:
            hex_part = body[i + 2 : i + 4]
            try:
                out.append(chr(int(hex_part, 16)))
                i += 4
            except ValueError:
                out.append(body[i : i + 2])
                i += 2
        elif nxt == "u" and i + 2 < n and body[i + 2] == "{":
            end = body.find("}", i + 3)
            if end != -1:
                hex_part = body[i + 3 : end].replace("_", "")
                try:
                    out.append(chr(int(hex_part, 16)))
                    i = end + 1
                    continue
                except ValueError:
                    pass
            out.append(body[i : i + 2])
            i += 2
        else:
            out.append(body[i : i + 2])
            i += 2
    return "".join(out)


def _iter_rust_string_values(src):
    """Yield decoded string values for every Rust string/raw/byte/c-string literal in comment-stripped `src`."""
    i = 0
    n = len(src)
    while i < n:
        ch = src[i]
        # Raw string literal: r"...", r#"..."#, br"...", br#"..."#, cr"...", cr#"..."#
        if ch in ("r", "b", "c"):
            j = i
            if ch in ("b", "c") and j + 1 < n and src[j + 1] == "r":
                j += 1
            if src[j] == "r" and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
                k = j + 1
                while k < n and src[k] == "#":
                    k += 1
                if k < n and src[k] == '"':
                    hashes = k - (j + 1)
                    end_delim = '"' + ("#" * hashes)
                    end_idx = src.find(end_delim, k + 1)
                    if end_idx == -1:
                        yield src[k + 1 :]
                        return
                    yield src[k + 1 : end_idx]
                    i = end_idx + len(end_delim)
                    continue
        # Char / byte-char literal
        if ch == "'" or (ch == "b" and i + 1 < n and src[i + 1] == "'" and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))):
            q = i + 1 if ch == "b" else i
            if q + 2 < n and src[q + 1] == "\\":
                end_q = src.find("'", q + 3, min(n, q + 14))
                if end_q != -1 and "\n" not in src[q : end_q + 1]:
                    i = end_q + 1
                    continue
            elif q + 2 < n and src[q + 1] != "'" and src[q + 1] != "\n" and src[q + 2] == "'":
                i = q + 3
                continue
        # Normal / byte / c string literal
        if ch == '"' or (ch in ("b", "c") and i + 1 < n and src[i + 1] == '"' and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))):
            if ch != '"':
                i += 1
            start = i + 1
            i = start
            while i < n:
                if src[i] == "\\":
                    i += 2
                    continue
                if src[i] == '"':
                    yield _decode_rust_string(src[start:i])
                    i += 1
                    break
                i += 1
            else:
                yield _decode_rust_string(src[start:])
            continue
        i += 1


def _strip_rust_comments(src):
    """Strip Rust `//` and nested `/* ... */` comments while preserving string/raw-string literals."""
    out = []
    i = 0
    n = len(src)
    while i < n:
        ch = src[i]
        # Line comment
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            out.append(" ")
            i += 2
            while i < n and src[i] != "\n":
                i += 1
            continue
        # Nested block comment
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            out.append(" ")
            i += 2
            depth = 1
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        # Raw string literal: r"...", r#"..."#, br"...", br#"..."#, cr"...", cr#"..."#
        if ch in ("r", "b", "c"):
            j = i
            if ch in ("b", "c") and j + 1 < n and src[j + 1] == "r":
                j += 1
            if src[j] == "r" and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
                k = j + 1
                while k < n and src[k] == "#":
                    k += 1
                if k < n and src[k] == '"':
                    hashes = k - (j + 1)
                    end_delim = '"' + ("#" * hashes)
                    end_idx = src.find(end_delim, k + 1)
                    if end_idx == -1:
                        out.append(src[i:])
                        break
                    out.append(src[i : end_idx + len(end_delim)])
                    i = end_idx + len(end_delim)
                    continue
        # Char / byte-char literal (e.g. '"', '\"', b'"') without confusing lifetimes ('a)
        if ch == "'" or (ch == "b" and i + 1 < n and src[i + 1] == "'" and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))):
            q = i + 1 if ch == "b" else i
            if q + 2 < n and src[q + 1] == "\\":
                end_q = src.find("'", q + 3, min(n, q + 14))
                if end_q != -1 and "\n" not in src[q : end_q + 1]:
                    out.append(src[i : end_q + 1])
                    i = end_q + 1
                    continue
            elif q + 2 < n and src[q + 1] != "'" and src[q + 1] != "\n" and src[q + 2] == "'":
                out.append(src[i : q + 3])
                i = q + 3
                continue
        # Normal / byte / c string literal
        if ch == '"' or (ch in ("b", "c") and i + 1 < n and src[i + 1] == '"' and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))):
            start = i
            if ch != '"':
                i += 1
            i += 1
            while i < n:
                if src[i] == "\\":
                    i += 2
                    continue
                if src[i] == '"':
                    i += 1
                    break
                i += 1
            out.append(src[start:i])
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def _literal_include_path(match):
    return match.group(1) if match.group(1) is not None else (
        match.group(2) if match.group(2) is not None else match.group(3)
    )


def audit_audited_assets(repo, live_deps):
    """Return a list of invariant violations for AUDITED_ASSETS in `repo`.

    Fails closed when any crate uses a non-literal, escaped, or comment-separated unresolvable
    include_str!/include_bytes! (in any Rust macro delimiter `()`, `[]`, `{}`), when an audited
    asset is missing or not embedded by its owning crate's src/, or when any test file
    (including the owning crate's tests/) or any other crate directly reads or joins an audited
    asset path.
    """
    errors = []
    repo = Path(repo).resolve()
    audited_resolved = {}
    for crate_dir, paths in sorted(AUDITED_ASSETS.items()):
        if crate_dir not in live_deps:
            errors.append(f"audited crate {crate_dir} missing from workspace")
            continue
        embedded = set()
        src_dir = repo / crate_dir / "src"
        if src_dir.is_dir():
            for p in src_dir.rglob("*.rs"):
                txt = _strip_rust_comments(p.read_text(errors="ignore"))
                for m in INCLUDE_LITERAL_RE.finditer(txt):
                    embedded.add((p.parent / _literal_include_path(m)).resolve())
        for rel in sorted(paths):
            abs_path = (repo / rel).resolve()
            audited_resolved[abs_path] = (crate_dir, rel)
            if not abs_path.is_file():
                errors.append(f"audited asset missing on disk: {rel}")
            if abs_path not in embedded:
                errors.append(f"audited asset not embedded by {crate_dir}/src/: {rel}")
    audited_names = sorted({Path(rel).name for _, rel in audited_resolved.values()})
    audited_name_path_re = (
        re.compile(r"(?:^|[/\\])(?:" + "|".join(re.escape(name) for name in audited_names) + r")$")
        if audited_names
        else None
    )
    for crate_dir in sorted(live_deps):
        crate_root = repo / crate_dir
        if not crate_root.is_dir():
            continue
        for p in crate_root.rglob("*.rs"):
            rel_p = p.relative_to(repo)
            in_tests = len(rel_p.parts) >= 3 and rel_p.parts[2] == "tests"
            is_owner_src = crate_dir in AUDITED_ASSETS and not in_tests
            txt = _strip_rust_comments(p.read_text(errors="ignore"))
            verified_safe_spans = []
            for m in INCLUDE_MACRO_RE.finditer(txt):
                lit = INCLUDE_LITERAL_RE.match(txt, m.start())
                if not lit:
                    errors.append(f"unresolvable or escaped include macro in {rel_p}")
                    continue
                target = (p.parent / _literal_include_path(lit)).resolve()
                if target in audited_resolved:
                    owner_dir, asset_rel = audited_resolved[target]
                    if in_tests or crate_dir != owner_dir:
                        errors.append(f"direct include of audited asset {asset_rel} in {rel_p}")
                else:
                    verified_safe_spans.append((lit.start(), lit.end()))
            if not is_owner_src:
                # Mask only verified non-audited include_str!/include_bytes! literal spans
                # (e.g. `include_str!("../assets/bridge.js.sha256")`), then decode every remaining
                # Rust string literal and fail closed on any `assets` path component (including
                # terminal `../view/assets`) or bare/relative audited asset filename path.
                masked = txt
                for s, e in reversed(verified_safe_spans):
                    masked = masked[:s] + " " + masked[e:]
                for lit_val in _iter_rust_string_values(masked):
                    if ASSETS_COMPONENT_RE.search(lit_val):
                        errors.append(f"direct assets path reference outside owner src: {rel_p} -> {lit_val!r}")
                        continue
                    if audited_name_path_re is not None and audited_name_path_re.search(lit_val):
                        # Allow HTTP route literals like `"/icon-192.png"` (no parent dir, leading `/`).
                        if lit_val.startswith("/") and lit_val.count("/") == 1:
                            continue
                        errors.append(f"direct audited asset filename literal outside owner src: {rel_p} -> {lit_val!r}")
    return errors


def selftest():
    # A chain (cli -> mcp -> store -> core, cli -> view -> store, mcp -> view), so forward and
    # reverse dependencies are reached only by walking.
    deps = {"crates/core": [], "crates/store": ["crates/core"], "crates/mcp": ["crates/store", "crates/view"],
            "crates/view": ["crates/store"], "crates/cli": ["crates/mcp", "crates/view"]}
    ok = lambda path, status="M": (path, status)  # noqa: E731
    wide = "crates/cli/ crates/core/ crates/mcp/ crates/store/ crates/view/ scripts/"
    view_rdeps = "crates/cli/ crates/mcp/ crates/view/"
    cases = [
        ([ok("crates/store/src/paths.rs")], "crates/store/"),
        ([ok("crates/cli/tests/new_target.rs", "A")], "crates/cli/"),
        ([ok("crates/cli/tests/standalone.rs")], wide),
        ([ok("crates/cli/tests/gone.rs", "D")], wide),
        ([ok("crates/cli/tests/common/mod.rs", "A")], wide),
        ([ok("README.md"), ok("docs/x.md"), ok(".github/workflows/release.yml")], "none"),
        ([ok("crates/view/src/a.rs"), ok("AGENTS.md")], "crates/view/"),
        # Audited view runtime assets scope to crates/view plus transitive reverse dependents.
        ([ok("crates/view/assets/view.css")], view_rdeps),
        ([ok("crates/view/assets/web.css")], view_rdeps),
        ([ok("crates/view/assets/owner.js")], view_rdeps),
        ([ok("crates/view/assets/icon-192.png")], view_rdeps),
        ([ok("crates/view/assets/view.css", "D")], view_rdeps),
        ([ok("crates/view/assets/view.css"), ok("crates/view/src/render.rs")], view_rdeps),
        ([ok("crates/view/assets/view.css"), ok("crates/core/src/ask.rs")], "crates/cli/ crates/core/ crates/mcp/ crates/view/"),
        # Unaudited assets, test pins, new asset files, and other crates' assets fall back to all.
        ([ok("crates/view/assets/bridge.js.sha256")], "all"),
        ([ok("crates/view/assets/bridge.js")], "all"),
        ([ok("crates/view/assets/expected.json")], "all"),
        ([ok("crates/view/assets/new.css", "A")], "all"),
        ([ok("crates/store/assets/expected.json")], "all"),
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
    # Live workspace invariant over every crate (including the owning crate's tests/), plus
    # negative probe tests proving split-literal include_str!(concat!(...)) and literal reads fail.
    live_deps = workspace_deps()
    asset_errors = audit_audited_assets(REPO, live_deps)
    if asset_errors:
        print(f"FAIL audited asset invariant broken: {asset_errors}"); failed += 1
    probe_checks = [
        ("crates/view/tests/probe.rs", 'const _: &str = include_str!(concat!("../assets/", "view.css"));', "owning-crate paren concat! probe"),
        ("crates/core/tests/probe.rs", 'const _: &str = include_str!(concat!("../../view/", "assets/", "view.css"));', "cross-crate paren concat! probe"),
        ("crates/view/tests/probe.rs", 'const _: &str = include_str![concat!("../assets/", "view.css")];', "owning-crate bracket concat! probe"),
        ("crates/core/tests/probe.rs", 'const _: &[u8] = include_bytes!{concat!("../../view/", "assets/", "view.css")};', "cross-crate brace concat! probe"),
        ("crates/view/tests/probe.rs", 'const _: &str = include_str!("../ass\\x65ts/view.css");', "owning-crate escaped literal probe"),
        ("crates/view/tests/probe.rs", 'const _: &str = include_str! /* fixture */ (concat!("../assets/", "view.css"));', "comment-separated concat! probe"),
        ("crates/view/tests/probe.rs", 'const _: &str = include_str /* a */ ! /* b */ ("../assets/view.css");', "comment-separated literal probe"),
        ("crates/view/tests/probe.rs", 'fn t() { let _ = std::fs::read_to_string(std::path::Path::new("assets").join("view.css")); }', "joined assets/view.css path probe"),
        ("crates/core/tests/probe.rs", 'fn t() { let _ = std::fs::read_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../view/assets")); }', "cross-crate terminal ../view/assets dir probe"),
        ("crates/core/tests/probe.rs", 'fn t() { let _ = std::fs::read_to_string("../view/ass\\x65ts/vi\\x65w.css"); }', "cross-crate hex-escaped runtime read probe"),
        ("crates/core/tests/probe.rs", 'fn t() { let _ = std::fs::read_to_string("vi\\u{65}w.css"); }', "cross-crate unicode-escaped asset name probe"),
        ("crates/core/tests/probe.rs", 'fn t() { let _ = std::fs::read_dir(r#"../view/assets"#); }', "cross-crate raw-string assets dir probe"),
        ("crates/view/tests/probe.rs", 'fn t(d: &std::path::Path) { let _ = std::fs::read_to_string(d.join("view.css")); }', "bare audited asset join probe"),
        ("crates/view/tests/probe.rs", 'const _: &str = include_str!("../assets/view.css");', "owning-crate literal probe"),
    ]
    for probe_rel, probe_src, label in probe_checks:
        with tempfile.TemporaryDirectory() as tmp:
            troot = Path(tmp)
            # Minimal clean fixture embedding every audited view asset from crates/view/src/page.rs.
            (troot / "crates/view/src").mkdir(parents=True)
            (troot / "crates/view/assets").mkdir(parents=True)
            (troot / "crates/core/src").mkdir(parents=True)
            inc_lines = []
            for rel in sorted(AUDITED_ASSETS["crates/view"]):
                (troot / rel).write_bytes(b"ok")
                inc_lines.append(f'const _: &[u8] = include_bytes!("../assets/{Path(rel).name}");')
            (troot / "crates/view/src/page.rs").write_text("\n".join(inc_lines) + "\n")
            mini_deps = {"crates/view": [], "crates/core": []}
            if audit_audited_assets(troot, mini_deps):
                print(f"FAIL clean fixture for {label} unexpectedly failed"); failed += 1
            ppath = troot / probe_rel
            ppath.parent.mkdir(parents=True, exist_ok=True)
            ppath.write_text(probe_src + "\n")
            if not audit_audited_assets(troot, mini_deps):
                print(f"FAIL {label} was not caught by audit_audited_assets"); failed += 1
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
    total = len(cases) + 3 + len(probe_checks) + len(checks) + 1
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
