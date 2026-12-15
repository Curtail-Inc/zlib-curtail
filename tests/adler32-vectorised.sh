#!/bin/sh
# Check that a built zlib-curtail library computes Adler-32 with vector instructions: SSE2 or wider on
# x86_64, NEON on 64-bit ARM. Correct checksums cannot show this, since scalar code gives the same
# result, about three times slower on baseline x86_64. The check reads the disassembly of every
# function whose name contains adler32 and counts packed integer arithmetic on vector registers.
#
# It needs the library's local symbols, so run it on the unstripped build, before install.sh strips it:
#   cargo build --release --lib -p libz-curtail
#   tests/adler32-vectorised.sh target/release/libz.so   (libz.dylib on macOS)
set -eu

lib=${1:?usage: $0 path/to/libz.so}
disassembly=$(objdump -d -C --no-show-raw-insn "$lib")

case $(printf '%s\n' "$disassembly" | grep -m1 'file format') in
    *x86-64*) packed='[[:space:]]p(add|madd|mul|sad|sub)[a-z]*[[:space:]].*%[xy]mm' ;;
    # GNU objdump writes NEON as "add v0.4s, ...", Apple's objdump as "add.4s v0, ...".
    *aarch64* | *arm64*) packed='[[:space:]](u|s)?(add|adalp|addl|addw|mla|mlal|mul|mull)[.a-z0-9]*[[:space:]]+v[0-9]+' ;;
    *)
        echo "FAIL: $lib is neither x86_64 nor 64-bit ARM" >&2
        exit 1
        ;;
esac

# Function headers look like "0000000000012340 <adler32_z>:"; a body runs to the next blank line.
bodies=$(printf '%s\n' "$disassembly" | awk '/^[0-9a-f]+ <.*adler32.*>:$/ { inside = 1 } /^$/ { inside = 0 } inside { print }')
if ! printf '%s\n' "$bodies" | grep -q '^[0-9a-f]* <zlib_curtail_core::adler32::'; then
    echo "FAIL: $lib has no zlib_curtail_core::adler32 symbols; give the unstripped build" >&2
    exit 1
fi

count=$(printf '%s\n' "$bodies" | grep -cE "$packed" || true)
if [ "$count" -eq 0 ]; then
    echo "FAIL: Adler-32 in $lib has no packed integer arithmetic; its block sum is scalar" >&2
    exit 1
fi
echo "ok: Adler-32 in $lib uses $count packed integer instructions"
