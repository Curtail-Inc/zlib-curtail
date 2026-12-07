#!/bin/bash
# Linker wrapper for the cdylib. rustc passes its own anonymous version script, which GNU ld can't
# combine with zlib.map's named versions (ZLIB_1.2.0 ...). When the link carries zlib.map, drop
# rustc's script and keep ours; every other link (build scripts, tests) is passed through unchanged.
# That link also uses GNU ld, as C zlib's build does: rustc defaults to rust-lld on x86_64, which rejects
# zlib.map's local names for C's internals (inflate_fast, zcalloc, ...) that the port doesn't define, and
# doesn't emit the version-node symbols (ZLIB_1.2.0, ...) that C's libz.so exports.
# tests/exports.sh then checks the exported symbols and versions against zlib.map.
args=(); ours=0
for a in "$@"; do case $a in *--version-script=*zlib.map) ours=1;; esac; done
for a in "$@"; do
  if [ $ours = 1 ]; then case $a in *--version-script=*zlib.map) ;; *--version-script=*|-fuse-ld=lld|-B*/gcc-ld) continue;; esac; fi
  args+=("$a")
done
exec cc "${args[@]}"
