//! Compression and decompression as [`std::io::Read`] adapters: reading from them yields the
//! compressed (or decompressed) form of what they read from the wrapped reader.

use std::io::{self, BufRead, BufReader, Read};

use crate::{Compression, Decoder as Dec, Encoder as Enc, Error, Flush, Format, Status};

/// Reads compressed data: the compressed form of the data read from `R`.
///
/// ```
/// use std::io::Read;
/// use zlib_curtail::{read, Compression, Format};
///
/// let mut z = Vec::new();
/// read::Encoder::new(&b"text to compress"[..], Compression::BEST, Format::Gzip).read_to_end(&mut z).unwrap();
/// assert_eq!(zlib_curtail::decompress(&z, Format::Gzip).unwrap(), b"text to compress");
/// ```
#[derive(Debug)]
pub struct Encoder<R> {
    r: BufReader<R>,
    enc: Enc,
    done: bool,
}

impl<R: Read> Encoder<R> {
    /// Compress what `r` yields at `level` into `format`.
    pub fn new(r: R, level: Compression, format: Format) -> Self {
        Encoder::with_encoder(r, Enc::new(level, format))
    }

    /// Compress what `r` yields with an encoder already set up (see [`crate::Encoder::builder`]).
    pub fn with_encoder(r: R, enc: Enc) -> Self {
        Encoder {
            r: BufReader::new(r),
            enc,
            done: false,
        }
    }

    /// The wrapped reader. Data it had buffered and not yet compressed is lost.
    pub fn into_inner(self) -> R {
        self.r.into_inner()
    }

    /// The encoder, for its totals.
    pub fn encoder(&self) -> &Enc {
        &self.enc
    }
}

impl<R: Read> Read for Encoder<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.done {
            return Ok(0);
        }
        loop {
            let input = self.r.fill_buf()?;
            let eof = input.is_empty();
            let p = self
                .enc
                .compress(input, out, if eof { Flush::Finish } else { Flush::None })?;
            self.r.consume(p.consumed);
            if p.status == Status::StreamEnd {
                self.done = true;
            }
            if p.produced > 0 || self.done {
                return Ok(p.produced);
            }
        }
    }
}

/// Reads decompressed data: the decompressed form of the stream read from `R`. Reading ends at the
/// end of the stream; bytes after it are left in the buffered reader ([`Decoder::into_inner`]).
///
/// ```
/// use std::io::Read;
/// use zlib_curtail::{read, Compression, Format};
///
/// let z = zlib_curtail::compress(b"some text", Compression::DEFAULT, Format::Zlib);
/// let mut text = String::new();
/// read::Decoder::new(&z[..], Format::Zlib).read_to_string(&mut text).unwrap();
/// assert_eq!(text, "some text");
/// ```
#[derive(Debug)]
pub struct Decoder<R> {
    r: BufReader<R>,
    dec: Dec,
    done: bool,
}

impl<R: Read> Decoder<R> {
    /// Decompress the `format` stream that `r` yields.
    pub fn new(r: R, format: Format) -> Self {
        Decoder::with_decoder(r, Dec::new(format))
    }

    /// Decompress with a decoder already set up.
    pub fn with_decoder(r: R, dec: Dec) -> Self {
        Decoder {
            r: BufReader::new(r),
            dec,
            done: false,
        }
    }

    /// The decoder: its totals, and the gzip header once read.
    pub fn decoder(&self) -> &Dec {
        &self.dec
    }

    /// The buffered reader, holding any bytes after the end of the stream.
    pub fn into_inner(self) -> BufReader<R> {
        self.r
    }
}

impl<R: Read> Read for Decoder<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.done {
            return Ok(0);
        }
        loop {
            let input = self.r.fill_buf()?;
            let eof = input.is_empty();
            let p = self.dec.decompress(input, out, Flush::None)?;
            self.r.consume(p.consumed);
            if let Status::NeedDictionary(id) = p.status {
                return Err(Error::NeedDictionary(id).into());
            }
            if p.status == Status::StreamEnd {
                self.done = true;
            }
            if p.produced > 0 || self.done {
                return Ok(p.produced);
            }
            if eof {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "compressed stream ends early",
                ));
            }
            if p.consumed == 0 {
                return Err(io::Error::other("the decompressor made no progress"));
            }
        }
    }
}
