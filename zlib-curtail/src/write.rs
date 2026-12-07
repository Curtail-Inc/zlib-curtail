//! Compression and decompression as [`std::io::Write`] adapters: what is written to them reaches the
//! wrapped writer compressed (or decompressed).

use std::io::{self, Write};

use crate::{Compression, Decoder as Dec, Encoder as Enc, Error, Flush, Format, Status};

const BUF: usize = 32 * 1024;

/// Writes the compressed form of what is written to it into `W`. Call [`Encoder::finish`] to end the
/// stream; dropping the encoder finishes it too, but ignores errors.
///
/// ```
/// use std::io::Write;
/// use zlib_curtail::{write, Compression, Format};
///
/// let mut enc = write::Encoder::new(Vec::new(), Compression::DEFAULT, Format::Zlib);
/// enc.write_all(b"hello ").unwrap();
/// enc.write_all(b"world").unwrap();
/// let z = enc.finish().unwrap();
/// assert_eq!(zlib_curtail::decompress(&z, Format::Zlib).unwrap(), b"hello world");
/// ```
#[derive(Debug)]
pub struct Encoder<W: Write> {
    w: Option<W>,
    enc: Enc,
    buf: Vec<u8>,
}

impl<W: Write> Encoder<W> {
    /// Compress into `w` at `level`, as `format`.
    pub fn new(w: W, level: Compression, format: Format) -> Self {
        Encoder::with_encoder(w, Enc::new(level, format))
    }

    /// Compress into `w` with an encoder already set up (see [`crate::Encoder::builder`]).
    pub fn with_encoder(w: W, enc: Enc) -> Self {
        Encoder {
            w: Some(w),
            enc,
            buf: vec![0; BUF],
        }
    }

    /// The encoder, for its totals.
    pub fn encoder(&self) -> &Enc {
        &self.enc
    }

    /// The wrapped writer.
    pub fn get_ref(&self) -> &W {
        self.w.as_ref().expect("present until finished")
    }

    fn run(&mut self, mut input: &[u8], flush: Flush) -> io::Result<usize> {
        let w = self.w.as_mut().expect("present until finished");
        let mut used = 0;
        loop {
            let p = self.enc.compress(input, &mut self.buf, flush)?;
            w.write_all(&self.buf[..p.produced])?;
            input = &input[p.consumed..];
            used += p.consumed;
            let more = match flush {
                Flush::None => !input.is_empty(),
                Flush::Finish => p.status != Status::StreamEnd,
                _ => !input.is_empty() || p.produced == self.buf.len(),
            };
            if !more || p.status == Status::StreamEnd {
                return Ok(used);
            }
        }
    }

    /// End the stream and return the writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.run(&[], Flush::Finish)?;
        let mut w = self.w.take().expect("present until finished");
        w.flush()?;
        Ok(w)
    }
}

impl<W: Write> Write for Encoder<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.run(data, Flush::None)
    }

    /// Emit everything written so far (a sync flush), then flush the writer.
    fn flush(&mut self) -> io::Result<()> {
        self.run(&[], Flush::Sync)?;
        self.w.as_mut().expect("present until finished").flush()
    }
}

impl<W: Write> Drop for Encoder<W> {
    fn drop(&mut self) {
        if self.w.is_some() {
            let _ = self.run(&[], Flush::Finish);
        }
    }
}

/// Writes the decompressed form of the stream written to it into `W`. Bytes written after the end of
/// the stream are refused.
///
/// ```
/// use std::io::Write;
/// use zlib_curtail::{write, Compression, Format};
///
/// let z = zlib_curtail::compress(b"payload", Compression::FAST, Format::Raw);
/// let mut dec = write::Decoder::new(Vec::new(), Format::Raw);
/// dec.write_all(&z).unwrap();
/// assert_eq!(dec.finish().unwrap(), b"payload");
/// ```
#[derive(Debug)]
pub struct Decoder<W: Write> {
    w: W,
    dec: Dec,
    buf: Vec<u8>,
    done: bool,
}

impl<W: Write> Decoder<W> {
    /// Decompress the `format` stream written to it into `w`.
    pub fn new(w: W, format: Format) -> Self {
        Decoder::with_decoder(w, Dec::new(format))
    }

    /// Decompress with a decoder already set up.
    pub fn with_decoder(w: W, dec: Dec) -> Self {
        Decoder {
            w,
            dec,
            buf: vec![0; BUF],
            done: false,
        }
    }

    /// The decoder: its totals, and the gzip header once read.
    pub fn decoder(&self) -> &Dec {
        &self.dec
    }

    /// Return the writer. [`io::ErrorKind::UnexpectedEof`] if the stream didn't end.
    pub fn finish(mut self) -> io::Result<W> {
        if !self.done {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "compressed stream ends early",
            ));
        }
        self.w.flush()?;
        Ok(self.w)
    }
}

impl<W: Write> Write for Decoder<W> {
    fn write(&mut self, mut data: &[u8]) -> io::Result<usize> {
        if self.done {
            return if data.is_empty() {
                Ok(0)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "data after the end of the stream",
                ))
            };
        }
        let mut used = 0;
        loop {
            let p = self.dec.decompress(data, &mut self.buf, Flush::None)?;
            if let Status::NeedDictionary(id) = p.status {
                return Err(Error::NeedDictionary(id).into());
            }
            self.w.write_all(&self.buf[..p.produced])?;
            data = &data[p.consumed..];
            used += p.consumed;
            if p.status == Status::StreamEnd {
                self.done = true;
                return Ok(used);
            }
            if data.is_empty() && p.produced < self.buf.len() {
                return Ok(used);
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}
