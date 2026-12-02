#!/usr/bin/env bash
# sync_spkm.sh — copy the essential .mt core sources from a standalone
# SPID3R Package Manager checkout into this repository's spkm/ directory.
#
# Usage:
#   bash tools/release/sync_spkm.sh "/path/to/SPID3R Package Manager"
set -eu

if [ "$#" -ne 1 ] || [ ! -d "$1/src" ]; then
  echo "usage: sync_spkm.sh <path-to-SPID3R-Package-Manager-repo>" >&2
  exit 2
fi

SRC="$1"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DST="$ROOT/spkm"

mkdir -p "$DST/src" "$DST/tests"
for f in "$SRC"/src/*.mt; do
  base="$(basename "$f")"
  case "$base" in
    main.mt) continue ;;
  esac
  cp -f "$f" "$DST/src/$base"
done
if [ -f "$SRC/tests/test_spkm.mt" ]; then
  cp -f "$SRC/tests/test_spkm.mt" "$DST/tests/test_spkm.mt"
fi
if [ -f "$SRC/spider.toml" ]; then
  cp -f "$SRC/spider.toml" "$DST/spider.toml"
fi

echo "Synced spkm sources from '$SRC' into '$DST'."
echo "Note: review git diff spkm/ to keep cross-platform launcher refinements intact."
