# Changelog

All notable changes to zlib-curtail are listed here. The Rust crates (`zlib-curtail`, `zlib-curtail-core`) follow
semantic versioning from 0.5.0. The C library keeps the version of the zlib release whose interface
and behavior it reproduces: 1.3.1.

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
