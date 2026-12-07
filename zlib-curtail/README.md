# zlib-curtail

zlib-compatible compression in safe Rust: raw deflate (RFC 1951), zlib (RFC 1950) and gzip
(RFC 1952) streams, plus CRC-32 and Adler-32.

- Compressed output is byte for byte what zlib 1.3.1 produces with the same settings.
- Decompression accepts what zlib accepts and reports the same errors.
- `#![forbid(unsafe_code)]`, and no dependencies outside this repository.

The same engine is also built as a C library that replaces zlib's `libz.so.1` (see the
[repository README](../README.md)).

```toml
[dependencies]
zlib-curtail = { path = "../zlib-curtail" }   # or a git dependency on this repository
```

## Whole buffers

```rust
use zlib_curtail::{Compression, Format};

let data = b"an example, an example, an example";
let z = zlib_curtail::compress(data, Compression::BEST, Format::Gzip);
assert_eq!(zlib_curtail::decompress(&z, Format::Gzip)?, data);
```

`Format` is `Zlib`, `Gzip`, `Raw`, or, for decompression, `Auto` (zlib or gzip, from the header).
Without a `GzHeader`, a gzip stream has zlib's default header: no name, time 0, and the operating
system code zlib writes on the platform (3, Unix; 19 on Apple platforms).
`Compression` is a level from 0 (store) to 9 (best). `Compression::DEFAULT` is zlib's default of 6.

## Streams

`read::Encoder` and `read::Decoder` wrap a `std::io::Read`. `write::Encoder` and `write::Decoder`
wrap a `std::io::Write`.

```rust
use std::{fs::File, io};
use zlib_curtail::{write, Compression, Format};

let mut input = File::open("access.log")?;
let mut gz = write::Encoder::new(File::create("access.log.gz")?, Compression::DEFAULT, Format::Gzip);
io::copy(&mut input, &mut gz)?;
gz.finish()?;
```

```rust
use std::{fs::File, io::Read};
use zlib_curtail::{read, Format};

let mut text = String::new();
read::Decoder::new(File::open("access.log.gz")?, Format::Gzip).read_to_string(&mut text)?;
```

`write::Encoder::flush` does a sync flush: everything written so far can then be decompressed.
`read::Decoder` stops at the end of the compressed stream. `into_inner` returns the reader with any
bytes that follow the stream.

## Buffers you manage

`Encoder` and `Decoder` work like zlib's `deflate` and `inflate`. Each call takes an input slice, an
output slice and a `Flush` mode, and returns a `Progress` with the bytes consumed and produced and a
`Status`: `Ok`, `StreamEnd`, `BufError` (no progress was possible) or `NeedDictionary`.

```rust
use zlib_curtail::{Decoder, Flush, Format, Status};

let mut dec = Decoder::new(Format::Zlib);
let mut out = vec![0; 64 * 1024];
let p = dec.decompress(&compressed, &mut out, Flush::None)?;
assert_eq!(p.status, Status::StreamEnd);
let data = &out[..p.produced];
```

`compress_vec` and `decompress_vec` append to the spare capacity of a `Vec<u8>`.

`Encoder::builder` sets everything zlib's `deflateInit2` and friends do:

```rust
use zlib_curtail::{Compression, Encoder, Format, GzHeader, Strategy};

let enc = Encoder::builder(Format::Gzip)
    .level(Compression::BEST)
    .window_bits(15)      // 9..=15 (8 for zlib streams only): the window is 2^bits bytes
    .mem_level(9)         // 1..=9: memory for the match finder
    .strategy(Strategy::Filtered)
    .gzip_header(GzHeader { name: Some(b"data.bin".to_vec()), mtime: 1_700_000_000, ..Default::default() })
    .build()?;
```

The encoder also offers `set_params` (change the level or strategy mid-stream), `reset`, and
`bound` (the most output a given input can produce). The decoder offers `with_window_bits`,
`set_dictionary`, `gzip_header` (the header of the stream being read), `reset`, and the totals.

## Dictionaries

A preset dictionary improves compression of short messages that share content. Give the encoder and
the decoder the same one:

```rust
use zlib_curtail::{Decoder, Encoder, Flush, Format};

let mut enc = Encoder::builder(Format::Zlib).dictionary(dict).build()?;
let mut dec = Decoder::new(Format::Zlib).with_dictionary(dict)?;
```

Gzip streams never use a dictionary: `with_dictionary` returns `Error::Parameter` for `Format::Gzip`
(as `Encoder::builder(Format::Gzip).dictionary` does). With `Format::Auto` the dictionary is used if
the stream turns out to be a zlib stream that asks for it.

If a decoder has no dictionary when the stream asks for one, `decompress` returns
`Status::NeedDictionary(adler32)` (with what it consumed in `Progress`). Call `set_dictionary` and
continue with the rest of the input. The one-call `decompress` and the `read`/`write` adapters
report it as `Error::NeedDictionary`.

## Checksums

```rust
assert_eq!(zlib_curtail::crc32(b"123456789"), 0xcbf4_3926);
assert_eq!(zlib_curtail::adler32(b"Wikipedia"), 0x11e6_0398);

let mut crc = zlib_curtail::Crc32::new();
crc.update(b"part one, ").update(b"part two");
```

`Crc32::combine` and `Adler32::combine` join the checksums of two pieces without rereading them.

## Errors

`Error` is `Data` (corrupt input, with zlib's message, such as `"incorrect header check"`),
`NeedDictionary` (from the adapters and one-call functions), `Dictionary` (the wrong one was supplied), `Memory`, `Stream` (the stream was used
out of order) or `Parameter` (an invalid setting). It converts to `std::io::Error`.

## License

The zlib License. zlib-curtail reproduces the behaviour of zlib 1.3.1 by Jean-loup Gailly and Mark Adler.
