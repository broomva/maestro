#!/usr/bin/env bash
# scripts/no-private-names.sh: the public tree names no private client (BRO-4317).
#
# Ported from bstack's tests/no-private-names.test.sh (BRO-4316, v0.57.0), with the same
# hashes. Maestro ships public release archives and is listed on a public catalog. Private names exist here only as SHA-256 hashes, in no reversible
# form:
#   - names: every window of each line's letters and digits (lower-cased, all else
#     dropped) whose length matches a banned name is hashed, so a name inside a
#     longer identifier is found;
#   - ticket keys: every "<2-5 letters>-<digits>" or "<letters>_<digits>" is found and
#     its prefix hashed.
# File paths are checked as well as contents, in every tracked file. The self-test
# plants a synthetic name and prefix and passes their hashes in NPN_EXTRA.
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PASS=0; FAIL=0
pass() { echo "  [ok] $1"; PASS=$((PASS + 1)); }
fail() { echo "  [FAIL] $1"; FAIL=$((FAIL + 1)); }

echo "no-private-names (BRO-4317)"

scan() {  # scan ROOT: print "file:line" (line 0 = the path) for every private token
    python3 -I - "$1" <<'EOF'
import hashlib, multiprocessing, os, re, subprocess, sys
root = sys.argv[1]
NAMES = {
    bytes.fromhex("8adb0ce65bdb70c8e4b2b10c6c555e065fe0331397c401c1289d8de01dd2dcc5"),
    bytes.fromhex("8706ff9b22db1ac592bc517f713f04db7a63e9e63d816de90fb8dff26a8e9a3b"),
    bytes.fromhex("6dab176d10b528909aa53504c15fb0640bfe4cbc2e48f940fc795cf733a8467d"),
}
PREFIXES = {bytes.fromhex("06ba2682508e23472748ecb0eb30e48bd75544cff944139f1267829622757612")}
for item in filter(None, os.environ.get("NPN_EXTRA", "").split(",")):
    kind, digest = item.split(":")
    (NAMES if kind == "name" else PREFIXES).add(bytes.fromhex(digest))
LENGTHS = range(3, 17)
NON_ALNUM = re.compile(rb"[^a-z0-9]+")
TICKET = re.compile(r"([a-z]{2,5})[-_][0-9]+", re.I)
SEEN_CAP = 250_000


def _scan_bucket(rels):
    sha256 = hashlib.sha256
    names = NAMES
    prefixes = PREFIXES
    lengths = LENGTHS
    non_alnum = NON_ALNUM
    ticket = TICKET
    seen_ok = set()
    hits = []

    def private(line):
        flat = non_alnum.sub(b"", line.lower().encode("utf-8"))
        L = len(flat)
        if L >= 3:
            if len(seen_ok) > SEEN_CAP:
                seen_ok.clear()
            for n in lengths:
                if n > L:
                    break
                for i in range(L - n + 1):
                    sub = flat[i : i + n]
                    if sub not in seen_ok:
                        if sha256(sub).digest() in names:
                            return True
                        seen_ok.add(sub)
        for m in ticket.finditer(line):
            g = m.group(1).lower().encode("ascii")
            for k in range(2, len(g) + 1):
                if sha256(g[-k:]).digest() in prefixes:
                    return True
        return False

    for rel in rels:
        if private(rel):
            hits.append((rel, 0))
        try:
            with open(f"{root}/{rel}", encoding="utf-8") as fh:
                text = fh.read()
        except (OSError, UnicodeDecodeError):
            continue
        for n, line in enumerate(text.splitlines(), 1):
            if private(line):
                hits.append((rel, n))
    return hits


files = [
    rel.decode()
    for rel in subprocess.run(["git", "-C", root, "ls-files", "-z"], capture_output=True, check=True).stdout.split(b"\0")
    if rel
]
workers = min(os.cpu_count() or 1, 8, len(files))
if workers > 1 and len(files) >= 16 and "fork" in multiprocessing.get_all_start_methods():
    sized = sorted(
        ((os.path.getsize(f"{root}/{rel}") if os.path.isfile(f"{root}/{rel}") else 0, rel) for rel in files),
        reverse=True,
    )
    buckets = [[] for _ in range(workers)]
    loads = [0] * workers
    for sz, rel in sized:
        idx = min(range(workers), key=loads.__getitem__)
        buckets[idx].append(rel)
        loads[idx] += sz
    ctx = multiprocessing.get_context("fork")
    with ctx.Pool(workers) as pool:
        hits = [h for part in pool.map(_scan_bucket, buckets) for h in part]
    hits.sort()
else:
    hits = _scan_bucket(files)

for rel, lineno in hits:
    print(f"{rel}:{lineno}")
EOF
}

hits="$(scan "$REPO")"; rc=$?
if [ "$rc" -ne 0 ]; then fail "the scan itself failed (exit $rc)"
elif [ -z "$hits" ]; then pass "no private client name or ticket key in the shipped tree"
else fail "private names found:"; echo "$hits" | sed 's/^/      /'; fi

# The check must be able to fail, on each rule separately, with synthetic tokens:
# a name inside a camelCase identifier, a ticket key with '_' and a prefix glued on,
# and a name in a file path.
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
git -C "$T" init -q
echo "see myExampleClientRepo here" > "$T/name.md"
echo "branch myEXA_42 here" > "$T/ticket.md"
echo "clean contents" > "$T/notes-exampleclient.md"
echo "nothing to see" > "$T/clean.md"
# Reach 16 tracked files so the self-test exercises the parallel worker path too.
for i in 1 2 3 4 5 6 7 8 9 10 11 12; do
    echo "clean fixture $i" > "$T/clean-$i.md"
done
git -C "$T" add -A
export NPN_EXTRA="name:1d27fdce5f127c274f224a7fd3ce96fb3bd25d2eb71cb1d346f836827cfea43e,prefix:4968d0cf3b24d26d1d37f6f9a34aa0aa8ce76a5ca80fe9b63d7e7ca51c884417"
found="$(scan "$T" | sort | tr '\n' ' ')"; rc=$?
unset NPN_EXTRA
if [ "$rc" -eq 0 ] && [ "$found" = "name.md:1 notes-exampleclient.md:0 ticket.md:1 " ]; then
    pass "a planted name, ticket key and file path are each found; a clean file is not"
else fail "planted: expected 'name.md:1 notes-exampleclient.md:0 ticket.md:1', got '$found' (exit $rc)"; fi

echo "no-private-names: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
