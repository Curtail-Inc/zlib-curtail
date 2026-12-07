//! Inflate: decoding zlib (RFC 1950), gzip (RFC 1952) and raw deflate (RFC 1951) streams.
//!
//! [`Inflate`] is a resumable decoder. Each call decodes as much as the input and output allow, and
//! stops at exactly the point zlib stops: zlib's interface exposes that point (`avail_in`, the bit
//! count in `data_type`, `inflateMark`, `inflateSyncPoint`), so the decoder takes input a byte at a
//! time and only when a code needs it, decodes the next code before finding the output full, and
//! keeps a partly decoded header or code across calls.
//!
//! Its states are the positions in the format where zlib can stop. The fast loop (`Inflate::fast`)
//! decodes whole codes while at least 6 input bytes and 258 output bytes remain; where it stops is
//! visible (it decides `inflateMark` after an error), so it takes its input as zlib's does.

pub mod back;
mod bits;
mod decode;
pub mod tables;
mod window;

use core::ffi::CStr;

use crate::alloc::Alloc;
use crate::stream::{Fields, Flush, Io, Msg, Ret};
use crate::{adler32, crc32};
use bits::BitBuf;
use decode::{History, Stop, copy_match};
use tables::{CodeSet, ENOUGH, Entry, Kind};
use window::Window;

/// The order code-length code lengths are sent in.
const ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// What a stream may be wrapped in (from windowBits), and whether its check value is verified.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Wrap {
    zlib: bool,
    gzip: bool,
    verify: bool,
}

impl Wrap {
    /// A raw deflate stream.
    const RAW: Wrap = Wrap {
        zlib: false,
        gzip: false,
        verify: false,
    };

    fn any(self) -> bool {
        self.zlib || self.gzip
    }
}

/// The header read so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    /// None yet (or a raw stream).
    Unseen,
    Zlib,
    /// gzip's method and flag bytes, as read (kept before they are checked, as zlib does).
    Gzip {
        method: u8,
        flags: u8,
    },
}

impl Seen {
    /// A gzip header with `flag` set.
    fn gzip_flag(self, flag: u8) -> bool {
        matches!(self, Seen::Gzip { flags, .. } if flags & flag != 0)
    }

    /// The check value and trailer are gzip's (CRC-32, little-endian, with a length) unless the header
    /// was zlib's: zlib decides by `flags != 0`, so a stream with no header seen counts as gzip.
    fn gzip_check(self) -> bool {
        self != Seen::Zlib
    }
}

/// gzip header flags.
const FHCRC: u8 = 0x02;
const FEXTRA: u8 = 0x04;
const FNAME: u8 = 0x08;
const FCOMMENT: u8 = 0x10;

/// Where the decoder is. The order is the stream's: comparisons (`< Check`, `< Bad`) mean "before".
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Mode {
    Header(HeaderMode),
    Block(BlockMode),
    Codes(CodesMode),
    Trailer(TrailerMode),
    Done,
    Bad,
    Mem,
    Sync,
}

/// The zlib or gzip header, up to the first block (`header()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum HeaderMode {
    Head,
    Flags,
    Time,
    Os,
    ExtraLen,
    Extra,
    Name,
    Comment,
    HeaderCrc,
    DictId,
    Dict,
}

/// A block's header, and a stored block's copy (`block()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum BlockMode {
    /// Before a block header (a call with Z_BLOCK or Z_TREES stops here).
    Type,
    /// Before a block header, not stopping.
    TypeDo,
    Stored,
    /// Stored block length read (a call with Z_TREES stops here).
    CopyStart,
    Copy,
    Table,
    CodeLengthLengths,
    CodeLengths,
}

/// A block's codes (`codes()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CodesMode {
    /// Code tables ready (a call with Z_TREES stops here).
    LenStart,
    Len,
    LenExtra,
    Dist,
    DistExtra,
    Match,
    Lit,
}

/// The check value and gzip length after the last block (`trailer()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TrailerMode {
    Check,
    Length,
}

/// Which decoding table a code is looked up in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Table {
    FixedLengths,
    FixedDistances,
    /// In `codes`, from this entry.
    Own(usize),
}

#[inline(always)]
fn table(codes: &[Entry; ENOUGH], t: Table) -> &[Entry] {
    match t {
        Table::FixedLengths => &tables::fixed().0,
        Table::FixedDistances => &tables::fixed().1,
        Table::Own(at) => &codes[at..],
    }
}

/// A gzip header field set to NULL when the stream has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Extra,
    Name,
    Comment,
}

/// The caller's `gz_header`, filled in as the gzip header is read (`inflateGetHeader`). The caller
/// may change its buffers between calls, so it is read afresh on each.
pub trait Header {
    fn set_done(&mut self, done: i32);
    fn set_text(&mut self, text: i32);
    fn set_time(&mut self, time: u64);
    fn set_os(&mut self, xflags: i32, os: i32);
    fn set_extra_len(&mut self, len: u32);
    fn extra_len(&self) -> u32;
    /// The `extra` buffer (`extra_max` bytes), or `None` if it is NULL.
    fn extra(&mut self) -> Option<&mut [u8]>;
    /// The `name` buffer (`name_max` bytes), or `None` if it is NULL.
    fn name(&mut self) -> Option<&mut [u8]>;
    /// The `comment` buffer (`comm_max` bytes), or `None` if it is NULL.
    fn comment(&mut self) -> Option<&mut [u8]>;
    fn clear(&mut self, field: Field);
    fn set_hcrc(&mut self, hcrc: i32);
}

/// How a run of the state machine ended.
enum Exit {
    /// Stop and account for the call: totals, check value, window, `data_type`.
    Leave(Ret),
    /// Return Z_NEED_DICT at once, with the buffers advanced but nothing else updated (as zlib does).
    NeedDict,
    /// Return without changing anything.
    Now(Ret),
}

/// Why inflate parameters were refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadParams;

/// An inflate stream's state.
pub struct Inflate<A: Alloc> {
    alloc: A,
    mode: Mode,
    /// The current block is the last.
    last: bool,
    wrap: Wrap,
    /// The wrapper and window size `inflateInit2`/`inflateReset2` asked for, which `inflateReset`
    /// restores (zlib 1.4: inflateSync and a windowBits 0 header change `wrap` and `wbits`).
    req_wrap: Wrap,
    req_bits: u32,
    havedict: bool,
    header: Seen,
    /// The running check value (Adler-32 or CRC-32).
    check: u64,
    /// Output so far (for gzip's length trailer).
    total: u64,
    /// log2 of the window size; 0 until the header says.
    wbits: u32,
    window: Window<A::Bytes>,
    /// Input bits not yet used.
    bb: BitBuf,
    /// Bytes of the stored block, match or header field still to go, or the literal to write.
    length: u32,
    offset: u32,
    /// Extra bits of the current length or distance code.
    extra: u32,
    lencode: Table,
    lenbits: u32,
    distcode: Table,
    distbits: u32,
    /// Table entries the current dynamic block's codes take.
    next: usize,
    ncode: usize,
    nlen: usize,
    ndist: usize,
    /// Code lengths read so far.
    have: usize,
    lens: [u16; 320],
    codes: [Entry; ENOUGH],
    /// Bits of the current length/distance pair read so far (`inflateMark`); -1 outside a block.
    back: i32,
    /// The current match's length.
    was: u32,
    /// The caller asked for the gzip header (`inflateGetHeader`).
    head: bool,
}

impl<A: Alloc> core::fmt::Debug for Inflate<A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Inflate")
            .field("mode", &self.mode)
            .field("bits", &self.bb.bits)
            .finish_non_exhaustive()
    }
}

impl<A: Alloc> Inflate<A> {
    /// A stream for `window_bits` as `inflateInit2` takes it: 8..15 for zlib, -8..-15 raw, +16 gzip,
    /// +32 either; 0 takes the size from the zlib header.
    pub fn new(alloc: A, window_bits: i32, f: &mut Fields) -> Result<Self, BadParams> {
        let mut s = Inflate {
            alloc,
            mode: Mode::Header(HeaderMode::Head),
            last: false,
            wrap: Wrap::RAW,
            req_wrap: Wrap::RAW,
            req_bits: 0,
            havedict: false,
            header: Seen::Unseen,
            check: 0,
            total: 0,
            wbits: 0,
            window: Window::new(),
            bb: BitBuf::default(),
            length: 0,
            offset: 0,
            extra: 0,
            lencode: Table::Own(0),
            lenbits: 0,
            distcode: Table::Own(0),
            distbits: 0,
            next: 0,
            ncode: 0,
            nlen: 0,
            ndist: 0,
            have: 0,
            lens: [0; 320],
            codes: [Entry::ZERO; ENOUGH],
            back: -1,
            was: 0,
            head: false,
        };
        s.reset2(window_bits, f)?;
        Ok(s)
    }

    /// The stream's allocator as it is now: the window is taken from it and freed with it
    /// ([`Alloc::renew_bytes`]).
    pub fn renew_alloc(&mut self, alloc: A) {
        self.window.renew(&alloc);
        self.alloc = alloc;
    }

    /// `inflateResetKeep`: start a new stream, keeping the window's buffer and history settings.
    pub fn reset_keep(&mut self, f: &mut Fields) {
        f.total_in = 0;
        f.total_out = 0;
        self.total = 0;
        f.msg = Msg::Clear;
        f.data_type = 0; // zlib 1.4
        if self.wrap.any() {
            f.adler = u64::from(self.wrap.zlib);
        }
        self.mode = Mode::Header(HeaderMode::Head);
        self.last = false;
        self.havedict = false;
        self.header = Seen::Unseen;
        self.head = false;
        self.bb.hold = 0;
        self.bb.bits = 0;
        self.lencode = Table::Own(0);
        self.distcode = Table::Own(0);
        self.next = 0;
        self.back = -1;
    }

    /// `inflateReset`: as zlib 1.4, back to the wrapper and window size asked for.
    pub fn reset(&mut self, f: &mut Fields) {
        self.window.reset();
        if self.wbits != self.req_bits {
            self.window.free();
            self.wbits = self.req_bits;
        }
        self.wrap = self.req_wrap;
        self.reset_keep(f);
    }

    /// `inflateReset2`.
    pub fn reset2(&mut self, window_bits: i32, f: &mut Fields) -> Result<(), BadParams> {
        let (wrap, wbits) = if window_bits < 0 {
            if window_bits < -15 {
                return Err(BadParams);
            }
            (Wrap::RAW, -window_bits)
        } else {
            // zlib's (windowBits >> 4) + 5: 8..15 zlib, +16 gzip, +32 either, each verified; 48 and up
            // fail the size check below.
            let kind = window_bits >> 4;
            let wrap = Wrap {
                zlib: kind != 1,
                gzip: kind >= 1,
                verify: true,
            };
            (
                wrap,
                if window_bits < 48 {
                    window_bits & 15
                } else {
                    window_bits
                },
            )
        };
        if wbits != 0 && !(8..=15).contains(&wbits) {
            return Err(BadParams);
        }
        let wbits = wbits as u32;
        if self.window.is_allocated() && self.wbits != wbits {
            self.window.free();
        }
        self.req_wrap = wrap;
        self.req_bits = wbits;
        self.wrap = wrap;
        self.wbits = wbits;
        self.reset(f);
        Ok(())
    }

    /// `inflatePrime`: insert `bits` bits of `value` ahead of the input; a negative count empties the
    /// bit buffer. Refused (`Err`) beyond 16 bits, or 32 in the buffer.
    pub fn prime(&mut self, bits: i32, value: i32) -> Result<(), BadParams> {
        if bits == 0 {
            return Ok(());
        }
        if bits < 0 {
            self.bb.hold = 0;
            self.bb.bits = 0;
            return Ok(());
        }
        if bits > 16 || self.bb.bits + bits as u32 > 32 {
            return Err(BadParams);
        }
        let value = (i64::from(value) & ((1 << bits) - 1)) as u32;
        // zlib shifts in 32 bits: what would land above bit 31 is lost.
        self.bb.hold += u64::from(value << self.bb.bits);
        self.bb.bits += bits as u32;
        Ok(())
    }

    /// `inflateGetHeader`: fill the caller's header as the gzip header is read. Refused for a stream
    /// that can't be gzip.
    pub fn want_header(&mut self) -> Result<(), BadParams> {
        if !self.wrap.gzip {
            return Err(BadParams);
        }
        self.head = true;
        Ok(())
    }

    /// Whether the caller's header is to be filled in (set by [`Inflate::want_header`], cleared by a
    /// reset).
    pub fn wants_header(&self) -> bool {
        self.head
    }

    /// `inflateSyncPoint`: at the end of a block that a sync or full flush ended.
    pub fn sync_point(&self) -> bool {
        self.mode == Mode::Block(BlockMode::Stored) && self.bb.bits == 0
    }

    /// `inflateValidate`: verify the check value or not.
    pub fn validate(&mut self, check: bool) {
        self.wrap.verify = check && self.wrap.any();
        self.req_wrap.verify = check && self.req_wrap.any();
    }

    /// `inflateMark`: bits of the current code pair read (high 48 bits, -1 outside a block), and how
    /// far through a stored block or match copy the decoder is (low 16).
    pub fn mark(&self) -> i64 {
        let done = match self.mode {
            Mode::Block(BlockMode::Copy) => self.length,
            Mode::Codes(CodesMode::Match) => self.was.wrapping_sub(self.length),
            _ => 0,
        };
        ((i64::from(self.back) as u64) << 16).wrapping_add(u64::from(done)) as i64
    }

    /// `inflateCodesUsed`: table entries the current block's codes take.
    pub fn codes_used(&self) -> u64 {
        self.next as u64
    }

    /// `inflateGetDictionary`: the window's history, oldest first, into `dst` if given; its length.
    pub fn dictionary_len(&self) -> usize {
        self.window.have
    }

    /// The history, oldest byte first, into `dst` ([`Self::dictionary_len`] bytes).
    pub fn copy_dictionary(&self, dst: &mut [u8]) {
        self.window.history(dst);
    }

    /// `inflateSetDictionary`. `Err(StreamError)` if the stream isn't waiting for one (a raw stream
    /// always takes one), `Err(DataError)` if it is not the one the header names.
    pub fn set_dictionary(&mut self, dict: &[u8]) -> Ret {
        if self.wrap.any() && self.mode != Mode::Header(HeaderMode::Dict) {
            return Ret::StreamError;
        }
        if self.mode == Mode::Header(HeaderMode::Dict)
            && adler32::adler32(adler32::INIT, dict) != self.check
        {
            return Ret::DataError;
        }
        if self
            .window
            .update(&mut self.alloc, self.wbits, dict)
            .is_none()
        {
            self.mode = Mode::Mem;
            return Ret::MemError;
        }
        self.havedict = true;
        Ret::Ok
    }

    /// `inflateSync`: skip to the next full-flush point (an empty stored block's `00 00 ff ff`), which
    /// may be in the bit buffer. Ok when found, ready for the block after it.
    pub fn sync(&mut self, io: &mut Io, f: &mut Fields) -> Ret {
        if io.avail_in() == 0 && self.bb.bits < 8 {
            return Ret::BufError;
        }
        if self.mode != Mode::Sync {
            self.mode = Mode::Sync;
            self.bb.drop(self.bb.bits & 7);
            let mut buf = [0u8; 8];
            let mut n = 0;
            while self.bb.bits >= 8 {
                buf[n] = self.bb.hold as u8;
                n += 1;
                self.bb.drop(8);
            }
            self.have = 0;
            sync_search(&mut self.have, &buf[..n]);
        }
        let len = sync_search(&mut self.have, &io.input[io.consumed..]);
        io.consumed += len;
        f.total_in = f.total_in.wrapping_add(len as u64);
        if self.have != 4 {
            return Ret::DataError;
        }
        let (header, total_in, total_out) = (self.header, f.total_in, f.total_out);
        self.reset(f);
        f.total_in = total_in;
        f.total_out = total_out;
        self.header = header;
        // After the reset (zlib 1.4), so the next inflateReset restores what was asked for.
        if header == Seen::Unseen {
            self.wrap = Wrap::RAW; // no header seen: carry on as raw
        } else {
            self.wrap.verify = false; // the check value can't be right now
        }
        if self.wbits == 0 {
            // No header gave the window size: the largest (zlib 1.4; 1.3.1 kept a 1-byte window).
            self.window.free();
            self.wbits = 15;
        }
        self.mode = Mode::Block(BlockMode::Type);
        Ret::Ok
    }

    /// `inflateCopy`: an independent copy, its window from `alloc`. `None` if that refuses.
    pub fn try_clone(&self, mut alloc: A) -> Option<Self> {
        let window = self.window.try_clone(&mut alloc)?;
        Some(Inflate {
            alloc,
            window,
            ..*self
        })
    }

    // The bit buffer.

    /// Have at least `n` bits in the buffer; false if the input runs out first.
    fn need(&mut self, io: &mut Io, n: u32) -> bool {
        self.bb.need(n, || io.take_byte())
    }

    /// Look up the next code in `t` (root `root` bits), pulling input only until the entry's bits are
    /// there. Returns the entry and the bits it takes, without dropping them; `None` if input ran out.
    #[inline(always)]
    fn lookup(&mut self, io: &mut Io, t: Table, root: u32) -> Option<(Entry, u32)> {
        // The table once, and the bit buffer in locals until the code is complete or the input runs out.
        let tab = table(&self.codes, t);
        let mut b = self.bb;
        let mut more = |b: &mut BitBuf| io.take_byte().map(|byte| b.push(byte)).is_some();
        let found = 'look: {
            let here = loop {
                let e = tab[(b.hold as usize) & ((1 << root) - 1)];
                if u32::from(e.bits) <= b.bits {
                    break e;
                }
                if !more(&mut b) {
                    break 'look None;
                }
            };
            let Kind::Link {
                bits: width,
                offset,
            } = here.kind()
            else {
                break 'look Some((here, u32::from(here.bits)));
            };
            let first = u32::from(here.bits);
            loop {
                let index = usize::from(offset) + ((b.hold as usize >> first) & ((1 << width) - 1));
                let e = tab[index];
                if first + u32::from(e.bits) <= b.bits {
                    break 'look Some((e, first + u32::from(e.bits)));
                }
                if !more(&mut b) {
                    break 'look None;
                }
            }
        };
        self.bb = b;
        found
    }

    fn checksum(&self, data: &[u8]) -> u64 {
        if self.header.gzip_check() {
            crc32::crc32(self.check, data)
        } else {
            adler32::adler32(self.check, data)
        }
    }

    /// The gzip header CRC over the low `n` bytes of the bit buffer, if the header has one.
    fn header_crc(&mut self, n: usize) {
        if self.header.gzip_flag(FHCRC) && self.wrap.verify {
            self.check = crc32::crc32(self.check, &self.bb.hold.to_le_bytes()[..n]);
        }
    }

    fn fail(&mut self, f: &mut Fields, msg: &'static CStr) {
        f.msg = Msg::Set(msg);
        self.mode = Mode::Bad;
    }

    /// `inflate`: decode from `io.input` into `io.output`. `head` is the caller's gzip header when
    /// [`Inflate::wants_header`].
    pub fn inflate(
        &mut self,
        io: &mut Io,
        f: &mut Fields,
        flush: Flush,
        mut head: Option<&mut dyn Header>,
    ) -> Ret {
        if self.mode == Mode::Block(BlockMode::Type) {
            self.mode = Mode::Block(BlockMode::TypeDo);
        }
        let start_in = io.consumed;
        // Output before this index is already in the totals and the check value (the trailer check
        // accounts for it early).
        let mut counted = io.produced;
        let ret = match self.run(io, f, flush, &mut head, &mut counted) {
            Exit::Leave(ret) => ret,
            Exit::NeedDict => {
                // zlib 1.4 counts the header's bytes (1.3.1 left them out of total_in).
                f.total_in = f.total_in.wrapping_add((io.consumed - start_in) as u64);
                return Ret::NeedDict;
            }
            Exit::Now(ret) => return ret,
        };
        let recent = &io.output[counted..io.produced];
        let out = recent.len();
        if (self.window.size != 0
            || (out != 0
                && self.mode < Mode::Bad
                && (self.mode < Mode::Trailer(TrailerMode::Check) || flush != Flush::Finish)))
            && self
                .window
                .update(&mut self.alloc, self.wbits, recent)
                .is_none()
        {
            self.mode = Mode::Mem;
            return Ret::MemError;
        }
        let taken = io.consumed - start_in;
        f.total_in = f.total_in.wrapping_add(taken as u64);
        f.total_out = f.total_out.wrapping_add(out as u64);
        self.total = self.total.wrapping_add(out as u64);
        if self.wrap.verify && out != 0 {
            self.check = self.checksum(recent);
            f.adler = self.check;
        }
        f.data_type = self.bb.bits as i32
            + if self.last { 64 } else { 0 }
            + if self.mode == Mode::Block(BlockMode::Type) {
                128
            } else {
                0
            }
            + if matches!(
                self.mode,
                Mode::Codes(CodesMode::LenStart) | Mode::Block(BlockMode::CopyStart)
            ) {
                256
            } else {
                0
            };
        if ((taken == 0 && out == 0) || flush == Flush::Finish) && ret == Ret::Ok {
            Ret::BufError
        } else {
            ret
        }
    }

    fn run(
        &mut self,
        io: &mut Io,
        f: &mut Fields,
        flush: Flush,
        head: &mut Option<&mut dyn Header>,
        counted: &mut usize,
    ) -> Exit {
        loop {
            let exit = match self.mode {
                Mode::Header(m) => self.header(m, io, f, head),
                Mode::Block(m) => self.block(m, io, f, flush),
                Mode::Codes(m) => self.codes(m, io, f),
                Mode::Trailer(m) => self.trailer(m, io, f, counted),
                Mode::Done => Some(Exit::Leave(Ret::StreamEnd)),
                Mode::Bad => Some(Exit::Leave(Ret::DataError)),
                Mode::Mem => Some(Exit::Now(Ret::MemError)),
                Mode::Sync => Some(Exit::Now(Ret::StreamError)),
            };
            if let Some(exit) = exit {
                return exit;
            }
        }
    }

    /// The zlib or gzip header, up to the first block (Head ... Dict). `Some` ends the call.
    fn header(
        &mut self,
        m: HeaderMode,
        io: &mut Io,
        f: &mut Fields,
        head: &mut Option<&mut dyn Header>,
    ) -> Option<Exit> {
        macro_rules! need {
            ($n:expr) => {
                if !self.need(io, $n) {
                    return Some(Exit::Leave(Ret::Ok));
                }
            };
        }
        match m {
            HeaderMode::Head => {
                if !self.wrap.any() {
                    self.mode = Mode::Block(BlockMode::TypeDo);
                    return None;
                }
                need!(16);
                if self.wrap.gzip && self.bb.hold == 0x8b1f {
                    if self.wbits == 0 {
                        self.wbits = 15;
                    }
                    self.check = 0;
                    self.header_crc_always(2);
                    self.bb.clear();
                    self.mode = Mode::Header(HeaderMode::Flags);
                    return None;
                }
                if let Some(h) = head.as_deref_mut() {
                    h.set_done(-1);
                }
                if !self.wrap.zlib
                    || !((self.bb.peek(8) as u64) << 8)
                        .wrapping_add(self.bb.hold >> 8)
                        .is_multiple_of(31)
                {
                    self.fail(f, c"incorrect header check");
                    return None;
                }
                if self.bb.peek(4) != 8 {
                    self.fail(f, c"unknown compression method");
                    return None;
                }
                self.bb.drop(4);
                let len = self.bb.peek(4) + 8;
                // Checked before it is kept, as zlib 1.4 does: zlib 1.3.1 kept an invalid size (up to 23
                // bits) for a stream opened with windowBits 0, and after inflateReset its window, and
                // inflateGetDictionary's length, could exceed the 32 KiB zlib.h promises.
                if len > 15 || (self.wbits != 0 && len > self.wbits) {
                    self.fail(f, c"invalid window size");
                    return None;
                }
                if self.wbits == 0 {
                    self.wbits = len;
                }
                self.header = Seen::Zlib;
                self.check = adler32::INIT;
                f.adler = self.check;
                self.mode = if self.bb.hold & 0x200 != 0 {
                    Mode::Header(HeaderMode::DictId)
                } else {
                    Mode::Block(BlockMode::Type)
                };
                self.bb.clear();
            }
            HeaderMode::Flags => {
                need!(16);
                let (method, flags) = (self.bb.hold as u8, (self.bb.hold >> 8) as u8);
                self.header = Seen::Gzip { method, flags };
                if method != 8 {
                    self.fail(f, c"unknown compression method");
                    return None;
                }
                if flags & 0xe0 != 0 {
                    self.fail(f, c"unknown header flags set");
                    return None;
                }
                if let Some(h) = head.as_deref_mut() {
                    h.set_text(((self.bb.hold >> 8) & 1) as i32);
                }
                self.header_crc(2);
                self.bb.clear();
                self.mode = Mode::Header(HeaderMode::Time);
            }
            HeaderMode::Time => {
                need!(32);
                if let Some(h) = head.as_deref_mut() {
                    h.set_time(self.bb.hold);
                }
                self.header_crc(4);
                self.bb.clear();
                self.mode = Mode::Header(HeaderMode::Os);
            }
            HeaderMode::Os => {
                need!(16);
                if let Some(h) = head.as_deref_mut() {
                    h.set_os((self.bb.hold & 0xff) as i32, (self.bb.hold >> 8) as i32);
                }
                self.header_crc(2);
                self.bb.clear();
                self.mode = Mode::Header(HeaderMode::ExtraLen);
            }
            HeaderMode::ExtraLen => {
                if self.header.gzip_flag(FEXTRA) {
                    need!(16);
                    self.length = self.bb.hold as u32;
                    if let Some(h) = head.as_deref_mut() {
                        h.set_extra_len(self.bb.hold as u32);
                    }
                    self.header_crc(2);
                    self.bb.clear();
                } else if let Some(h) = head.as_deref_mut() {
                    h.clear(Field::Extra);
                }
                self.mode = Mode::Header(HeaderMode::Extra);
            }
            HeaderMode::Extra => {
                if self.header.gzip_flag(FEXTRA) {
                    let n = (self.length as usize).min(io.avail_in());
                    if n > 0 {
                        let data = &io.input[io.consumed..io.consumed + n];
                        if let Some(h) = head.as_deref_mut() {
                            // Where this part goes: the field's length less what is still to come.
                            let at = h.extra_len().wrapping_sub(self.length) as usize;
                            if let Some(buf) = h.extra()
                                && at < buf.len()
                            {
                                let m = n.min(buf.len() - at);
                                buf[at..at + m].copy_from_slice(&data[..m]);
                            }
                        }
                        if self.header.gzip_flag(FHCRC) && self.wrap.verify {
                            self.check = crc32::crc32(self.check, data);
                        }
                        io.consumed += n;
                        self.length -= n as u32;
                    }
                    if self.length != 0 {
                        return Some(Exit::Leave(Ret::Ok));
                    }
                }
                self.length = 0;
                self.mode = Mode::Header(HeaderMode::Name);
            }
            HeaderMode::Name | HeaderMode::Comment => {
                let (flag, field) = if self.mode == Mode::Header(HeaderMode::Name) {
                    (FNAME, Field::Name)
                } else {
                    (FCOMMENT, Field::Comment)
                };
                if self.header.gzip_flag(flag) {
                    let rest = &io.input[io.consumed..];
                    if rest.is_empty() {
                        return Some(Exit::Leave(Ret::Ok));
                    }
                    // Up to and including the terminating zero, or all there is.
                    let n = rest
                        .iter()
                        .position(|&b| b == 0)
                        .map_or(rest.len(), |i| i + 1);
                    let text = &rest[..n];
                    if let Some(h) = head.as_deref_mut() {
                        let buf = if field == Field::Name {
                            h.name()
                        } else {
                            h.comment()
                        };
                        if let Some(buf) = buf {
                            let at = (self.length as usize).min(buf.len());
                            let m = n.min(buf.len() - at);
                            buf[at..at + m].copy_from_slice(&text[..m]);
                            self.length += m as u32;
                        }
                    }
                    if self.header.gzip_flag(FHCRC) && self.wrap.verify {
                        self.check = crc32::crc32(self.check, text);
                    }
                    io.consumed += n;
                    if text[n - 1] != 0 {
                        return Some(Exit::Leave(Ret::Ok));
                    }
                } else if let Some(h) = head.as_deref_mut() {
                    h.clear(field);
                }
                self.length = 0;
                self.mode = if self.mode == Mode::Header(HeaderMode::Name) {
                    Mode::Header(HeaderMode::Comment)
                } else {
                    Mode::Header(HeaderMode::HeaderCrc)
                };
            }
            HeaderMode::HeaderCrc => {
                if self.header.gzip_flag(FHCRC) {
                    need!(16);
                    if self.wrap.verify && self.bb.hold != self.check & 0xffff {
                        self.fail(f, c"header crc mismatch");
                        return None;
                    }
                    self.bb.clear();
                }
                if let Some(h) = head.as_deref_mut() {
                    h.set_hcrc(i32::from(self.header.gzip_flag(FHCRC)));
                    h.set_done(1);
                }
                self.check = 0;
                f.adler = 0;
                self.mode = Mode::Block(BlockMode::Type);
            }
            HeaderMode::DictId => {
                need!(32);
                self.check = u64::from((self.bb.hold as u32).swap_bytes());
                f.adler = self.check;
                self.bb.clear();
                self.mode = Mode::Header(HeaderMode::Dict);
            }
            HeaderMode::Dict => {
                if !self.havedict {
                    return Some(Exit::NeedDict);
                }
                self.check = adler32::INIT;
                f.adler = self.check;
                self.mode = Mode::Block(BlockMode::Type);
            }
        }
        None
    }

    /// A block's header: its type, a stored block's copy, a dynamic block's code lengths and tables. `Some` ends the call.
    fn block(&mut self, m: BlockMode, io: &mut Io, f: &mut Fields, flush: Flush) -> Option<Exit> {
        macro_rules! need {
            ($n:expr) => {
                if !self.need(io, $n) {
                    return Some(Exit::Leave(Ret::Ok));
                }
            };
        }
        match m {
            BlockMode::Type | BlockMode::TypeDo => {
                // Reached in this call (Type), a Z_BLOCK or Z_TREES call stops before the block
                // header; otherwise the header is read with the mode left as it is, which
                // `data_type` shows if the input runs out first.
                if self.mode == Mode::Block(BlockMode::Type)
                    && matches!(flush, Flush::Block | Flush::Trees)
                {
                    return Some(Exit::Leave(Ret::Ok));
                }
                if self.last {
                    self.bb.drop(self.bb.bits & 7);
                    self.mode = Mode::Trailer(TrailerMode::Check);
                    return None;
                }
                need!(3);
                self.last = self.bb.take(1) == 1;
                match self.bb.peek(2) {
                    0 => self.mode = Mode::Block(BlockMode::Stored),
                    1 => {
                        self.lencode = Table::FixedLengths;
                        self.lenbits = 9;
                        self.distcode = Table::FixedDistances;
                        self.distbits = 5;
                        self.mode = Mode::Codes(CodesMode::LenStart);
                        if flush == Flush::Trees {
                            self.bb.drop(2);
                            return Some(Exit::Leave(Ret::Ok));
                        }
                    }
                    2 => self.mode = Mode::Block(BlockMode::Table),
                    _ => self.fail(f, c"invalid block type"),
                }
                self.bb.drop(2);
            }
            BlockMode::Stored => {
                self.bb.drop(self.bb.bits & 7);
                need!(32);
                if self.bb.hold & 0xffff != (self.bb.hold >> 16) ^ 0xffff {
                    self.fail(f, c"invalid stored block lengths");
                    return None;
                }
                self.length = (self.bb.hold & 0xffff) as u32;
                self.bb.clear();
                self.mode = Mode::Block(BlockMode::CopyStart);
                if flush == Flush::Trees {
                    return Some(Exit::Leave(Ret::Ok));
                }
            }
            BlockMode::CopyStart => self.mode = Mode::Block(BlockMode::Copy),
            BlockMode::Copy => {
                if self.length == 0 {
                    self.mode = Mode::Block(BlockMode::Type);
                    return None;
                }
                let n = (self.length as usize)
                    .min(io.avail_in())
                    .min(io.avail_out());
                if n == 0 {
                    return Some(Exit::Leave(Ret::Ok));
                }
                io.output[io.produced..io.produced + n]
                    .copy_from_slice(&io.input[io.consumed..io.consumed + n]);
                io.consumed += n;
                io.produced += n;
                self.length -= n as u32;
            }
            BlockMode::Table => {
                need!(14);
                self.nlen = self.bb.take(5) as usize + 257;
                self.ndist = self.bb.take(5) as usize + 1;
                self.ncode = self.bb.take(4) as usize + 4;
                if self.nlen > 286 || self.ndist > 30 {
                    self.fail(f, c"too many length or distance symbols");
                    return None;
                }
                self.have = 0;
                self.mode = Mode::Block(BlockMode::CodeLengthLengths);
            }
            BlockMode::CodeLengthLengths => {
                while self.have < self.ncode {
                    need!(3);
                    self.lens[ORDER[self.have]] = self.bb.take(3) as u16;
                    self.have += 1;
                }
                for &i in &ORDER[self.have..] {
                    self.lens[i] = 0;
                }
                self.have = 19;
                self.next = 0;
                self.lencode = Table::Own(0);
                match tables::build(CodeSet::CodeLengths, &self.lens[..19], 7, &mut self.codes) {
                    Ok(built) => {
                        self.lenbits = built.root;
                        self.next = built.used;
                    }
                    Err(_) => {
                        self.lenbits = 7;
                        self.fail(f, c"invalid code lengths set");
                        return None;
                    }
                }
                self.have = 0;
                self.mode = Mode::Block(BlockMode::CodeLengths);
            }
            BlockMode::CodeLengths => {
                let total = self.nlen + self.ndist;
                while self.have < total {
                    let Some((here, used)) = self.lookup(io, self.lencode, self.lenbits) else {
                        return Some(Exit::Leave(Ret::Ok));
                    };
                    let symbol = here.code_length();
                    if symbol < 16 {
                        self.bb.drop(used);
                        self.lens[self.have] = symbol;
                        self.have += 1;
                        continue;
                    }
                    let (len, repeat) = match symbol {
                        16 => {
                            need!(used + 2);
                            self.bb.drop(used);
                            if self.have == 0 {
                                self.fail(f, c"invalid bit length repeat");
                                break;
                            }
                            (self.lens[self.have - 1], 3 + self.bb.take(2) as usize)
                        }
                        17 => {
                            need!(used + 3);
                            self.bb.drop(used);
                            (0, 3 + self.bb.take(3) as usize)
                        }
                        _ => {
                            need!(used + 7);
                            self.bb.drop(used);
                            (0, 11 + self.bb.take(7) as usize)
                        }
                    };
                    if self.have + repeat > total {
                        self.fail(f, c"invalid bit length repeat");
                        break;
                    }
                    self.lens[self.have..self.have + repeat].fill(len);
                    self.have += repeat;
                }
                if self.mode == Mode::Bad {
                    return None;
                }
                if self.lens[256] == 0 {
                    self.fail(f, c"invalid code -- missing end-of-block");
                    return None;
                }
                self.next = 0;
                self.lencode = Table::Own(0);
                self.lenbits = 9;
                let (nlen, ndist) = (self.nlen, self.ndist);
                match tables::build(CodeSet::Lengths, &self.lens[..nlen], 9, &mut self.codes) {
                    Ok(built) => {
                        self.lenbits = built.root;
                        self.next = built.used;
                    }
                    Err(_) => {
                        self.fail(f, c"invalid literal/lengths set");
                        return None;
                    }
                }
                self.distcode = Table::Own(self.next);
                self.distbits = 6;
                let at = self.next;
                match tables::build(
                    CodeSet::Distances,
                    &self.lens[nlen..nlen + ndist],
                    6,
                    &mut self.codes[at..],
                ) {
                    Ok(built) => {
                        self.distbits = built.root;
                        self.next += built.used;
                    }
                    Err(_) => {
                        self.fail(f, c"invalid distances set");
                        return None;
                    }
                }
                self.mode = Mode::Codes(CodesMode::LenStart);
                if flush == Flush::Trees {
                    return Some(Exit::Leave(Ret::Ok));
                }
            }
        }
        None
    }

    /// A block's codes: literals and matches, by the fast loops while there is room, else one at a time. `Some` ends the call.
    fn codes(&mut self, m: CodesMode, io: &mut Io, f: &mut Fields) -> Option<Exit> {
        macro_rules! need {
            ($n:expr) => {
                if !self.need(io, $n) {
                    return Some(Exit::Leave(Ret::Ok));
                }
            };
        }
        match m {
            CodesMode::LenStart => self.mode = Mode::Codes(CodesMode::Len),
            CodesMode::Len => {
                if io.avail_in() >= 6 && io.avail_out() >= 258 {
                    self.fast(io, f);
                    if self.mode == Mode::Block(BlockMode::Type) {
                        self.back = -1;
                    }
                    return None;
                }
                // Less than 258 bytes of room: whole symbols in a tight loop while they fit, then the
                // code-at-a-time path below from where it stopped (see decode::small).
                if io.avail_in() >= 8 && io.avail_out() > 0 && self.small(io) > 0 {
                    return None;
                }
                self.back = 0;
                let Some((mut here, mut used)) = self.lookup(io, self.lencode, self.lenbits) else {
                    return Some(Exit::Leave(Ret::Ok));
                };
                // A run of literals with room for them: each written as Mode::Codes(CodesMode::Lit) would, then the
                // next code read as Mode::Codes(CodesMode::Len) would (back from 0), without going round the modes.
                // (The fast loop's condition can't become true here: input and room only shrink.)
                // A literal without room is kept in Mode::Codes(CodesMode::Lit), as before.
                while let Kind::Literal(v) = here.kind() {
                    if io.avail_out() == 0 {
                        break;
                    }
                    self.bb.drop(used);
                    io.output[io.produced] = v as u8;
                    io.produced += 1;
                    self.back = 0;
                    let Some(next) = self.lookup(io, self.lencode, self.lenbits) else {
                        return Some(Exit::Leave(Ret::Ok));
                    };
                    (here, used) = next;
                }
                self.bb.drop(used);
                self.back += used as i32;
                match here.kind() {
                    Kind::Literal(v) => {
                        self.length = u32::from(v);
                        self.mode = Mode::Codes(CodesMode::Lit);
                    }
                    Kind::Base { base, extra } => {
                        self.length = u32::from(base);
                        self.extra = u32::from(extra);
                        self.mode = Mode::Codes(CodesMode::LenExtra);
                    }
                    Kind::EndOfBlock => {
                        self.back = -1;
                        self.mode = Mode::Block(BlockMode::Type);
                    }
                    Kind::Invalid | Kind::Link { .. } => {
                        self.fail(f, c"invalid literal/length code")
                    }
                }
            }
            CodesMode::LenExtra => {
                if self.extra != 0 {
                    need!(self.extra);
                    self.length += self.bb.take(self.extra);
                    self.back += self.extra as i32;
                }
                self.was = self.length;
                self.mode = Mode::Codes(CodesMode::Dist);
            }
            CodesMode::Dist => {
                let Some((here, used)) = self.lookup(io, self.distcode, self.distbits) else {
                    return Some(Exit::Leave(Ret::Ok));
                };
                self.bb.drop(used);
                self.back += used as i32;
                let Kind::Base { base, extra } = here.kind() else {
                    self.fail(f, c"invalid distance code");
                    return None;
                };
                self.offset = u32::from(base);
                self.extra = u32::from(extra);
                self.mode = Mode::Codes(CodesMode::DistExtra);
            }
            CodesMode::DistExtra => {
                if self.extra != 0 {
                    need!(self.extra);
                    self.offset += self.bb.take(self.extra);
                    self.back += self.extra as i32;
                }
                self.mode = Mode::Codes(CodesMode::Match);
            }
            CodesMode::Match => {
                let left = io.avail_out();
                if left == 0 {
                    return Some(Exit::Leave(Ret::Ok));
                }
                let dist = self.offset as usize;
                if dist > io.produced + self.window.have {
                    self.fail(f, c"invalid distance too far back");
                    return None;
                }
                let n = (self.length as usize).min(left);
                copy_match(
                    io.output,
                    io.produced,
                    &History::Window(self.window.ring()),
                    dist,
                    n,
                );
                io.produced += n;
                self.length -= n as u32;
                if self.length == 0 {
                    self.mode = Mode::Codes(CodesMode::Len);
                }
            }
            CodesMode::Lit => {
                if io.avail_out() == 0 {
                    return Some(Exit::Leave(Ret::Ok));
                }
                io.output[io.produced] = self.length as u8;
                io.produced += 1;
                self.mode = Mode::Codes(CodesMode::Len);
            }
        }
        None
    }

    /// The check value and the gzip length after the last block. `Some` ends the call.
    fn trailer(
        &mut self,
        m: TrailerMode,
        io: &mut Io,
        f: &mut Fields,
        counted: &mut usize,
    ) -> Option<Exit> {
        macro_rules! need {
            ($n:expr) => {
                if !self.need(io, $n) {
                    return Some(Exit::Leave(Ret::Ok));
                }
            };
        }
        match m {
            TrailerMode::Check => {
                if self.wrap.any() {
                    need!(32);
                    let recent = &io.output[*counted..io.produced];
                    f.total_out = f.total_out.wrapping_add(recent.len() as u64);
                    self.total = self.total.wrapping_add(recent.len() as u64);
                    if self.wrap.verify && !recent.is_empty() {
                        self.check = self.checksum(recent);
                        f.adler = self.check;
                    }
                    *counted = io.produced;
                    let trailer = if self.header.gzip_check() {
                        self.bb.hold
                    } else {
                        u64::from((self.bb.hold as u32).swap_bytes())
                    };
                    if self.wrap.verify && trailer != self.check {
                        self.fail(f, c"incorrect data check");
                        return None;
                    }
                    self.bb.clear();
                }
                self.mode = Mode::Trailer(TrailerMode::Length);
            }
            TrailerMode::Length => {
                if self.wrap.any() && self.header.gzip_check() {
                    need!(32);
                    if self.wrap.verify && self.bb.hold != self.total & 0xffff_ffff {
                        self.fail(f, c"incorrect length check");
                        return None;
                    }
                    self.bb.clear();
                }
                self.mode = Mode::Done;
            }
        }
        None
    }

    /// The gzip magic's CRC: always taken (the header CRC flag isn't known yet).
    fn header_crc_always(&mut self, n: usize) {
        self.check = crc32::crc32(self.check, &self.bb.hold.to_le_bytes()[..n]);
    }

    /// [`decode::small`] over this call's buffers and the window: the literals and matches written.
    fn small(&mut self, io: &mut Io) -> usize {
        self.decode(io, decode::small)
    }

    /// The fast loop ([`decode::fast`]) over this call's buffers and the window.
    fn fast(&mut self, io: &mut Io, f: &mut Fields) {
        let stop = self.decode(io, decode::fast);
        match stop {
            Stop::Space => {}
            Stop::EndOfBlock => self.mode = Mode::Block(BlockMode::Type),
            Stop::Error(msg) => self.fail(f, msg),
        }
    }

    /// Run a decoder over this call's buffers, the current block's tables and the window, carrying the
    /// input and output positions and the bit buffer in and back out.
    #[inline(always)]
    fn decode<R>(
        &mut self,
        io: &mut Io,
        run: impl FnOnce(&mut decode::Fast, &[Entry], u32, &[Entry], u32, &History) -> R,
    ) -> R {
        let mut x = decode::Fast {
            input: io.input,
            pos: io.consumed,
            output: &mut *io.output,
            out: io.produced,
            hold: self.bb.hold,
            bits: self.bb.bits,
        };
        let r = run(
            &mut x,
            table(&self.codes, self.lencode),
            self.lenbits,
            table(&self.codes, self.distcode),
            self.distbits,
            &History::Window(self.window.ring()),
        );
        (io.consumed, io.produced, self.bb.hold, self.bb.bits) = (x.pos, x.out, x.hold, x.bits);
        r
    }
}

/// Look for `00 00 ff ff` in `buf`; `got` is how much of it was seen so far (0..=4). Returns the bytes
/// looked at: up to the end of the pattern, or all of `buf`.
fn sync_search(got: &mut usize, buf: &[u8]) -> usize {
    let mut n = 0;
    while n < buf.len() && *got < 4 {
        let want = if *got < 2 { 0 } else { 0xff };
        *got = if buf[n] == want {
            *got + 1
        } else if buf[n] != 0 {
            0
        } else {
            4 - *got
        };
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests;
