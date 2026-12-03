#!/bin/sh
# Install maestro from a GitHub release of broomva/maestro (BRO-4317).
#
#   curl -fsSL https://github.com/broomva/maestro/releases/latest/download/install.sh | sh
#
# Picks the build for this machine (macOS or Linux, x86_64 or arm64), checks it against the
# release's SHA256SUMS, and puts `maestro` in MAESTRO_INSTALL_DIR (default ~/.local/bin).
# MAESTRO_VERSION=v0.1.0 installs that release instead of the latest. Nothing else is written.
set -eu

repo=broomva/maestro
dir=${MAESTRO_INSTALL_DIR:-"$HOME/.local/bin"}
version=${MAESTRO_VERSION:-latest}

say() { printf '%s\n' "$*"; }
die() { printf 'maestro install: %s\n' "$*" >&2; exit 1; }

case "$(uname -s)" in
  Darwin) os=apple-darwin ;;
  Linux) os=unknown-linux-musl ;;
  *) die "no build for $(uname -s): build from source with cargo install --git https://github.com/$repo maestro" ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  arm64 | aarch64) arch=aarch64 ;;
  *) die "no build for $(uname -m)" ;;
esac
target=$arch-$os
asset=maestro-$target.tar.gz
if [ -n "${MAESTRO_RELEASE_URL:-}" ]; then
  base=$MAESTRO_RELEASE_URL # a mirror or a local copy of a release's assets
elif [ "$version" = latest ]; then
  base=https://github.com/$repo/releases/latest/download
else
  base=https://github.com/$repo/releases/download/$version
fi

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL "$1" -o "$2"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -q "$1" -O "$2"; }
else
  die "needs curl or wget"
fi
if command -v sha256sum >/dev/null 2>&1; then
  sum() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  sum() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
  die "needs sha256sum or shasum to check the download"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM
say "Downloading $asset ($version)"
fetch "$base/$asset" "$tmp/$asset" || die "could not download $base/$asset"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "could not download $base/SHA256SUMS"
want=$(awk -v a="$asset" '$2 == a || $2 == "*" a { print $1 }' "$tmp/SHA256SUMS")
[ -n "$want" ] || die "SHA256SUMS lists no $asset"
got=$(sum "$tmp/$asset")
[ "$got" = "$want" ] || die "checksum mismatch for $asset: expected $want, got $got"
tar -xzf "$tmp/$asset" -C "$tmp"
[ -f "$tmp/maestro" ] || die "$asset holds no maestro binary"
chmod 755 "$tmp/maestro"
# The new binary runs here before anything is replaced.
version_line=$("$tmp/maestro" --version 2>&1) || die "the downloaded maestro does not run on this machine: $version_line"

mkdir -p "$dir" || die "cannot create $dir"
dest=$dir/maestro
if [ -d "$dest" ] && [ ! -L "$dest" ]; then
  die "$dest is a folder; move it away or set MAESTRO_INSTALL_DIR"
fi
# Copied beside the destination, then renamed over it: the old binary works until the new one is whole.
staged=$dir/.maestro.install.$$
cp "$tmp/maestro" "$staged" || die "cannot write to $dir"
chmod 755 "$staged"
mv -f "$staged" "$dest" || { rm -f "$staged"; die "cannot replace $dest"; }
say "Installed $version_line to $dest"
case ":$PATH:" in
  *":$dir:"*) ;;
  *) say "Add $dir to your PATH to run maestro by name." ;;
esac
say ""
say "Next, in a project folder:"
say "  maestro init                           create the folders Maestro reads"
say "  maestro snapshot                       read them"
say "  claude mcp add maestro -- maestro mcp  serve them to Claude Code"
