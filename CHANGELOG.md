# Changelog

All notable changes to zlib-curtail are listed here. The Rust crates (`zlib-curtail`, `zlib-curtail-core`) follow
semantic versioning from 0.5.0. The C library keeps the version of the zlib release whose interface
and behavior it reproduces: 1.3.1.

## Rust crates 0.5.3, C library 1.3.1 (2026-12-15)

Decompression is faster on Intel Xeon and 64-bit ARM, and about 3% slower on AMD Ryzen. The fast decode
loop takes a match and its source as one slice, checks once that each root table covers its bits, and
tests table entries in zlib's order, literals first. Inflating a level 6 stream took this fraction of
zlib 1.3.1's time: on an Intel Xeon E5-2630 v4, 1.10 before and 1.01 after; on an Apple M3 Pro, 0.92
and 0.88; on an AMD Ryzen 9 5900, 1.14 and 1.18. Output and every other behaviour are unchanged.

## Rust crates 0.5.2, C library 1.3.1 (2026-12-15)

Adler-32 runs on vector instructions: SSE2 on x86_64 and NEON on 64-bit ARM. Inlined into `adler32`, its
block sum compiled to scalar code on both, which made it about 20% slower than zlib 1.3.1 on an Intel Xeon
E5-2630 v4. Checksums are unchanged. `tests/adler32-vectorised.sh` checks a build for the vector code.

## Rust crates 0.5.1, C library 1.3.1 (2026-12-07)

Six more zlib 1.3.1 bugs that zlib 1.4 fixed now behave as in 1.4, as the release rule says. Each is
listed in [docs/DIFFERENCES.md](docs/DIFFERENCES.md).

- `deflateSetDictionary` refuses a raw stream that has taken in input not yet compressed.
- A raw deflate stream that exactly fills the output on `Z_FINISH` returns `Z_STREAM_END`.
- `deflateBound` counts the wrapper after the trailer is written, allows for a gzip wrapper without a
  stream, and, with `compressBound`, stops at the largest value instead of wrapping around.
- `uncompress` and `uncompress2` report an incomplete stream as `Z_DATA_ERROR` and a full `dest` as
  `Z_BUF_ERROR`, including when `*destLen` is 0.
- `gzdopen` refuses every negative descriptor.

`compress`, `compress2`, `uncompress` and `uncompress2` return `Z_STREAM_ERROR` for a `NULL` `destLen`
or `sourceLen` pointer, where zlib 1.3.1 and 1.4 crash.

The 1.3.1 behaviour zlib-curtail keeps is now only where zlib 1.4 added a feature: empty gzip members
after `gzflush(file, Z_FINISH)`, and the `e` mode in `gzdopen`. `adler32_combine` is no longer listed
there, since zlib 1.4 didn't change it.

## Rust crates 0.5.0, C library 1.3.1 (2026-12-07)

The first release: zlib 1.3.1 in Rust.

- **C library** (`libz-curtail`): all 88 functions of zlib 1.3.1, usable with zlib's own `zlib.h`.
  On Linux it is `libz.so.1` with zlib's symbol versions; on macOS it is `libz.1.dylib`. `install.sh`
  installs it with zlib's file layout and a `zlib.pc`.
- **Rust API** (`zlib-curtail`): one-shot `compress`/`decompress`, buffer-level `Encoder` and `Decoder`
  with zlib's flush modes, `std::io` readers and writers, gzip headers, preset dictionaries, and
  CRC-32 and Adler-32 checksums. Needs Rust 1.88.
- **Engine** (`zlib-curtail-core`): every algorithm in safe Rust (`#![forbid(unsafe_code)]`). Compressed
  output is byte for byte zlib 1.3.1's at every level, window size, memory level and strategy.
- **Differences from zlib 1.3.1** ([docs/DIFFERENCES.md](docs/DIFFERENCES.md)): only where zlib 1.3.1
  crashes, has undefined behaviour or touches memory it shouldn't, and where zlib 1.4 fixed a bug in
  1.3.1 within the same interface. Two memory errors on invalid compressed data are fixed as
  later zlib releases fixed them: a refused window size kept for the next stream (`inflateGetDictionary`
  could write past 32 KiB), and `inflateBack` copying never-written window bytes into its output.
