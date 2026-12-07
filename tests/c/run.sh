#!/bin/sh
# Check an installed zlib-curtail (or any zlib 1.3.1) from C. tests/c/check.c is built three ways, as C
# projects build against zlib: plainly with -I/-L/-lz, with pkg-config, and with CMake's find_package(ZLIB).
# For each, the script checks that the program loads libz from PREFIX (not another zlib on the system),
# runs it, and compares its output with zlib 1.3.1's on this platform, in tests/c/expected/.
#
# Usage: tests/c/run.sh PREFIX          e.g. after ./install.sh /usr/local: tests/c/run.sh /usr/local
#        UPDATE=1 tests/c/run.sh PREFIX  writes the expected output instead (run it on zlib 1.3.1's install)
# Needs: a C compiler (cc), pkg-config, cmake.
set -eu
P=$(cd "${1:?usage: $0 PREFIX}" && pwd)
HERE=$(cd "$(dirname "$0")" && pwd)
OS=$(uname -s)
EXPECTED=$HERE/expected/$(echo "$OS" | tr A-Z a-z).txt
W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
LIB=$P/lib

# The libz a program loads at run time.
loaded() {
  case $OS in
  Darwin) otool -L "$1" | awk '/libz\./ {print $1}' ;;
  *) ldd "$1" | awk '/libz\.so/ {print $3}' ;;
  esac
}

build() {
  case $1 in
  plain) cc -O1 -I"$P/include" -o "$W/plain" "$HERE/check.c" -L"$LIB" -Wl,-rpath,"$LIB" -lz ;;
  pkg-config)
    PKG_CONFIG_PATH=$LIB/pkgconfig
    export PKG_CONFIG_PATH
    cc -O1 $(pkg-config --cflags zlib) -o "$W/pkg-config" "$HERE/check.c" $(pkg-config --libs zlib) \
      -Wl,-rpath,"$(pkg-config --variable=libdir zlib)" ;;
  cmake)
    cmake -S "$HERE" -B "$W/cmake-build" -DZLIB_ROOT="$P" -DCMAKE_BUILD_TYPE=Release >"$W/cmake.log" 2>&1 ||
      { cat "$W/cmake.log"; return 1; }
    cmake --build "$W/cmake-build" >>"$W/cmake.log" 2>&1 || { cat "$W/cmake.log"; return 1; }
    cp "$W/cmake-build/check" "$W/cmake" ;;
  esac
}

status=0
for how in plain pkg-config cmake; do
  build $how
  lib=$(loaded "$W/$how")
  real=$(cd "$(dirname "$lib")" 2>/dev/null && pwd -P)/$(basename "$lib")
  case $real in
  "$(cd "$LIB" && pwd -P)"/*) ;;
  *) echo "$how: FAILED, loads $lib, not the zlib in $LIB"; status=1; continue ;;
  esac
  (cd "$W" && "./$how" "$W/$how.gz") > "$W/$how.out" || { echo "$how: FAILED, check exited $?"; status=1; }
  if [ "${UPDATE:-}" = 1 ]; then
    cp "$W/$how.out" "$EXPECTED"
    echo "$how: wrote $EXPECTED ($(wc -l < "$EXPECTED") lines)"
  elif diff "$EXPECTED" "$W/$how.out" > "$W/$how.diff"; then
    echo "$how: ok, $(wc -l < "$W/$how.out" | tr -d ' ') lines equal zlib 1.3.1's ($lib)"
  else
    echo "$how: FAILED, output differs from zlib 1.3.1's:"; head -20 "$W/$how.diff"; status=1
  fi
done
exit $status
