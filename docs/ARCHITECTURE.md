# Architecture

zlib-curtail is three crates around one engine.

| Crate | Path | Role | `unsafe` |
|---|---|---|---|
| `zlib-curtail-core` | `core/` | The engine: Adler-32 and CRC-32 (with combine), inflate (stream state machine, fast decoder, Huffman tables, inflateBack), deflate (window, hash chains, match finder, lazy evaluation, strategies, block encoding), gzip file buffering, and the one-call functions. | forbidden |
| `zlib-curtail` | `zlib-curtail/` | The Rust API: `Encoder`/`Decoder`, `std::io` adapters, one-call functions, checksums. | forbidden |
| `libz-curtail` | `src/` | The C library `libz.so.1`: zlib's 88 exported functions over the engine. | only here |

## The engine

The engine works on slices and owned state. It knows nothing of `z_stream` or C pointers. A streaming
call takes an `Io` (the input slice and the output slice, and how much of each it used) and a
`Fields` (the totals, check value, data type and message that zlib keeps in the stream), and returns
a `Ret` (zlib's return codes as an enum). The caller decides how those map onto its own types. The C
library writes them into `z_stream`, and the Rust API turns them into `Progress` and `Error`.

Deflate makes the same decisions as zlib's: which matches it looks for and takes, when it emits a
block, and how it encodes each block. Its output is therefore zlib's, bit for bit. The code that
makes those decisions is the engine's own design.

The engine gets its large buffers (windows, hash chains, pending output, symbol buffers) from an
allocator trait:

```rust
pub trait Buffer<T>: DerefMut<Target = [T]> {
    fn capacity(&self) -> usize;  // the size allocated
    fn ensure(&mut self, n: usize); // bring the first n elements into the slice, zeroed
}

pub trait Alloc {
    type Bytes: Buffer<u8>;
    type Words: Buffer<u16>;
    fn bytes(&mut self, items: usize, size: usize) -> Option<Self::Bytes>;
    fn words(&mut self, n: usize) -> Option<Self::Words>;
}
```

A buffer is allocated at full size, but its memory is zeroed only as the engine brings it into use.
The slice covers only that prefix, so an element never written reads as zero (or is out of bounds),
exactly as if the buffer had been zeroed when allocated. Deflate's window, hash chains and pending
output are filled from the start, so a stream that compresses little data touches little memory.

The Rust API uses the global allocator. The C library uses the stream's `zalloc`/`zfree`, with a
buffer type that frees through `zfree` when dropped. A refusal becomes `Z_MEM_ERROR`.

## The C library

The C library is a thin layer. Its `unsafe` code is in a few places, each with a `// SAFETY:`
comment that cites the zlib.h rule it relies on.

- **`args.rs`: typed arguments.** `Strm`, `Out<T>`, `CStrArg` and `HeaderArg` are
  `#[repr(transparent)]` wrappers over the pointers zlib.h declares. Each wrapper's invariant is
  zlib.h's rule for that argument. For example, a `Strm` is NULL or a valid stream, whose `next_in`
  holds `avail_in` bytes. Because of this, 67 of the 88 exports are safe `extern "C"` functions.
  The others take a pointer whose length is a separate argument (`crc32(crc, buf, len)`,
  `gzread(file, buf, len)`), and pair the two in one `unsafe` block.
- **`handle.rs`: stream state.** `Open::get` is zlib's state check: the stream has an allocator, a
  state of the right kind, and the state belongs to this stream. `Open` hands out the stream and its
  state separately, presents the stream's buffers as slices, advances `next_*`/`avail_*` past what
  the engine used, and writes the fields back. `Slot` is the state block, allocated with the
  caller's `zalloc` at the size of zlib's own state.
- **`zalloc.rs`.** The caller's allocator as the engine's `Alloc`.
- **`gz.rs`.** The `gzFile` handle (whose first member is zlib's public `struct gzFile_s`, for the
  `gzgetc()` macro) and the POSIX I/O beneath the engine's buffering.
- **`exports!`.** Each module defines its functions inside `exports! { … }`, which gives them their
  C symbol names and records the list. A test checks that list against `zlib.map`.

`build.rs` generates the zlib.h types with `bindgen`, including layout tests. It also sets the SONAME
and the version script. `linker.sh` makes sure that `zlib.map`'s named versions are the library's
only version script.

## Testing

- **Unit tests.** The engine's own tests, the C library's tests through its exported functions, and
  the Rust API's tests and doc tests. The engine and the C library's tests also run under Miri.
- **Compatibility.** zlib-curtail was checked against zlib 1.3.1 with ReFactor TRust™, using real programs
  that call zlib. That test environment isn't shipped.
