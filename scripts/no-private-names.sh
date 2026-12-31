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


def _is_verified_binary(rel, raw):
    ext = os.path.splitext(rel)[1].lower()
    if ext == ".png":
        # Allow genuine PNG headers, plus JFIF/Exif JPEGs saved with a .png suffix.
        return raw.startswith(b"\x89PNG\r\n\x1a\n") or (
            raw.startswith(b"\xff\xd8\xff") and raw[6:10] in (b"JFIF", b"Exif")
        )
    if ext in (".jpg", ".jpeg"):
        return raw.startswith(b"\xff\xd8\xff")
    if ext == ".webp":
        return len(raw) >= 12 and raw[:4] == b"RIFF" and raw[8:12] == b"WEBP"
    if ext == ".gif":
        return raw[:6] in (b"GIF87a", b"GIF89a")
    if ext == ".ico":
        return raw[:4] == b"\x00\x00\x01\x00"
    if ext == ".ttf":
        return raw[:4] in (b"\x00\x01\x00\x00", b"OTTO")
    if ext == ".otf":
        return raw[:4] == b"OTTO"
    if ext == ".woff":
        return raw[:4] == b"wOFF"
    if ext == ".woff2":
        return raw[:4] == b"wOF2"
    return False


def _scan_bucket(rels):
    sha256 = hashlib.sha256
    names = NAMES
    prefixes = PREFIXES
    lengths = LENGTHS
    non_alnum = NON_ALNUM
    ticket = TICKET
    seen_cap = SEEN_CAP
    seen_ok = set()
    peak_seen = 0
    hits = []
    decode_errors = []

    def private(line):
        nonlocal peak_seen
        flat = non_alnum.sub(b"", line.lower().encode("utf-8"))
        L = len(flat)
        if L >= 3:
            for n in lengths:
                if n > L:
                    break
                for i in range(L - n + 1):
                    sub = flat[i : i + n]
                    if sub not in seen_ok:
                        if sha256(sub).digest() in names:
                            return True
                        if len(seen_ok) >= seen_cap:
                            seen_ok.clear()
                        seen_ok.add(sub)
                        if len(seen_ok) > peak_seen:
                            peak_seen = len(seen_ok)
        for m in ticket.finditer(line):
            g = m.group(1).lower()
            for k in range(2, len(g) + 1):
                if sha256(g[-k:].encode("utf-8")).digest() in prefixes:
                    return True
        return False

    for rel in rels:
        if private(rel):
            hits.append((rel, 0))
        # Read every tracked file first so broken symlinks or unreadable paths always fail closed,
        # and scan any UTF-8-decodable text regardless of filename extension.
        with open(f"{root}/{rel}", "rb") as fh:
            raw = fh.read()
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            if _is_verified_binary(rel, raw):
                continue
            # Scan any valid text around bad bytes before failing closed on unreadable text.
            text = raw.decode("utf-8", errors="replace")
            decode_errors.append(rel)
        for n, line in enumerate(text.splitlines(), 1):
            if private(line):
                hits.append((rel, n))
    return hits, decode_errors, peak_seen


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
        results = pool.map(_scan_bucket, buckets)
    hits = sorted(h for part_hits, _, _ in results for h in part_hits)
    decode_errors = sorted(e for _, part_errs, _ in results for e in part_errs)
    peak_seen = max((p for _, _, p in results), default=0)
else:
    hits, decode_errors, peak_seen = _scan_bucket(files)

stats_file = os.environ.get("NPN_STATS_FILE")
if stats_file:
    with open(stats_file, "w", encoding="utf-8") as fh:
        fh.write(f"{peak_seen}\n")

for rel, lineno in hits:
    print(f"{rel}:{lineno}")
if decode_errors:
    for rel in decode_errors:
        print(f"unreadable non-binary file (invalid UTF-8): {rel}", file=sys.stderr)
    sys.exit(2)
EOF
}

hits="$(scan "$REPO")"; rc=$?
if [ "$rc" -ne 0 ]; then fail "the scan itself failed (exit $rc)"
elif [ -z "$hits" ]; then pass "no private client name or ticket key in the shipped tree"
else fail "private names found:"; echo "$hits" | sed 's/^/      /'; fi

# The check must be able to fail, on each rule separately, with synthetic tokens:
# a name inside a camelCase identifier, a ticket key with '_' and a prefix glued on,
# a Unicode ticket token (dotless i matching re.IGNORECASE), an explicit binary file,
# and a name in a file path.
T="$(mktemp -d)"; T_BAD="$(mktemp -d)"; T_ERR="$(mktemp -d)"; T_LONG="$(mktemp -d)"
trap 'rm -rf "$T" "$T_BAD" "$T_ERR" "$T_LONG"' EXIT
git -C "$T" init -q
echo "see myExampleClientRepo here" > "$T/name.md"
echo "branch myEXA_42 here" > "$T/ticket.md"
echo "clean contents" > "$T/notes-exampleclient.md"
echo "unicode ticket ıa-42 stays clean when unbanned" > "$T/unicode.md"
echo "see ExampleClient in plain utf8 png" > "$T/asset.PnG"
echo "nothing to see" > "$T/clean.md"
printf '\x89PNG\r\n\x1a\n\x00\xff' > "$T/real.png"
# Reach 16+ tracked files so the self-test exercises the parallel worker path too.
for i in 1 2 3 4 5 6 7 8 9 10 11; do
    echo "clean fixture $i" > "$T/clean-$i.md"
done
git -C "$T" add -A
export NPN_EXTRA="name:1d27fdce5f127c274f224a7fd3ce96fb3bd25d2eb71cb1d346f836827cfea43e,prefix:4968d0cf3b24d26d1d37f6f9a34aa0aa8ce76a5ca80fe9b63d7e7ca51c884417"
found="$(scan "$T" | sort | tr '\n' ' ')"; rc=$?
unset NPN_EXTRA
if [ "$rc" -eq 0 ] && [ "$found" = "asset.PnG:1 name.md:1 notes-exampleclient.md:0 ticket.md:1 " ]; then
    pass "planted name, ticket, path and UTF-8 asset.PnG are found; Unicode ıa-42, real .png and clean files pass"
else fail "planted: expected 'asset.PnG:1 name.md:1 notes-exampleclient.md:0 ticket.md:1', got '$found' (exit $rc)"; fi

# Verify UTF-8 suffix hashing matches a planted Unicode ticket prefix (sha256("ıa")).
UNI_HASH="$(python3 -c 'import hashlib; print(hashlib.sha256("ıa".encode("utf-8")).hexdigest())')"
export NPN_EXTRA="prefix:$UNI_HASH"
uni_found="$(scan "$T" | sort | tr '\n' ' ')"; uni_rc=$?
unset NPN_EXTRA
if [ "$uni_rc" -eq 0 ] && [ "$uni_found" = "unicode.md:1 " ]; then
    pass "UTF-8 suffix hashing matches a Unicode ticket prefix (ıa-42)"
else fail "unicode ticket: expected 'unicode.md:1', got '$uni_found' (exit $uni_rc)"; fi

# Verify a non-binary file (and a mismatched .PnG starting with ASCII "true") with an invalid
# UTF-8 byte still scans valid text and fails closed.
git -C "$T_BAD" init -q
printf 'see myExampleClientRepo here\n\xff\xfe\n' > "$T_BAD/bad-utf8.txt"
printf 'true ExampleClient\n\xff' > "$T_BAD/asset.PnG"
git -C "$T_BAD" add -A
export NPN_EXTRA="name:1d27fdce5f127c274f224a7fd3ce96fb3bd25d2eb71cb1d346f836827cfea43e"
bad_found="$(scan "$T_BAD" 2>/dev/null | sort | tr '\n' ' ')"; bad_rc=$?
unset NPN_EXTRA
if [ "$bad_rc" -ne 0 ] && [ "$bad_found" = "asset.PnG:1 bad-utf8.txt:1 " ]; then
    pass "invalid UTF-8 in text and mismatched .PnG still scans valid text and fails closed"
else fail "bad-utf8: expected nonzero exit and 'asset.PnG:1 bad-utf8.txt:1', got '$bad_found' (exit $bad_rc)"; fi

# Verify unreadable tracked files (including binary-extension broken symlinks) fail closed.
git -C "$T_ERR" init -q
ln -s /nonexistent-no-private-names-target "$T_ERR/missing.WOFF2"
git -C "$T_ERR" add -A
if scan "$T_ERR" >/dev/null 2>&1; then
    fail "dangling .WOFF2 symlink was silently skipped"
else
    pass "dangling .WOFF2 symlink fails closed"
fi

# Verify a 100,000-char single line detects a planted hit near the end with bounded window cache.
git -C "$T_LONG" init -q
python3 - "$T_LONG/long.txt" <<'PY'
import random, string, sys
rng = random.Random(42)
alphabet = string.ascii_lowercase + string.digits
pad = "".join(rng.choice(alphabet) for _ in range(100_000))
with open(sys.argv[1], "w", encoding="utf-8") as fh:
    fh.write(pad + "ExampleClient" + "tail\n")
PY
git -C "$T_LONG" add -A
export NPN_EXTRA="name:1d27fdce5f127c274f224a7fd3ce96fb3bd25d2eb71cb1d346f836827cfea43e"
export NPN_STATS_FILE="$T_LONG/.peak"
long_found="$(scan "$T_LONG" | tr '\n' ' ')"; long_rc=$?
unset NPN_EXTRA NPN_STATS_FILE
peak_seen="$(cat "$T_LONG/.peak" 2>/dev/null || echo 0)"
if [ "$long_rc" -eq 0 ] && [ "$long_found" = "long.txt:1 " ] && [ "$peak_seen" -gt 0 ] && [ "$peak_seen" -le 250000 ]; then
    pass "100,000-char single line detects a planted hit near the end with peak cache $peak_seen <= 250000"
else fail "long line: expected 'long.txt:1' and 0 < peak <= 250000, got '$long_found' peak=$peak_seen (exit $long_rc)"; fi

echo "no-private-names: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
