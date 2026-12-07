//! Whole-buffer compression and decompression.

use crate::{Compression, Decoder, Encoder, Error, Flush, Format, Status};

/// Compress `data` in one go.
///
/// ```
/// use zlib_curtail::{Compression, Format};
/// let z = zlib_curtail::compress(b"hello", Compression::DEFAULT, Format::Zlib);
/// assert_eq!(z, [0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x06, 0x2c, 0x02, 0x15]);
/// ```
///
/// # Panics
/// With [`Format::Auto`], which is for decoding only.
pub fn compress(data: &[u8], level: Compression, format: Format) -> Vec<u8> {
    let mut enc = Encoder::new(level, format);
    let mut out = Vec::with_capacity(enc.bound(data.len() as u64) as usize);
    let mut input = data;
    loop {
        let p = enc
            .compress_vec(input, &mut out, Flush::Finish)
            .expect("finishing a fresh stream");
        input = &input[p.consumed..];
        if p.status == Status::StreamEnd {
            return out;
        }
        out.reserve(out.capacity().max(64));
    }
}

/// Decompress the stream in `data` in one go. Data after the end of the stream is ignored.
/// [`Error::Data`] if the stream is invalid or ends early.
///
/// ```
/// use zlib_curtail::Format;
/// let z = [0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x06, 0x2c, 0x02, 0x15];
/// assert_eq!(zlib_curtail::decompress(&z, Format::Zlib).unwrap(), b"hello");
/// ```
pub fn decompress(data: &[u8], format: Format) -> Result<Vec<u8>, Error> {
    let mut dec = Decoder::new(format);
    let mut out = Vec::with_capacity(data.len().saturating_mul(3).max(64));
    let mut input = data;
    loop {
        let p = dec.decompress_vec(input, &mut out, Flush::None)?;
        input = &input[p.consumed..];
        match p.status {
            Status::StreamEnd => return Ok(out),
            Status::NeedDictionary(id) => return Err(Error::NeedDictionary(id)),
            _ if out.len() == out.capacity() => out.reserve(out.capacity()),
            _ if input.is_empty() => return Err(Error::Data("unexpected end of stream")),
            _ => {}
        }
    }
}
