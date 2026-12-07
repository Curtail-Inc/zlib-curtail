# Using zlib-curtail from C

zlib-curtail's C library is zlib 1.3.1 at the interface. Use it with zlib's own `zlib.h` (installed by
`install.sh`) and the [zlib manual](https://zlib.net/manual.html). This page lists what "drop-in"
covers and where zlib-curtail differs from a zlib you build from source.

## What is the same

- **Functions and symbols.** zlib-curtail exports all 88 functions of zlib 1.3.1 and nothing else
  (`tests/exports.sh` checks it). On Linux they carry the symbol versions of zlib's `zlib.map`
  (`ZLIB_1.2.0` through `ZLIB_1.2.12`), and the SONAME is `libz.so.1`, so programs linked against any
  zlib 1.x load it. On macOS the library is `libz.1.dylib`, compatibility version 1.0.0 and current
  version 1.3.1, as zlib's own build makes it.
- **Types and layout.** `z_stream`, `gz_header` and `struct gzFile_s` are zlib's, read from
  `zlib.h`. The build checks every field offset and size. The `gzgetc()` macro works as with zlib.
- **Output.** Compressed data is byte-for-byte what zlib 1.3.1 produces for the same input, settings
  and sequence of calls. That holds for every level, window size, memory level, strategy, flush mode,
  dictionary, `deflateParams` change and `deflatePrime`. Programs that compare compressed output with
  stored copies, or that hash it, see the same bytes. That includes the operating system byte of a
  default gzip header, which zlib sets per platform: 19 on Apple platforms, 3 (Unix) elsewhere.
- **Results.** Every function returns what zlib returns, and leaves the same values in the fields
  zlib documents: `next_in`, `avail_in`, `total_in`, `next_out`, `avail_out`, `total_out`, `adler`,
  `data_type` and `msg`. `msg` holds the same text as zlib's. `gzerror` gives the same messages.
- **Version.** `zlibVersion()` returns `"1.3.1"`. `deflateInit_` and the other initialisers check
  the caller's version and `sizeof(z_stream)` as zlib does. `zlibCompileFlags()` returns the value of
  a default zlib 1.3.1 build on a 64-bit system.
- **Memory.** Stream memory comes from the stream's `zalloc` and goes back through its `zfree`, or from
  `malloc`/`free` when they are `Z_NULL`. `compress`, `uncompress` and the `gz*` functions allocate with
  `malloc`. When memory runs out, every function returns what zlib returns then: `Z_MEM_ERROR`, or for
  gz, -1 or 0 with `gzerror` giving "out of memory", or NULL from `gzopen`. It never stops the process.
  When and how often zlib-curtail allocates is its own, as it is not part of zlib's interface, so a refusal
  at the N-th allocation may land at a different point than in zlib, or not be needed at all.
- **Files.** The `gz*` functions use the POSIX `open`, `read`, `write`, `lseek` and `close` on the
  descriptor, as zlib does. `gzdopen` takes over the caller's descriptor, and `gzprintf` formats with
  the C library's `vsnprintf`.
- **Threads.** zlib-curtail has no global mutable state. Different streams and files can be used from
  different threads at the same time; one stream must not be used from two threads at once.

## What differs

- **Allocation pattern.** zlib-curtail asks `zalloc` for its stream state in one block of the size zlib's
  state takes. Its other buffers are its own, so the number, sizes and order of the `zalloc` calls
  are not guaranteed to match zlib's. An allocator that only checks that each block is freed, or that
  fails on purpose, works as with zlib.
- **Internal state.** `strm->state` points to zlib-curtail's own state. Code that reads zlib's private
  structures (`struct inflate_state`, `deflate_state`, `gz_state`) through it does not work. zlib.h
  declares them opaque.
- **Undefined behaviour.** Calls that zlib.h leaves undefined (an invalid pointer, a buffer shorter
  than its stated length, a stream used after `inflateEnd`) are still undefined. zlib-curtail may fail in a
  different way than zlib. Where zlib 1.3.1 itself crashes or touches memory it shouldn't, zlib-curtail
  returns a result instead; [DIFFERENCES.md](DIFFERENCES.md) lists each case, the zlib 1.3.1 bugs
  that zlib-curtail fixes as zlib 1.4 does, and the 1.3.1 behaviour it keeps although later releases
  changed it.
- **Faults.** The library is built with `panic = "abort"`. An internal error that Rust detects (an out
  of bounds index, say) stops the process instead of corrupting memory.
- **macOS exports.** zlib's own macOS build has no export list, so it also exports its internal
  functions (`inflate_fast`, `_tr_init`, ...). zlib-curtail exports only zlib.h's functions, and Mach-O has
  no symbol versions.
- **Size.** The installed library is about 530 KB (stripped), against about 130 KB for zlib built
  with its defaults. About 200 KB of that is the Rust standard library's runtime support for reporting
  a panic: formatting the message and symbolizing a backtrace. Stable Rust links it into any shared
  library that uses the standard library, even with `panic = "abort"`. The rest is the engine (about
  125 KB of code: the fast paths are specialised) and the C interface (about 55 KB). An unstripped
  build (`STRIP=no ./install.sh`, or `target/release/`) is about 5 MB more, all of it debug
  information.
- **Not included.** zlib-curtail provides only the shared library. It has no static `libz.a`, no
  `Z_PREFIX` (`z_`-prefixed) build, no Windows DLL, and none of zlib's `contrib/` code (minizip and the
  others). `inflateUndermine` refuses, as in a default zlib build.

## Checking an installation

`tests/c/run.sh PREFIX` builds a C program against the zlib installed in `PREFIX` plainly, with
pkg-config and with CMake. For each, it checks that the program loads the library from `PREFIX` and
prints exactly what it prints with zlib 1.3.1. `tests/exports.sh` checks the exported functions.

By hand, check which library a program loads. On Linux the dynamic loader decides at run time, and
the system's own zlib can win (see "Which zlib a program loads" in the README):

```sh
$ ldd ./app | grep libz                       # Linux
	libz.so.1 => /usr/local/lib/libz.so.1 (0x0000ffff9a9b0000)
$ otool -L ./app | grep libz                  # macOS
	/usr/local/lib/libz.1.dylib (compatibility version 1.0.0, current version 1.3.1)
```

If `ldd` shows the system's directory (`/lib/aarch64-linux-gnu/libz.so.1`, say), the program runs
on the system's zlib. Rebuild it with `-Wl,-rpath,/usr/local/lib`, run it with
`LD_LIBRARY_PATH=/usr/local/lib`, or install zlib-curtail system-wide as the README describes.

The library itself:

```sh
$ readelf -d /usr/local/lib/libz.so.1 | grep SONAME       # Linux
 0x000000000000000e (SONAME)             Library soname: [libz.so.1]
$ otool -D /usr/local/lib/libz.1.dylib                    # macOS
/usr/local/lib/libz.1.dylib
```
