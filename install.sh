#!/bin/sh
# Build zlib-curtail's C library and install it as zlib 1.3.1, with the file layout C zlib's own install uses:
#   Linux: libz.so.1.3.1, with libz.so.1 (the SONAME) and libz.so links
#   macOS: libz.1.3.1.dylib, with libz.1.dylib (the install name) and libz.dylib links
# plus zlib.h, zconf.h and a zlib.pc for pkg-config.
#
# Usage: ./install.sh [PREFIX]          PREFIX defaults to /usr/local
# Environment: DESTDIR (staged installs), LIBDIR, INCLUDEDIR, CARGO_TARGET_DIR, CARGO (default cargo),
#   STRIP=no to keep the debug information (line tables) in the installed library,
#   BUILD=no to install what an earlier run (or cargo build --release --lib -p libz-curtail) built, as when
#   installing with sudo after building as yourself.
# Relative paths are taken from the directory the script is run in.
set -eu
absolute() { case $1 in /* | '') echo "$1" ;; *) echo "$PWD/$1" ;; esac; }
PREFIX=$(absolute "${1:-${PREFIX:-/usr/local}}")
LIBDIR=$(absolute "${LIBDIR:-$PREFIX/lib}")
INCLUDEDIR=$(absolute "${INCLUDEDIR:-$PREFIX/include}")
DESTDIR=$(absolute "${DESTDIR:-}")
cd "$(dirname "$0")"

[ "${BUILD:-yes}" = no ] || ${CARGO:-cargo} build --release --lib -p libz-curtail
OUT=${CARGO_TARGET_DIR:-target}/release
D=$DESTDIR$LIBDIR
install -d "$D/pkgconfig" "$DESTDIR$INCLUDEDIR"

case $(uname -s) in
Darwin)
  install -m 755 "$OUT/libz.dylib" "$D/libz.1.3.1.dylib"
  [ "${STRIP:-yes}" = no ] || strip -x "$D/libz.1.3.1.dylib"
  # Programs record the install name and load the library from there, as with C zlib's install.
  install_name_tool -id "$LIBDIR/libz.1.dylib" "$D/libz.1.3.1.dylib"
  codesign --force --sign - "$D/libz.1.3.1.dylib"
  ln -sf libz.1.3.1.dylib "$D/libz.1.dylib"
  ln -sf libz.1.dylib "$D/libz.dylib"
  ;;
*)
  install -m 755 "$OUT/libz.so" "$D/libz.so.1.3.1"
  [ "${STRIP:-yes}" = no ] || strip --strip-unneeded "$D/libz.so.1.3.1"
  ln -sf libz.so.1.3.1 "$D/libz.so.1"
  ln -sf libz.so.1 "$D/libz.so"
  ;;
esac

install -m 644 include/zlib.h include/zconf.h "$DESTDIR$INCLUDEDIR/"
cat > "$D/pkgconfig/zlib.pc" <<EOF
prefix=$PREFIX
exec_prefix=\${prefix}
libdir=$LIBDIR
sharedlibdir=\${libdir}
includedir=$INCLUDEDIR

Name: zlib
Description: zlib compression library (zlib-curtail)
Version: 1.3.1

Requires:
Libs: -L\${libdir} -L\${sharedlibdir} -lz
Cflags: -I\${includedir}
EOF
echo "installed zlib-curtail 1.3.1 in $DESTDIR$PREFIX"
