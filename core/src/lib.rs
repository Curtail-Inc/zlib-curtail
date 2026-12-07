//! zlib 1.3.1's algorithms in safe Rust.
//!
//! This crate is the core of the `libz.so.1` port. It holds every algorithm, works on slices and
//! owned state, and knows nothing of `z_stream` or C pointers. The C library crate (`libz-curtail`, at the
//! repository root) turns the C ABI into calls here. What the interface exposes is reproduced exactly; how it is computed is
//! this crate's own.
#![forbid(unsafe_code)]

pub mod adler32;
pub mod alloc;
pub mod crc32;
pub mod deflate;
pub mod gz;
pub mod inflate;
pub mod oneshot;
pub mod stream;
