#!/bin/sh
# Check that a zlib-curtail library exports exactly zlib 1.3.1's functions: on Linux each with zlib.map's
# symbol version, on macOS (no symbol versions) by name. tests/exports.txt is the list exported by
# zlib 1.3.1's own libz.so.1.3.1.
#
# Usage: tests/exports.sh LIBRARY       e.g. tests/exports.sh target/release/libz.so
set -eu
LIB=${1:?usage: $0 LIBRARY}
HERE=$(cd "$(dirname "$0")" && pwd)
W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
case $(uname -s) in
Darwin)
  sed 's/@.*//' "$HERE/exports.txt" | LC_ALL=C sort > "$W/expected"
  nm -gU "$LIB" | awk '$2 ~ /^[TtSsDd]$/ {print substr($3, 2)}' | LC_ALL=C sort > "$W/actual" ;;
*)
  LC_ALL=C sort "$HERE/exports.txt" > "$W/expected"
  # Functions only; the version-node symbols (ZLIB_1.2.0, ...) are absolute symbols, as in zlib's library.
  nm -D --defined-only "$LIB" | awk '$2 == "T" {print $3}' | LC_ALL=C sort > "$W/actual" ;;
esac
if diff "$W/expected" "$W/actual" > "$W/diff"; then
  echo "exports: ok, zlib 1.3.1's $(wc -l < "$W/expected" | tr -d ' ') functions and nothing else"
else
  echo "exports: FAILED (< zlib 1.3.1 only, > $LIB only)"; cat "$W/diff"; exit 1
fi
