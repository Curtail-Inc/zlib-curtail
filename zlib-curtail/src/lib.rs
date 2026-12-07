//! zlib-compatible compression in safe Rust.
//!
//! zlib-curtail reads and writes raw deflate (RFC 1951), zlib (RFC 1950) and gzip (RFC 1952) streams, and
//! computes CRC-32 and Adler-32 checksums. Its compressed output is byte-for-byte what zlib 1.3.1
//! produces with the same settings, and it decompresses everything zlib does, reporting the same
//! errors. The same engine is also built as a C library that replaces zlib's `libz.so.1`.
//!
//! The crate is written in safe Rust (`#![forbid(unsafe_code)]`) and has no dependencies outside this repository.
//!
//! # Whole buffers
//!
//! ```
//! use zlib_curtail::{Compression, Format};
//!
//! let data = b"an example, an example, an example";
//! let z = zlib_curtail::compress(data, Compression::BEST, Format::Gzip);
//! assert_eq!(zlib_curtail::decompress(&z, Format::Gzip).unwrap(), data);
//! ```
//!
//! # Streams
//!
//! [`read::Encoder`] and [`read::Decoder`] wrap a [`std::io::Read`]; [`write::Encoder`] and
//! [`write::Decoder`] wrap a [`std::io::Write`].
//!
//! ```no_run
//! use std::fs::File;
//! use std::io;
//! use zlib_curtail::{write, Compression, Format};
//!
//! let mut input = File::open("access.log")?;
//! let mut gz = write::Encoder::new(File::create("access.log.gz")?, Compression::DEFAULT, Format::Gzip);
//! io::copy(&mut input, &mut gz)?;
//! gz.finish()?;
//! # Ok::<(), io::Error>(())
//! ```
//!
//! # Buffers you manage
//!
//! [`Encoder`] and [`Decoder`] work on input and output slices and report how much of each a call
//! used ([`Progress`]), as zlib's `deflate` and `inflate` do.
//!
//! # Checksums
//!
//! ```
//! assert_eq!(zlib_curtail::crc32(b"123456789"), 0xcbf4_3926);
//! assert_eq!(zlib_curtail::adler32(b"Wikipedia"), 0x11e6_0398);
//! ```
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod checksum;
mod error;
mod oneshot;
pub mod read;
mod stream;
pub mod write;

pub use checksum::{Adler32, Crc32, adler32, crc32};
pub use error::Error;
pub use oneshot::{compress, decompress};
pub use stream::{
    Compression, Decoder, Encoder, EncoderBuilder, Flush, Format, GzHeader, Progress, Status,
    Strategy,
};
