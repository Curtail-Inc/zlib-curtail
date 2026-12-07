use core::fmt;

/// Why a compression or decompression call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The compressed data is invalid or corrupt. The text says what was wrong, as zlib reports it
    /// (for example "incorrect header check" or "invalid distance too far back").
    Data(&'static str),
    /// The stream was compressed with a preset dictionary that wasn't supplied: from the one-call
    /// [`decompress`](crate::decompress) and the `read`/`write` adapters. Give their decoder the
    /// dictionary with [`Decoder::with_dictionary`](crate::Decoder::with_dictionary). The value is the
    /// Adler-32 checksum of the dictionary the stream expects. ([`Decoder::decompress`](crate::Decoder::decompress)
    /// reports this as [`Status::NeedDictionary`](crate::Status::NeedDictionary) instead.)
    NeedDictionary(u32),
    /// A dictionary was given that doesn't match the one the stream expects, or at a time when the
    /// stream can't take one.
    Dictionary,
    /// Memory for the stream's state could not be allocated.
    Memory,
    /// The call isn't valid in the stream's current state, for example compressing more input after
    /// the stream was finished.
    Stream,
    /// A parameter is out of range (a window size, memory level or compression level).
    Parameter,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Data(why) => write!(f, "invalid compressed data: {why}"),
            Error::NeedDictionary(id) => {
                write!(f, "a preset dictionary is needed (adler32 {id:#010x})")
            }
            Error::Dictionary => f.write_str("the dictionary does not match the stream"),
            Error::Memory => f.write_str("out of memory"),
            Error::Stream => f.write_str("the stream cannot take this call in its current state"),
            Error::Parameter => f.write_str("a parameter is out of range"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Error> for std::io::Error {
    fn from(e: Error) -> Self {
        let kind = match e {
            Error::Data(_) | Error::NeedDictionary(_) | Error::Dictionary => {
                std::io::ErrorKind::InvalidData
            }
            Error::Memory => std::io::ErrorKind::OutOfMemory,
            Error::Stream | Error::Parameter => std::io::ErrorKind::InvalidInput,
        };
        std::io::Error::new(kind, e)
    }
}
