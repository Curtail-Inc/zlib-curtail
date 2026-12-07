//! Streaming compression ([`Encoder`]) and decompression ([`Decoder`]) over caller-owned buffers.

use core::ffi::CStr;
use std::ffi::CString;

use zcore::alloc::Heap;
use zcore::deflate::{Config, Deflate};
use zcore::inflate::{Field, Header, Inflate};
use zcore::stream::{Fields, Io, Msg, Ret};

use crate::Error;

/// The container around the compressed data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    /// A zlib stream (RFC 1950): a 2-byte header, the deflate data and an Adler-32 checksum.
    Zlib,
    /// A gzip member (RFC 1952): a header with optional name, comment and timestamp, the deflate data,
    /// and a CRC-32 and length.
    Gzip,
    /// Raw deflate data (RFC 1951), with no header or checksum.
    Raw,
    /// Decompression only: a zlib stream or a gzip member, detected from the first bytes.
    Auto,
}

/// A compression level from 0 (no compression) to 9 (smallest output).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Compression(u8);

impl Compression {
    /// Level 0: the data is stored in blocks without compression.
    pub const NONE: Compression = Compression(0);
    /// Level 1: the fastest compression.
    pub const FAST: Compression = Compression(1);
    /// Level 6: zlib's default balance of speed and size.
    pub const DEFAULT: Compression = Compression(6);
    /// Level 9: the smallest output.
    pub const BEST: Compression = Compression(9);

    /// Level `level`, clamped to 0..=9.
    pub const fn new(level: u8) -> Compression {
        Compression(if level > 9 { 9 } else { level })
    }

    /// The level, 0..=9.
    pub const fn level(self) -> u8 {
        self.0
    }
}

impl Default for Compression {
    fn default() -> Self {
        Compression::DEFAULT
    }
}

/// How the compressor searches for matches. The output is valid deflate data with every strategy;
/// only the size and speed change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Strategy {
    /// The usual strategy, for most data.
    #[default]
    Default,
    /// For data of mostly small values with a somewhat random distribution (filtered image data).
    Filtered,
    /// Huffman coding only, no string matching.
    HuffmanOnly,
    /// Matches of distance one only (run-length encoding), as fast as `HuffmanOnly` but better for
    /// PNG image data.
    Rle,
    /// Fixed Huffman codes only, no dynamic code tables.
    Fixed,
}

impl Strategy {
    fn code(self) -> i32 {
        match self {
            Strategy::Default => 0,
            Strategy::Filtered => 1,
            Strategy::HuffmanOnly => 2,
            Strategy::Rle => 3,
            Strategy::Fixed => 4,
        }
    }
}

/// How much of the output to complete in a call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Flush {
    /// Process as much as fits, and let the compressor decide how much output to hold back.
    #[default]
    None,
    /// Emit all output so far, ending on a byte boundary, with an empty stored block marking the
    /// point. The decompressor can then produce everything up to here.
    Sync,
    /// As `Sync`, and also forget the history, so that decompression can restart from this point.
    Full,
    /// Emit all output so far, padded to a byte boundary with an empty fixed block. Less overhead
    /// than `Sync`, but not a marked point.
    Partial,
    /// End the stream: write the remaining output and the trailer. Call again with `Finish` until
    /// [`Status::StreamEnd`].
    Finish,
}

impl Flush {
    fn core(self) -> zcore::stream::Flush {
        use zcore::stream::Flush as F;
        match self {
            Flush::None => F::None,
            Flush::Sync => F::Sync,
            Flush::Full => F::Full,
            Flush::Partial => F::Partial,
            Flush::Finish => F::Finish,
        }
    }
}

/// How a call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    /// Progress was made. Call again with more input or more output space.
    Ok,
    /// The end of the stream was reached (decompression), or the stream was finished (compression).
    StreamEnd,
    /// No progress was possible: more input or more output space is needed.
    BufError,
    /// The stream needs the preset dictionary whose Adler-32 is given (decompression of a zlib stream
    /// made with one). Supply it with [`Decoder::set_dictionary`], then call again with the rest of the
    /// input. A decoder given the dictionary in advance ([`Decoder::with_dictionary`]) applies it itself
    /// and never returns this.
    NeedDictionary(u32),
}

/// What a call read, wrote and how it ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Progress {
    /// Bytes of input used.
    pub consumed: usize,
    /// Bytes of output written.
    pub produced: usize,
    /// How the call ended.
    pub status: Status,
}

fn status(ret: Ret, f: &Fields) -> Result<Status, Error> {
    match ret {
        Ret::Ok => Ok(Status::Ok),
        Ret::StreamEnd => Ok(Status::StreamEnd),
        Ret::BufError => Ok(Status::BufError),
        Ret::NeedDict => Ok(Status::NeedDictionary(f.adler as u32)),
        Ret::DataError => Err(Error::Data(match f.msg {
            Msg::Set(m) => m.to_str().unwrap_or("invalid data"),
            _ => "invalid data",
        })),
        Ret::MemError => Err(Error::Memory),
        Ret::StreamError | Ret::Errno | Ret::VersionError => Err(Error::Stream),
    }
}

/// The result of setting a decompression dictionary.
fn dictionary_result(ret: Ret) -> Result<(), Error> {
    match ret {
        Ret::Ok => Ok(()),
        Ret::DataError | Ret::StreamError => Err(Error::Dictionary),
        Ret::MemError => Err(Error::Memory),
        _ => Err(Error::Stream),
    }
}

/// The window size as a power of two (8..=15) and the format, as zlib encodes them in one number.
fn window_bits(format: Format, bits: u8) -> i32 {
    let b = i32::from(bits);
    match format {
        Format::Zlib => b,
        Format::Gzip => b + 16,
        Format::Raw => -b,
        Format::Auto => b + 32,
    }
}

/// The fields of a gzip header. [`GzHeader::default`] is what an encoder without a header writes: no
/// name, comment or extra field, time 0, and the operating system code of the platform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GzHeader {
    /// The original file name, without its terminating NUL.
    pub name: Option<Vec<u8>>,
    /// A comment, without its terminating NUL.
    pub comment: Option<Vec<u8>>,
    /// The extra field.
    pub extra: Option<Vec<u8>>,
    /// Modification time, in seconds since 1970 (0 if unknown).
    pub mtime: u32,
    /// The operating system code (RFC 1952; 3 is Unix, 255 unknown). The default is the code zlib
    /// writes on the platform: 3, or 19 on Apple platforms.
    pub os: u8,
    /// Whether the data is probably text.
    pub text: bool,
    /// Whether the header carries a CRC-16 of itself.
    pub header_crc: bool,
}

impl Default for GzHeader {
    fn default() -> Self {
        GzHeader {
            name: None,
            comment: None,
            extra: None,
            mtime: 0,
            os: zcore::deflate::OS_CODE,
            text: false,
            header_crc: false,
        }
    }
}

/// [`GzHeader`] as the compressor reads it.
struct GzOut {
    h: GzHeader,
    name: Option<CString>,
    comment: Option<CString>,
}

impl GzOut {
    fn new(h: GzHeader) -> Result<GzOut, Error> {
        let cstring = |v: &Option<Vec<u8>>| {
            v.as_ref()
                .map(|v| CString::new(v.clone()).map_err(|_| Error::Parameter))
                .transpose()
        };
        if h.extra.as_ref().is_some_and(|e| e.len() > 0xffff) {
            return Err(Error::Parameter);
        }
        Ok(GzOut {
            name: cstring(&h.name)?,
            comment: cstring(&h.comment)?,
            h,
        })
    }
}

impl zcore::deflate::GzHeader for GzOut {
    fn text(&self) -> bool {
        self.h.text
    }
    fn time(&self) -> u64 {
        u64::from(self.h.mtime)
    }
    fn os(&self) -> i32 {
        i32::from(self.h.os)
    }
    fn hcrc(&self) -> bool {
        self.h.header_crc
    }
    fn extra_len(&self) -> u32 {
        self.h.extra.as_ref().map_or(0, |e| e.len() as u32)
    }
    fn extra(&self) -> Option<&[u8]> {
        self.h.extra.as_deref()
    }
    fn name(&self) -> Option<&CStr> {
        self.name.as_deref()
    }
    fn comment(&self) -> Option<&CStr> {
        self.comment.as_deref()
    }
}

/// Settings for an [`Encoder`], from [`Encoder::builder`].
#[derive(Clone, Debug)]
pub struct EncoderBuilder {
    format: Format,
    level: Compression,
    window_bits: u8,
    mem_level: u8,
    strategy: Strategy,
    header: Option<GzHeader>,
    dictionary: Option<Vec<u8>>,
}

impl EncoderBuilder {
    /// The compression level (default [`Compression::DEFAULT`]).
    pub fn level(mut self, level: Compression) -> Self {
        self.level = level;
        self
    }

    /// The history window, as a power of two from 8 to 15 (default 15, 32 KiB). A smaller window uses
    /// less memory and usually compresses less. The decompressor needs a window at least as large.
    /// 8 is for [`Format::Zlib`] only, and is made 9, as in zlib. [`EncoderBuilder::build`] returns
    /// [`Error::Parameter`] for any other value.
    pub fn window_bits(mut self, bits: u8) -> Self {
        self.window_bits = bits;
        self
    }

    /// Memory for the match finder's state, from 1 (least, slowest) to 9 (most, fastest). Default 8.
    pub fn mem_level(mut self, level: u8) -> Self {
        self.mem_level = level;
        self
    }

    /// The match strategy (default [`Strategy::Default`]).
    pub fn strategy(mut self, strategy: Strategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// The header for a [`Format::Gzip`] stream. Without one, a minimal header is written.
    pub fn gzip_header(mut self, header: GzHeader) -> Self {
        self.header = Some(header);
        self
    }

    /// A preset dictionary: data likely to occur in the input, which the compressor may refer to.
    /// The decompressor must be given the same dictionary. Not allowed with [`Format::Gzip`].
    pub fn dictionary(mut self, dictionary: &[u8]) -> Self {
        self.dictionary = Some(dictionary.to_vec());
        self
    }

    /// The encoder. [`Error::Parameter`] if a setting is out of range or doesn't fit the format.
    pub fn build(self) -> Result<Encoder, Error> {
        if self.format == Format::Auto
            || (self.header.is_some() && self.format != Format::Gzip)
            || !(8..=15).contains(&self.window_bits)
        {
            return Err(Error::Parameter);
        }
        let wb = window_bits(self.format, self.window_bits);
        let config = Config::new(
            i32::from(self.level.0),
            8,
            wb,
            i32::from(self.mem_level),
            self.strategy.code(),
        )
        .map_err(|_| Error::Parameter)?;
        let mut fields = Fields::default();
        let inner = Deflate::new(Heap, config, &mut fields).ok_or(Error::Memory)?;
        let header = self.header.map(GzOut::new).transpose()?;
        let mut e = Encoder {
            inner: Box::new(inner),
            fields,
            header,
        };
        if let Some(d) = self.dictionary {
            if self.format == Format::Gzip {
                return Err(Error::Parameter);
            }
            match e.inner.set_dictionary(&d, &mut e.fields) {
                Ret::Ok => {}
                _ => return Err(Error::Stream),
            }
        }
        Ok(e)
    }
}

/// A compressor: raw deflate, zlib or gzip, produced in pieces into the caller's buffers.
///
/// ```
/// use zlib_curtail::{Compression, Encoder, Flush, Format, Status};
///
/// let mut enc = Encoder::new(Compression::DEFAULT, Format::Zlib);
/// let mut out = vec![0u8; 64];
/// let p = enc.compress(b"hello, hello, hello", &mut out, Flush::Finish).unwrap();
/// assert_eq!(p.status, Status::StreamEnd);
/// assert_eq!(zlib_curtail::decompress(&out[..p.produced], Format::Zlib).unwrap(), b"hello, hello, hello");
/// ```
pub struct Encoder {
    inner: Box<Deflate<Heap>>,
    fields: Fields,
    header: Option<GzOut>,
}

impl core::fmt::Debug for Encoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Encoder")
            .field("total_in", &self.fields.total_in)
            .field("total_out", &self.fields.total_out)
            .finish_non_exhaustive()
    }
}

impl Encoder {
    /// An encoder with the default settings for `format` at `level`.
    ///
    /// # Panics
    /// With [`Format::Auto`], which is for decoding only, and if the state can't be allocated.
    pub fn new(level: Compression, format: Format) -> Encoder {
        Encoder::builder(format)
            .level(level)
            .build()
            .expect("a valid format and the default settings")
    }

    /// Settings for an encoder of `format`.
    pub fn builder(format: Format) -> EncoderBuilder {
        EncoderBuilder {
            format,
            level: Compression::DEFAULT,
            window_bits: 15,
            mem_level: 8,
            strategy: Strategy::Default,
            header: None,
            dictionary: None,
        }
    }

    /// Compress from `input` into `output`. Returns how much of each was used. Call repeatedly, with
    /// more input or more output space, until the input is used; then call with [`Flush::Finish`]
    /// until [`Status::StreamEnd`].
    pub fn compress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: Flush,
    ) -> Result<Progress, Error> {
        let mut io = Io::new(input, output);
        let head = self
            .header
            .as_ref()
            .map(|h| h as &dyn zcore::deflate::GzHeader);
        let ret = self
            .inner
            .deflate(&mut io, &mut self.fields, flush.core(), head);
        let status = status(ret, &self.fields)?;
        Ok(Progress {
            consumed: io.consumed,
            produced: io.produced,
            status,
        })
    }

    /// As [`Encoder::compress`], appending to `output` within its spare capacity (it is not grown).
    pub fn compress_vec(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        flush: Flush,
    ) -> Result<Progress, Error> {
        let len = output.len();
        output.resize(output.capacity(), 0);
        let r = self.compress(input, &mut output[len..], flush);
        output.truncate(len + r.as_ref().map_or(0, |p| p.produced));
        r
    }

    /// Change the level and strategy mid-stream. Output so far is completed at the old settings and
    /// written to `output`; keep the `produced` bytes whatever the status. [`Status::Ok`] means the
    /// new settings are in effect. [`Status::BufError`] means `output` ran out first and the settings
    /// are unchanged: call again with more room.
    pub fn set_params(
        &mut self,
        level: Compression,
        strategy: Strategy,
        output: &mut [u8],
    ) -> Result<Progress, Error> {
        let mut io = Io::new(&[], output);
        let head = self
            .header
            .as_ref()
            .map(|h| h as &dyn zcore::deflate::GzHeader);
        let ret = self.inner.params(
            Some(&mut io),
            &mut self.fields,
            i32::from(level.0),
            strategy.code(),
            head,
        );
        let status = status(ret, &self.fields)?;
        Ok(Progress {
            consumed: io.consumed,
            produced: io.produced,
            status,
        })
    }

    /// Start a new stream with the same settings.
    pub fn reset(&mut self) {
        self.inner.reset(&mut self.fields);
    }

    /// Total input consumed.
    pub fn total_in(&self) -> u64 {
        self.fields.total_in
    }

    /// Total output produced.
    pub fn total_out(&self) -> u64 {
        self.fields.total_out
    }

    /// An upper bound on the compressed size of `len` bytes with this encoder's settings, if
    /// compressed in one call.
    pub fn bound(&self, len: u64) -> u64 {
        let head = self
            .header
            .as_ref()
            .map(|h| h as &dyn zcore::deflate::GzHeader);
        self.inner.bound(len, head)
    }
}

/// A gzip header as the decompressor fills it in.
struct GzIn {
    name: Vec<u8>,
    comment: Vec<u8>,
    extra: Vec<u8>,
    present: [bool; 3],
    extra_len: u32,
    time: u64,
    os: i32,
    text: bool,
    hcrc: bool,
    done: i32,
}

/// The longest name, comment and extra field kept; longer ones are cut, as in zlib.
const GZ_FIELD_MAX: usize = 4096;

impl GzIn {
    fn new() -> GzIn {
        GzIn {
            name: vec![0; GZ_FIELD_MAX],
            comment: vec![0; GZ_FIELD_MAX],
            extra: vec![0; GZ_FIELD_MAX],
            present: [true; 3],
            extra_len: 0,
            time: 0,
            os: 0,
            text: false,
            hcrc: false,
            done: 0,
        }
    }

    fn header(&self) -> Option<GzHeader> {
        if self.done != 1 {
            return None;
        }
        let cstr = |b: &Vec<u8>| {
            b.iter()
                .position(|&c| c == 0)
                .map_or(b.clone(), |n| b[..n].to_vec())
        };
        Some(GzHeader {
            name: self.present[1].then(|| cstr(&self.name)),
            comment: self.present[2].then(|| cstr(&self.comment)),
            extra: self.present[0]
                .then(|| self.extra[..(self.extra_len as usize).min(GZ_FIELD_MAX)].to_vec()),
            mtime: self.time as u32,
            os: self.os as u8,
            text: self.text,
            header_crc: self.hcrc,
        })
    }
}

impl Header for GzIn {
    fn set_done(&mut self, done: i32) {
        self.done = done;
    }
    fn set_text(&mut self, text: i32) {
        self.text = text != 0;
    }
    fn set_time(&mut self, time: u64) {
        self.time = time;
    }
    fn set_os(&mut self, _xflags: i32, os: i32) {
        self.os = os;
    }
    fn set_extra_len(&mut self, len: u32) {
        self.extra_len = len;
    }
    fn extra_len(&self) -> u32 {
        self.extra_len
    }
    fn extra(&mut self) -> Option<&mut [u8]> {
        self.present[0].then_some(&mut self.extra[..])
    }
    fn name(&mut self) -> Option<&mut [u8]> {
        self.present[1].then_some(&mut self.name[..])
    }
    fn comment(&mut self) -> Option<&mut [u8]> {
        self.present[2].then_some(&mut self.comment[..])
    }
    fn clear(&mut self, field: Field) {
        let i = match field {
            Field::Extra => 0,
            Field::Name => 1,
            Field::Comment => 2,
        };
        self.present[i] = false;
    }
    fn set_hcrc(&mut self, hcrc: i32) {
        self.hcrc = hcrc != 0;
    }
}

/// A decompressor: raw deflate, zlib, gzip, or zlib-or-gzip detected from the data.
///
/// ```
/// use zlib_curtail::{Decoder, Flush, Format, Status};
///
/// let z = zlib_curtail::compress(b"some data", Default::default(), Format::Gzip);
/// let mut dec = Decoder::new(Format::Auto);
/// let mut out = [0u8; 64];
/// let p = dec.decompress(&z, &mut out, Flush::None).unwrap();
/// assert_eq!((p.status, &out[..p.produced]), (Status::StreamEnd, &b"some data"[..]));
/// ```
pub struct Decoder {
    inner: Box<Inflate<Heap>>,
    fields: Fields,
    header: Option<Box<GzIn>>,
    /// A dictionary to apply when a zlib stream asks for it ([`Decoder::with_dictionary`]).
    dictionary: Option<Vec<u8>>,
    format: Format,
}

impl core::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Decoder")
            .field("total_in", &self.fields.total_in)
            .field("total_out", &self.fields.total_out)
            .finish_non_exhaustive()
    }
}

impl Decoder {
    /// A decoder for `format`, with the largest window (32 KiB), which decodes any stream.
    pub fn new(format: Format) -> Decoder {
        Decoder::with_window_bits(format, 15).expect("15 is a valid window size")
    }

    /// A decoder whose window is `bits` (8..=15) bits. A stream written with a larger window is
    /// refused with [`Error::Data`].
    pub fn with_window_bits(format: Format, bits: u8) -> Result<Decoder, Error> {
        if !(8..=15).contains(&bits) {
            return Err(Error::Parameter);
        }
        let mut fields = Fields::default();
        let mut inner = Box::new(
            Inflate::new(Heap, window_bits(format, bits), &mut fields)
                .map_err(|_| Error::Parameter)?,
        );
        let header = match format {
            Format::Gzip | Format::Auto => {
                inner.want_header().map_err(|_| Error::Parameter)?;
                Some(Box::new(GzIn::new()))
            }
            _ => None,
        };
        Ok(Decoder {
            inner,
            fields,
            header,
            dictionary: None,
            format,
        })
    }

    /// Decode with a preset dictionary. A raw stream uses it from the start; a zlib stream that asks
    /// for a dictionary with its Adler-32 gets it without returning [`Status::NeedDictionary`].
    ///
    /// [`Error::Parameter`] for [`Format::Gzip`], whose streams never use a dictionary. With
    /// [`Format::Auto`] the dictionary is used if the stream turns out to be a zlib stream that asks
    /// for it.
    ///
    /// ```
    /// use zlib_curtail::{Decoder, Encoder, Flush, Format, Status};
    ///
    /// let dict = b"words that are common in every message";
    /// let mut enc = Encoder::builder(Format::Zlib).dictionary(dict).build().unwrap();
    /// let mut z = Vec::with_capacity(64);
    /// enc.compress_vec(b"common words", &mut z, Flush::Finish).unwrap();
    ///
    /// let mut dec = Decoder::new(Format::Zlib).with_dictionary(dict).unwrap();
    /// let mut out = [0u8; 64];
    /// let p = dec.decompress(&z, &mut out, Flush::None).unwrap();
    /// assert_eq!((p.status, &out[..p.produced]), (Status::StreamEnd, &b"common words"[..]));
    /// ```
    pub fn with_dictionary(mut self, dictionary: &[u8]) -> Result<Decoder, Error> {
        if self.format == Format::Gzip {
            return Err(Error::Parameter);
        }
        if self.format == Format::Raw {
            self.set_dictionary(dictionary)?;
        }
        self.dictionary = Some(dictionary.to_vec());
        Ok(self)
    }

    /// Decompress from `input` into `output`. Returns how much of each was used. Call repeatedly with
    /// more input or more output space until [`Status::StreamEnd`]. `flush` may be [`Flush::None`]
    /// throughout; [`Flush::Sync`] stops at the next block boundary.
    pub fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: Flush,
    ) -> Result<Progress, Error> {
        let mut io = Io::new(input, output);
        loop {
            let head = match (&mut self.header, self.inner.wants_header()) {
                (Some(h), true) => Some(&mut **h as &mut dyn Header),
                _ => None,
            };
            let ret = self
                .inner
                .inflate(&mut io, &mut self.fields, flush.core(), head);
            let status = match ret {
                Ret::NeedDict => {
                    let id = self.fields.adler as u32;
                    if let Some(dict) = self
                        .dictionary
                        .as_deref()
                        .filter(|d| crate::adler32(d) == id)
                    {
                        dictionary_result(self.inner.set_dictionary(dict))?;
                        continue;
                    }
                    Status::NeedDictionary(id)
                }
                ret => status(ret, &self.fields)?,
            };
            return Ok(Progress {
                consumed: io.consumed,
                produced: io.produced,
                status,
            });
        }
    }

    /// As [`Decoder::decompress`], appending to `output` within its spare capacity (it is not grown).
    pub fn decompress_vec(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        flush: Flush,
    ) -> Result<Progress, Error> {
        let len = output.len();
        output.resize(output.capacity(), 0);
        let r = self.decompress(input, &mut output[len..], flush);
        output.truncate(len + r.as_ref().map_or(0, |p| p.produced));
        r
    }

    /// Supply the preset dictionary after [`Status::NeedDictionary`] (or, for [`Format::Raw`], before
    /// the data that refers to it). [`Error::Dictionary`] if it isn't the one the stream asks for.
    pub fn set_dictionary(&mut self, dictionary: &[u8]) -> Result<(), Error> {
        dictionary_result(self.inner.set_dictionary(dictionary))
    }

    /// The gzip header, once it has been read (gzip and auto-detected gzip streams).
    pub fn gzip_header(&self) -> Option<GzHeader> {
        self.header.as_ref().and_then(|h| h.header())
    }

    /// Start a new stream with the same settings (and the same dictionary, if one was given with
    /// [`Decoder::with_dictionary`]).
    pub fn reset(&mut self) {
        self.inner.reset(&mut self.fields);
        if let Some(h) = &mut self.header {
            **h = GzIn::new();
            self.inner.want_header().expect("a gzip-capable decoder");
        }
        if let (Format::Raw, Some(dict)) = (self.format, self.dictionary.as_deref()) {
            dictionary_result(self.inner.set_dictionary(dict)).expect("accepted before");
        }
    }

    /// Total input consumed.
    pub fn total_in(&self) -> u64 {
        self.fields.total_in
    }

    /// Total output produced.
    pub fn total_out(&self) -> u64 {
        self.fields.total_out
    }
}
