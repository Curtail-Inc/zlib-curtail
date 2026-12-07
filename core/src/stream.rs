//! What one call of a zlib stream function sees and changes: the caller's buffers and the stream fields
//! zlib exposes. The boundary reads the fields from the `z_stream`, the core updates them as zlib
//! does, and the boundary writes them back.

use core::ffi::CStr;

/// The `msg` field after a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Msg {
    /// Left as the caller had it.
    Keep,
    /// Set to NULL.
    Clear,
    /// Set to this message.
    Set(&'static CStr),
}

/// The `z_stream` fields a call reads and updates, other than the buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fields {
    pub total_in: u64,
    pub total_out: u64,
    pub adler: u64,
    pub data_type: i32,
    pub msg: Msg,
}

impl Default for Fields {
    fn default() -> Self {
        Fields {
            total_in: 0,
            total_out: 0,
            adler: 0,
            data_type: 0,
            msg: Msg::Keep,
        }
    }
}

/// One call's buffers: `next_in`/`avail_in` and `next_out`/`avail_out`, and how much of each the call
/// has used.
#[derive(Debug)]
pub struct Io<'a> {
    pub input: &'a [u8],
    /// Bytes of `input` taken so far.
    pub consumed: usize,
    pub output: &'a mut [u8],
    /// Bytes of `output` written so far.
    pub produced: usize,
}

impl<'a> Io<'a> {
    pub fn new(input: &'a [u8], output: &'a mut [u8]) -> Self {
        Io {
            input,
            consumed: 0,
            output,
            produced: 0,
        }
    }

    /// Input not yet taken.
    pub fn avail_in(&self) -> usize {
        self.input.len() - self.consumed
    }

    /// Output space not yet written.
    pub fn avail_out(&self) -> usize {
        self.output.len() - self.produced
    }

    /// The next input byte, taken; `None` if there is none.
    #[inline(always)]
    pub fn take_byte(&mut self) -> Option<u8> {
        let byte = *self.input.get(self.consumed)?;
        self.consumed += 1;
        Some(byte)
    }
}

/// The `flush` argument. zlib's values 0..=6; inflate treats any other value as [`Flush::None`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Flush {
    None,
    Partial,
    Sync,
    Full,
    Finish,
    Block,
    Trees,
}

impl Flush {
    /// zlib's value, or `None` if it is not one.
    pub fn from_code(code: i32) -> Option<Flush> {
        Some(match code {
            0 => Flush::None,
            1 => Flush::Partial,
            2 => Flush::Sync,
            3 => Flush::Full,
            4 => Flush::Finish,
            5 => Flush::Block,
            6 => Flush::Trees,
            _ => return None,
        })
    }
}

/// zlib's return codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ret {
    Ok,
    StreamEnd,
    NeedDict,
    Errno,
    StreamError,
    DataError,
    MemError,
    BufError,
    VersionError,
}

impl Ret {
    pub fn code(self) -> i32 {
        match self {
            Ret::Ok => 0,
            Ret::StreamEnd => 1,
            Ret::NeedDict => 2,
            Ret::Errno => -1,
            Ret::StreamError => -2,
            Ret::DataError => -3,
            Ret::MemError => -4,
            Ret::BufError => -5,
            Ret::VersionError => -6,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_codes_are_zlibs() {
        let all = [
            Ret::Ok,
            Ret::StreamEnd,
            Ret::NeedDict,
            Ret::Errno,
            Ret::StreamError,
            Ret::DataError,
            Ret::MemError,
            Ret::BufError,
            Ret::VersionError,
        ];
        assert_eq!(all.map(Ret::code), [0, 1, 2, -1, -2, -3, -4, -5, -6]);
    }
}
