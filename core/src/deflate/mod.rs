//! deflate: compression into zlib, gzip or raw deflate streams, with output identical to zlib's.
//!
//! The output is fixed by zlib's decisions: which matches its search takes (see `lz`), where it ends
//! blocks and how it codes them (see `trees`), and how the stream's header, flushes and trailer
//! follow from the caller's calls. Those decisions are kept; how they are reached is this crate's.

mod bits;
mod compress;
mod lz;
mod trees;

use core::ffi::CStr;

use crate::adler32::{self, adler32};
use crate::alloc::{Alloc, Buffer};
use crate::crc32::crc32;
use crate::stream::{Fields, Flush, Io, Msg, Ret};
use bits::Pending;
use lz::{Lz, MIN_MATCH, Search, Sum};
use trees::Trees;

pub use trees::{Z_BINARY, Z_TEXT, Z_UNKNOWN};

/// The `strategy` argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Strategy {
    Default,
    Filtered,
    HuffmanOnly,
    Rle,
    Fixed,
}

impl Strategy {
    pub fn from_code(code: i32) -> Option<Strategy> {
        Some(match code {
            0 => Strategy::Default,
            1 => Strategy::Filtered,
            2 => Strategy::HuffmanOnly,
            3 => Strategy::Rle,
            4 => Strategy::Fixed,
            _ => return None,
        })
    }
}

/// The stream format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wrap {
    Raw,
    Zlib,
    Gzip,
}

/// The gzip header the caller supplied (deflateSetHeader), read as zlib reads it: while it writes it.
pub trait GzHeader {
    fn text(&self) -> bool;
    fn time(&self) -> u64;
    fn os(&self) -> i32;
    fn hcrc(&self) -> bool;
    /// `extra_len` as given.
    fn extra_len(&self) -> u32;
    /// The extra field (`extra_len & 0xffff` bytes), if there is one.
    fn extra(&self) -> Option<&[u8]>;
    fn name(&self) -> Option<&CStr>;
    fn comment(&self) -> Option<&CStr>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadParams;

/// Checked `deflateInit2` parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    level: i32,
    wrap: Wrap,
    w_bits: u32,
    mem_level: u32,
    strategy: Strategy,
}

impl Config {
    /// zlib's parameter rules: level -1 is 6; window bits 8..15 (negative raw, +16 gzip; 8 only for a
    /// zlib stream, and then made 9); memory level 1..9; method 8.
    pub fn new(
        level: i32,
        method: i32,
        window_bits: i32,
        mem_level: i32,
        strategy: i32,
    ) -> Result<Config, BadParams> {
        let level = if level == -1 { 6 } else { level };
        let (wrap, bits) = if window_bits < 0 {
            if window_bits < -15 {
                return Err(BadParams);
            }
            (Wrap::Raw, -window_bits)
        } else if window_bits > 15 {
            (Wrap::Gzip, window_bits - 16)
        } else {
            (Wrap::Zlib, window_bits)
        };
        let strategy = Strategy::from_code(strategy).ok_or(BadParams)?;
        if !(1..=9).contains(&mem_level)
            || method != 8
            || !(8..=15).contains(&bits)
            || !(0..=9).contains(&level)
            || (bits == 8 && wrap != Wrap::Zlib)
        {
            return Err(BadParams);
        }
        // zlib doesn't use a 256-byte window.
        let w_bits = if bits == 8 { 9 } else { bits as u32 };
        Ok(Config {
            level,
            wrap,
            w_bits,
            mem_level: mem_level as u32,
            strategy,
        })
    }
}

/// How compression is done at a level (zlib's configuration table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Func {
    Stored,
    Fast,
    Slow,
}

fn level_config(level: i32) -> (Search, Func) {
    let (good, lazy, nice, chain, func) = match level {
        0 => (0, 0, 0, 0, Func::Stored),
        1 => (4, 4, 8, 4, Func::Fast),
        2 => (4, 5, 16, 8, Func::Fast),
        3 => (4, 6, 32, 32, Func::Fast),
        4 => (4, 4, 16, 16, Func::Slow),
        5 => (8, 16, 32, 32, Func::Slow),
        6 => (8, 16, 128, 128, Func::Slow),
        7 => (8, 32, 128, 256, Func::Slow),
        8 => (32, 128, 258, 1024, Func::Slow),
        _ => (32, 258, 258, 4096, Func::Slow),
    };
    (
        Search {
            good,
            lazy,
            nice,
            chain,
        },
        func,
    )
}

/// Where the stream is: before or in its header, compressing, or finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Init,
    Gzip,
    Extra,
    Name,
    Comment,
    Hcrc,
    Busy,
    Finish,
}

/// The previous call's flush, for telling a repeated flush from a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Last {
    /// No deflate call since the reset.
    Start,
    /// The last call ran out of output: the next may repeat it.
    Retry,
    /// The rank of the last call's flush (`rank`).
    Was(i32),
}

/// A flush's place in zlib's order: none, block, partial, sync, full, finish. `None` for Z_TREES,
/// which deflate refuses.
fn rank(f: Flush) -> Option<i32> {
    match f {
        Flush::None => Some(0),
        Flush::Block => Some(1),
        Flush::Partial => Some(2),
        Flush::Sync => Some(4),
        Flush::Full => Some(6),
        Flush::Finish => Some(8),
        Flush::Trees => None,
    }
}

impl Last {
    /// The rank of the last flush, below every flush's when there is none to compare with.
    fn rank(self) -> i32 {
        match self {
            Last::Start | Last::Retry => -1,
            Last::Was(r) => r,
        }
    }
}

/// How a strategy left the block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Block {
    /// Needs more input or more output.
    NeedMore,
    /// A flush is done.
    Done,
    /// The last block is started; output is still to be written.
    FinishStarted,
    FinishDone,
}

fn retry(last: &mut Last) -> Ret {
    *last = Last::Retry;
    Ret::Ok
}

const STORED_HEADER_BITS: u32 = 42;
/// The gzip header's operating system, as C zlib sets it: 19 on Apple platforms (`__APPLE__`), else 3 (Unix).
pub const OS_CODE: u8 = if cfg!(target_vendor = "apple") { 19 } else { 3 };

/// A deflate stream. Fields that hold buffers come first, in the order zlib frees them.
#[derive(Debug)]
pub struct Deflate<A: Alloc> {
    pending: Pending<A::Bytes>,
    lz: Lz<A::Bytes, A::Words>,
    trees: Trees,
    status: Status,
    wrap: Wrap,
    /// The trailer is written (zlib negates `wrap`; reset clears this).
    trailer_done: bool,
    /// How far into the gzip header's extra field or name a call stopped.
    gzindex: usize,
    last_flush: Last,
    level: i32,
    strategy: Strategy,
    search: Search,
    // The lazy match search's state.
    match_length: usize,
    prev_length: usize,
    prev_match: usize,
    match_available: bool,
    /// At level 0: window slides not yet applied to the chains (2: clear them).
    matches: u8,
}

/// The length-dependent part of zlib's bounds: `len` plus its shifts by 12, 14 and 25. Every bound
/// stops at `u64::MAX` rather than wrap, as zlib 1.4's do.
pub(crate) fn bound_terms(len: u64) -> u64 {
    len.saturating_add(len >> 12)
        .saturating_add(len >> 14)
        .saturating_add(len >> 25)
}

/// The default `deflateBound`, for a stream it can't read: the larger bound plus a gzip wrapper.
pub fn bound_without_state(source_len: u64) -> u64 {
    let (fixed, stored) = worst_cases(source_len);
    fixed.max(stored).saturating_add(18)
}

fn worst_cases(n: u64) -> (u64, u64) {
    let fixed = n
        .saturating_add(n >> 3)
        .saturating_add(n >> 8)
        .saturating_add(n >> 9)
        .saturating_add(4);
    let stored = n
        .saturating_add(n >> 5)
        .saturating_add(n >> 7)
        .saturating_add(n >> 11)
        .saturating_add(7);
    (fixed, stored)
}

/// Allocate the four buffers as zlib does: all are asked for, in its order; if any is refused, the
/// others are freed, last first.
#[allow(clippy::type_complexity)]
fn buffers<A: Alloc>(
    alloc: &mut A,
    w_bits: u32,
    hash_bits: u32,
    lit_bufsize: usize,
) -> Option<(A::Bytes, A::Words, A::Words, A::Bytes)> {
    let window = alloc.bytes(1 << w_bits, 2);
    let prev = alloc.words(1 << w_bits);
    let head = alloc.words(1 << hash_bits);
    let pending = alloc.bytes(lit_bufsize, 4);
    match (window, prev, head, pending) {
        (Some(w), Some(p), Some(h), Some(b)) => Some((w, p, h, b)),
        (w, p, h, b) => {
            drop(b);
            drop(h);
            drop(p);
            drop(w);
            None
        }
    }
}

impl<A: Alloc> Deflate<A> {
    #[cfg(test)]
    fn lz_window_len(&self) -> usize {
        self.lz.window.len()
    }

    /// deflateInit2 after the checks: allocate, then reset. On a refusal `msg` is set as zlib sets it.
    pub fn new(mut alloc: A, c: Config, f: &mut Fields) -> Option<Self> {
        let hash_bits = c.mem_level + 7;
        let lit_bufsize = 1usize << (c.mem_level + 6);
        let Some((window, prev, head, pending)) =
            buffers(&mut alloc, c.w_bits, hash_bits, lit_bufsize)
        else {
            f.msg = Msg::Set(c"insufficient memory");
            return None;
        };
        let (search, _) = level_config(c.level);
        let mut d = Deflate {
            pending: Pending::new(pending, lit_bufsize),
            lz: Lz::new(window, prev, head, c.w_bits, hash_bits),
            trees: Trees::default(),
            status: Status::Init,
            wrap: c.wrap,
            trailer_done: false,
            gzindex: 0,
            last_flush: Last::Start,
            level: c.level,
            strategy: c.strategy,
            search,
            match_length: MIN_MATCH - 1,
            prev_length: MIN_MATCH - 1,
            prev_match: 0,
            match_available: false,
            matches: 0,
        };
        d.reset(f);
        Some(d)
    }

    /// deflateCopy: the same state in buffers from `alloc`.
    pub fn try_clone(&self, mut alloc: A) -> Option<Self> {
        let lit_bufsize = self.pending.capacity() / 4;
        let (window, prev, head, mut pending) =
            buffers(&mut alloc, self.lz.w_bits, self.lz.hash_bits(), lit_bufsize)?;
        let held = self.pending.buffer();
        pending.ensure(held.len());
        pending[..held.len()].copy_from_slice(held);
        Some(Deflate {
            pending: self.pending.with_buffer(pending),
            lz: self.lz.copy_into(window, prev, head),
            trees: self.trees.clone(),
            ..*self
        })
    }

    /// deflateResetKeep: a new stream with the same parameters and history.
    pub fn reset_keep(&mut self, f: &mut Fields) {
        f.total_in = 0;
        f.total_out = 0;
        f.msg = Msg::Clear;
        f.data_type = Z_UNKNOWN;
        self.pending.reset();
        self.pending.clear_symbols();
        self.trailer_done = false;
        self.status = if self.wrap == Wrap::Gzip {
            Status::Gzip
        } else {
            Status::Init
        };
        f.adler = if self.wrap == Wrap::Gzip {
            0
        } else {
            adler32::INIT
        };
        self.last_flush = Last::Start;
        self.trees.new_block();
        // zlib 1.4 (1.3.1 kept too much mid-stream, reading outside the window): keep the window and
        // the hash, drop the input not yet compressed (and the strings made of it) and any match in
        // progress. Level 0's hash work is kept.
        if self.level != 0 {
            self.matches = 0;
        }
        self.lz.block_start = self.lz.strstart as isize;
        self.lz.forget_strings_over_lookahead();
        self.lz.lookahead = 0;
        self.match_length = MIN_MATCH - 1;
        self.prev_length = MIN_MATCH - 1;
        self.match_available = false;
    }

    /// The stream's allocator as it is now: the buffers are freed with it ([`Alloc::renew_bytes`]).
    pub fn renew_alloc(&mut self, alloc: &A) {
        self.pending.renew(alloc);
        self.lz.renew(alloc);
    }

    /// deflateReset: a new stream, forgetting the history.
    pub fn reset(&mut self, f: &mut Fields) {
        self.reset_keep(f);
        self.matches = 0;
        self.lz.reset();
        self.search = level_config(self.level).0;
        self.match_length = MIN_MATCH - 1;
        self.prev_length = MIN_MATCH - 1;
        self.match_available = false;
    }

    /// Whether a gzip header may be set: a gzip stream whose trailer isn't written yet (zlib's
    /// `wrap == 2`, which deflate negates when it writes the trailer).
    pub fn takes_gzip_header(&self) -> bool {
        self.wrap == Wrap::Gzip && !self.trailer_done
    }

    /// deflateEnd's result: ending while compressing loses data.
    pub fn end_status(&self) -> Ret {
        if self.status == Status::Busy {
            Ret::DataError
        } else {
            Ret::Ok
        }
    }

    /// deflatePending: bytes and bits not yet given to the caller.
    pub fn pending(&self) -> (usize, u32) {
        (self.pending.len(), self.pending.bit_count())
    }

    /// deflatePrime: insert `bits` (0..=16) low bits of `value`.
    ///
    /// zlib checks only that the drained output stays clear of the symbols. When the pending output
    /// is near the end of its buffer (level 0 can fill it), the bits' bytes then go past the buffer,
    /// or the next drain reads past it. Here that is Z_BUF_ERROR, which zlib.h documents for "not
    /// enough room in the internal buffer".
    pub fn prime(&mut self, bits: i32, value: i32) -> Ret {
        self.pending.ready();
        if !(0..=16).contains(&bits) || !self.pending.prime_room() {
            return Ret::BufError;
        }
        if !self.pending.bits_fit(bits as u32) {
            return Ret::BufError;
        }
        let mask = ((1u32 << bits) - 1) as i32;
        self.pending.send((value & mask) as u32, bits as u32);
        self.pending.flush_bits();
        Ret::Ok
    }

    /// deflateTune: the search parameters, as given.
    pub fn tune(&mut self, good: i32, lazy: i32, nice: i32, chain: i32) {
        self.search = Search {
            good: good as u32,
            lazy: lazy as u32,
            nice,
            chain: chain as u32,
        };
    }

    /// The check value reading input updates.
    fn sum(&self) -> Sum {
        match (self.wrap, self.trailer_done) {
            (Wrap::Zlib, false) => Sum::Adler,
            (Wrap::Gzip, false) => Sum::Crc,
            _ => Sum::None,
        }
    }

    /// deflateSetDictionary.
    pub fn set_dictionary(&mut self, dict: &[u8], f: &mut Fields) -> Ret {
        let (zlib, gzip) = (
            self.wrap == Wrap::Zlib && !self.trailer_done,
            self.wrap == Wrap::Gzip && !self.trailer_done,
        );
        // A raw stream refuses, too, while input it took in is in the window but not yet in a block.
        let raw_pending =
            self.wrap == Wrap::Raw && self.lz.strstart as isize != self.lz.block_start;
        if gzip || (zlib && self.status != Status::Init) || self.lz.lookahead != 0 || raw_pending {
            return Ret::StreamError;
        }
        if zlib {
            f.adler = adler32(f.adler, dict);
        }
        let w = self.lz.w_size;
        let mut dict = dict;
        if dict.len() >= w {
            if self.wrap == Wrap::Raw {
                self.lz.clear_hash();
                self.lz.strstart = 0;
                self.lz.block_start = 0;
                self.lz.insert = 0;
            }
            dict = &dict[dict.len() - w..];
        }
        // The dictionary goes in as input, unchecked (zlib counts it in total_in).
        let mut io = Io::new(dict, &mut []);
        self.lz.fill(&mut io, f, Sum::None);
        while self.lz.lookahead >= MIN_MATCH {
            let end = self.lz.strstart + self.lz.lookahead - (MIN_MATCH - 1);
            for at in self.lz.strstart..end {
                self.lz.insert(at);
            }
            self.lz.strstart = end;
            self.lz.lookahead = MIN_MATCH - 1;
            self.lz.fill(&mut io, f, Sum::None);
        }
        self.lz.strstart += self.lz.lookahead;
        self.lz.block_start = self.lz.strstart as isize;
        self.lz.insert = self.lz.lookahead;
        self.lz.lookahead = 0;
        self.match_length = MIN_MATCH - 1;
        self.prev_length = MIN_MATCH - 1;
        self.match_available = false;
        Ret::Ok
    }

    /// deflateGetDictionary: the history (up to a window).
    pub fn dictionary(&self) -> &[u8] {
        self.lz.dictionary()
    }

    /// deflateBound.
    pub fn bound(&self, source_len: u64, head: Option<&dyn GzHeader>) -> u64 {
        let (fixed, stored) = worst_cases(source_len);
        let wraplen: u64 = match self.wrap {
            Wrap::Raw => 0,
            Wrap::Zlib => 6 + if self.lz.strstart != 0 { 4 } else { 0 },
            Wrap::Gzip => {
                let mut n = 18u64;
                if let Some(h) = head {
                    if h.extra().is_some() {
                        n = n.wrapping_add(2 + u64::from(h.extra_len()));
                    }
                    for s in [h.name(), h.comment()].into_iter().flatten() {
                        n = n.wrapping_add(s.to_bytes_with_nul().len() as u64);
                    }
                    if h.hcrc() {
                        n += 2;
                    }
                }
                n
            }
        };
        if self.lz.w_bits != 15 || self.lz.hash_bits() != 15 {
            let b = if self.lz.w_bits <= self.lz.hash_bits() && self.level != 0 {
                fixed
            } else {
                stored
            };
            return b.saturating_add(wraplen);
        }
        bound_terms(source_len)
            .saturating_add(13 - 6)
            .saturating_add(wraplen)
    }

    /// deflateParams. A change of strategy, or of level to one that compresses differently, first
    /// ends the block so far (as deflate with Z_BLOCK). `io` is `None` when the stream's buffers are
    /// unusable (NULL `next_out`, or input with a NULL `next_in`), which that deflate refuses.
    pub fn params(
        &mut self,
        io: Option<&mut Io>,
        f: &mut Fields,
        level: i32,
        strategy: i32,
        head: Option<&dyn GzHeader>,
    ) -> Ret {
        self.pending.ready();
        let level = if level == -1 { 6 } else { level };
        let Some(strategy) = Strategy::from_code(strategy).filter(|_| (0..=9).contains(&level))
        else {
            return Ret::StreamError;
        };
        if (strategy != self.strategy || level_config(self.level).1 != level_config(level).1)
            && self.last_flush != Last::Start
        {
            let Some(io) = io else {
                f.msg = Msg::Set(c"stream error");
                return Ret::StreamError;
            };
            if self.deflate(io, f, Flush::Block, head) == Ret::StreamError {
                return Ret::StreamError;
            }
            if io.avail_in() != 0
                || (self.lz.strstart as isize - self.lz.block_start) + self.lz.lookahead as isize
                    != 0
            {
                return Ret::BufError;
            }
        }
        if self.level != level {
            if self.level == 0 && self.matches != 0 {
                if self.matches == 1 {
                    self.lz.slide_hash();
                } else {
                    self.lz.clear_hash();
                }
                self.matches = 0;
            }
            self.level = level;
            self.search = level_config(level).0;
        }
        self.strategy = strategy;
        Ret::Ok
    }

    /// End a call early, so that the next call, possibly the same, isn't an error.
    fn retry(&mut self) -> Ret {
        retry(&mut self.last_flush)
    }

    fn header_crc(&self, f: &mut Fields, head: Option<&dyn GzHeader>, from: usize) {
        if head.is_some_and(|h| h.hcrc()) && self.pending.len() > from {
            f.adler = crc32(f.adler, self.pending.written_since(from));
        }
    }

    /// deflate. `flush` is one of zlib's values up to Z_BLOCK (the boundary checks the range and the
    /// buffers).
    pub fn deflate(
        &mut self,
        io: &mut Io,
        f: &mut Fields,
        flush: Flush,
        head: Option<&dyn GzHeader>,
    ) -> Ret {
        self.pending.ready();
        let Some(this) = rank(flush) else {
            return Ret::StreamError;
        };
        if self.status == Status::Finish && flush != Flush::Finish {
            f.msg = Msg::Set(c"stream error");
            return Ret::StreamError;
        }
        if io.avail_out() == 0 {
            f.msg = Msg::Set(c"buffer error");
            return Ret::BufError;
        }
        let old = self.last_flush;
        self.last_flush = Last::Was(this);
        if !self.pending.is_empty() {
            self.pending.drain(io, f);
            if io.avail_out() == 0 {
                return self.retry();
            }
        } else if io.avail_in() == 0 && this <= old.rank() && flush != Flush::Finish {
            f.msg = Msg::Set(c"buffer error");
            return Ret::BufError;
        }
        if self.status == Status::Finish && io.avail_in() != 0 {
            f.msg = Msg::Set(c"buffer error");
            return Ret::BufError;
        }
        if self.status == Status::Init && self.wrap == Wrap::Raw {
            self.status = Status::Busy;
        }
        if let Err(r) = self.header(io, f, head) {
            return r;
        }

        if io.avail_in() != 0
            || self.lz.lookahead != 0
            || (flush != Flush::None && self.status != Status::Finish)
        {
            let b = if self.level == 0 {
                self.stored(io, f, flush)
            } else {
                match self.strategy {
                    Strategy::HuffmanOnly => self.huff(io, f, flush),
                    Strategy::Rle => self.rle(io, f, flush),
                    _ if level_config(self.level).1 == Func::Fast => self.fast(io, f, flush),
                    _ => self.slow(io, f, flush),
                }
            };
            if matches!(b, Block::FinishStarted | Block::FinishDone) {
                self.status = Status::Finish;
            }
            if matches!(b, Block::NeedMore | Block::FinishStarted) {
                // Out of output with a flush under way: the next call should repeat it.
                if io.avail_out() == 0 {
                    self.last_flush = Last::Retry;
                }
                return Ret::Ok;
            }
            if b == Block::Done {
                match flush {
                    Flush::Partial => trees::align_block(&mut self.pending),
                    Flush::Block => {}
                    _ => {
                        // An empty stored block: the marker inflateSync looks for.
                        trees::stored_block(&mut self.pending, &[], false);
                        if flush == Flush::Full {
                            self.lz.clear_hash();
                            if self.lz.lookahead == 0 {
                                self.lz.strstart = 0;
                                self.lz.block_start = 0;
                                self.lz.insert = 0;
                            }
                        }
                    }
                }
                self.pending.drain(io, f);
                if io.avail_out() == 0 {
                    return self.retry();
                }
            }
        }
        if flush != Flush::Finish {
            return Ret::Ok;
        }
        if self.wrap == Wrap::Raw || self.trailer_done {
            return Ret::StreamEnd;
        }
        if self.wrap == Wrap::Gzip {
            self.pending.put_slice(&(f.adler as u32).to_le_bytes());
            self.pending.put_slice(&(f.total_in as u32).to_le_bytes());
        } else {
            self.pending.put_msb((f.adler >> 16) as u16);
            self.pending.put_msb(f.adler as u16);
        }
        self.pending.drain(io, f);
        self.trailer_done = true;
        if self.pending.is_empty() {
            Ret::StreamEnd
        } else {
            Ret::Ok
        }
    }

    /// Write the zlib or gzip header, as far as the output allows; `Err` ends the call with its return.
    fn header(
        &mut self,
        io: &mut Io,
        f: &mut Fields,
        head: Option<&dyn GzHeader>,
    ) -> Result<(), Ret> {
        if self.status == Status::Init {
            let level_flags = match self.level {
                _ if self.strategy >= Strategy::HuffmanOnly || self.level < 2 => 0,
                2..=5 => 1,
                6 => 2,
                _ => 3,
            };
            let mut header = (8 + ((self.lz.w_bits - 8) << 4)) << 8 | level_flags << 6;
            let dict = self.lz.strstart != 0;
            if dict {
                header |= 0x20;
            }
            header += 31 - header % 31;
            self.pending.put_msb(header as u16);
            if dict {
                self.pending.put_msb((f.adler >> 16) as u16);
                self.pending.put_msb(f.adler as u16);
            }
            f.adler = adler32::INIT;
            self.status = Status::Busy;
            self.drain_or_retry(io, f)?;
        }
        let xfl = if self.level == 9 {
            2
        } else if self.strategy >= Strategy::HuffmanOnly || self.level < 2 {
            4
        } else {
            0
        };
        if self.status == Status::Gzip {
            f.adler = 0;
            self.pending.put_slice(&[31, 139, 8]);
            match head {
                None => {
                    self.pending.put_slice(&[0, 0, 0, 0, 0, xfl, OS_CODE]);
                    self.status = Status::Busy;
                    self.drain_or_retry(io, f)?;
                }
                Some(h) => {
                    let flags = u8::from(h.text())
                        | u8::from(h.hcrc()) << 1
                        | u8::from(h.extra().is_some()) << 2
                        | u8::from(h.name().is_some()) << 3
                        | u8::from(h.comment().is_some()) << 4;
                    self.pending.put(flags);
                    self.pending.put_slice(&(h.time() as u32).to_le_bytes());
                    self.pending.put(xfl);
                    self.pending.put(h.os() as u8);
                    if h.extra().is_some() {
                        self.pending
                            .put_slice(&(h.extra_len() as u16).to_le_bytes());
                    }
                    if h.hcrc() {
                        f.adler = crc32(f.adler, self.pending.written_since(0));
                    }
                    self.gzindex = 0;
                    self.status = Status::Extra;
                }
            }
        }
        if self.status == Status::Extra {
            if let Some(extra) = head.and_then(|h| h.extra()) {
                let mut from = self.pending.len();
                let mut left = extra.len().wrapping_sub(self.gzindex);
                while self.pending.len() + left > self.pending.capacity() {
                    let n = self.pending.capacity() - self.pending.len();
                    self.pending
                        .put_slice(&extra[self.gzindex..self.gzindex + n]);
                    self.header_crc(f, head, from);
                    self.gzindex += n;
                    self.drain_or_retry(io, f)?;
                    from = 0;
                    left -= n;
                }
                self.pending
                    .put_slice(&extra[self.gzindex..self.gzindex + left]);
                self.header_crc(f, head, from);
                self.gzindex = 0;
            }
            self.status = Status::Name;
        }
        if self.status == Status::Name {
            if let Some(name) = head.and_then(|h| h.name()) {
                self.header_string(io, f, head, name)?;
                self.gzindex = 0;
            }
            self.status = Status::Comment;
        }
        if self.status == Status::Comment {
            if let Some(comment) = head.and_then(|h| h.comment()) {
                self.header_string(io, f, head, comment)?;
            }
            self.status = Status::Hcrc;
        }
        if self.status == Status::Hcrc {
            if head.is_some_and(|h| h.hcrc()) {
                if self.pending.len() + 2 > self.pending.capacity() {
                    self.drain_or_retry(io, f)?;
                }
                self.pending.put_slice(&(f.adler as u16).to_le_bytes());
                f.adler = 0;
            }
            self.status = Status::Busy;
            self.drain_or_retry(io, f)?;
        }
        Ok(())
    }

    /// The gzip name or comment, with its terminating zero, from `gzindex` on.
    fn header_string(
        &mut self,
        io: &mut Io,
        f: &mut Fields,
        head: Option<&dyn GzHeader>,
        s: &CStr,
    ) -> Result<(), Ret> {
        let bytes = s.to_bytes_with_nul();
        let mut from = self.pending.len();
        loop {
            if self.pending.len() == self.pending.capacity() {
                self.header_crc(f, head, from);
                self.drain_or_retry(io, f)?;
                from = 0;
            }
            let b = bytes[self.gzindex];
            self.gzindex += 1;
            self.pending.put(b);
            if b == 0 {
                break;
            }
        }
        self.header_crc(f, head, from);
        Ok(())
    }

    /// Write out what is pending; `Err` (a retry, zlib's `last_flush = -1`) if some is left.
    fn drain_or_retry(&mut self, io: &mut Io, f: &mut Fields) -> Result<(), Ret> {
        self.pending.drain(io, f);
        if self.pending.is_empty() {
            Ok(())
        } else {
            Err(self.retry())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::Heap;

    fn stream(level: i32, mem_level: i32) -> (Deflate<Heap>, Fields) {
        let mut f = Fields::default();
        let d = Deflate::new(
            Heap,
            Config::new(level, 8, 15, mem_level, 0).unwrap(),
            &mut f,
        )
        .unwrap();
        (d, f)
    }

    fn noise(n: usize) -> Vec<u8> {
        (0..n as u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 11) as u8)
            .collect()
    }

    /// Buffers zeroed in full when allocated. Deflate's output with them must equal its output with
    /// buffers that come into memory as they are used.
    #[derive(Clone, Copy)]
    struct Eager;

    impl Alloc for Eager {
        type Bytes = Box<[u8]>;
        type Words = Box<[u16]>;
        fn bytes(&mut self, items: usize, size: usize) -> Option<Box<[u8]>> {
            Some(vec![0; items * size].into_boxed_slice())
        }
        fn words(&mut self, n: usize) -> Option<Box<[u16]>> {
            Some(vec![0; n].into_boxed_slice())
        }
    }

    /// Compress `data` in `step`-byte pieces of input and output, with a flush after each piece of input.
    fn run<A: Alloc>(alloc: A, c: Config, data: &[u8], step: usize, flush: Flush) -> Vec<u8> {
        let mut f = Fields::default();
        let mut d = Deflate::new(alloc, c, &mut f).unwrap();
        let mut z = Vec::new();
        let mut out = vec![0u8; step];
        let chunks: Vec<&[u8]> = data.chunks(step).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let last = i + 1 == chunks.len();
            let mut at = 0;
            loop {
                let mut io = Io::new(&chunk[at..], &mut out);
                let r = d.deflate(
                    &mut io,
                    &mut f,
                    if last { Flush::Finish } else { flush },
                    None,
                );
                let (consumed, produced) = (io.consumed, io.produced);
                at += consumed;
                z.extend_from_slice(&out[..produced]);
                if r == Ret::StreamEnd || (!last && at == chunk.len() && produced < step) {
                    break;
                }
            }
        }
        z
    }

    #[test]
    fn a_new_allocator_mid_stream_changes_nothing_in_the_output() {
        // The boundary gives the state the stream's allocator at every call (renew_alloc); the buffers
        // move to it, keeping what they hold.
        let mut data = noise(5000);
        data.extend(b"again and again, ".iter().cycle().take(20_000));
        let half = data.len() / 2;
        let compress = |renew: bool| {
            let (mut d, mut f) = stream(6, 8);
            let mut z = vec![0u8; data.len() + 1000];
            let mut io = Io::new(&data[..half], &mut z);
            assert_eq!(d.deflate(&mut io, &mut f, Flush::None, None), Ret::Ok);
            let made = io.produced;
            if renew {
                d.renew_alloc(&Heap);
            }
            let mut io = Io::new(&data[half..], &mut z[made..]);
            assert_eq!(
                d.deflate(&mut io, &mut f, Flush::Finish, None),
                Ret::StreamEnd
            );
            let made = made + io.produced;
            z.truncate(made);
            z
        };
        assert_eq!(compress(true), compress(false));
    }

    #[test]
    fn buffers_used_as_they_come_compress_as_zeroed_ones() {
        // The window, chain links and pending buffer come into memory as they are used, reading as zero
        // until written; the output must be what fully zeroed buffers give, for every level and strategy,
        // small windows (which slide) and small pending buffers included.
        let (n, levels) = if cfg!(miri) {
            (3_000, vec![0, 1, 4, 6, 9])
        } else {
            (40_000, (0..=9).collect())
        };
        let mut data = noise(n / 4);
        data.extend(b"repeat, repeat, repeat. ".iter().cycle().take(n / 2));
        data.extend(noise(n / 4));
        for level in levels {
            for strategy in 0..=4 {
                for (w_bits, mem) in [(15, 8), (9, 1), (10, 9)] {
                    let c = Config::new(level, 8, w_bits, mem, strategy).unwrap();
                    for (step, flush) in
                        [(n + 1, Flush::None), (1000, Flush::Sync), (97, Flush::None)]
                    {
                        let eager = run(Eager, c, &data, step, flush);
                        let mut back = vec![0u8; data.len()];
                        let u = crate::oneshot::uncompress(&mut back, &eager);
                        assert_eq!((u.ret, u.written), (Ret::Ok, data.len()));
                        assert_eq!(back, data);
                        assert_eq!(
                            run(Heap, c, &data, step, flush),
                            eager,
                            "level {level} strategy {strategy} w_bits {w_bits} mem {mem} step {step}"
                        );
                    }
                }
            }
        }
    }

    /// Makes the input for the stream after a reset from the text and the history kept.
    type Trap = fn(&[u8], &[u8]) -> Vec<u8>;

    /// `n` pseudo-random lowercase letters.
    fn letters(n: usize, mut seed: u32) -> Vec<u8> {
        (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                b'a' + ((seed >> 16) % 26) as u8
            })
            .collect()
    }

    /// Compress `input` and finish the stream, in one call.
    fn finish(d: &mut Deflate<Heap>, f: &mut Fields, input: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; input.len() + 1000];
        let mut io = Io::new(input, &mut out);
        assert_eq!(d.deflate(&mut io, f, Flush::Finish, None), Ret::StreamEnd);
        let n = io.produced;
        out.truncate(n);
        out
    }

    /// Decode a raw stream that was compressed with `history` before it.
    fn inflate_raw_with_history(packed: &[u8], history: &[u8], size: usize) -> Vec<u8> {
        let mut f = Fields::default();
        let mut inf = crate::inflate::Inflate::new(Heap, -15, &mut f).unwrap();
        assert_eq!(inf.set_dictionary(history), Ret::Ok);
        let mut back = vec![0u8; size + 1000];
        let mut io = Io::new(packed, &mut back);
        assert_eq!(
            inf.inflate(&mut io, &mut f, Flush::Finish, None),
            Ret::StreamEnd
        );
        let n = io.produced;
        back.truncate(n);
        back
    }

    /// Deflate `x` without finishing, reset keeping the window, and finish `after(history)`: the new
    /// stream's input, built from the history. `None` when the reset dropped no input. The result is what
    /// the new stream's decoder gives, with the input it should give.
    fn reset_then_finish(
        level: i32,
        x: &[u8],
        after: impl Fn(&[u8]) -> Vec<u8>,
    ) -> Option<(Vec<u8>, Vec<u8>)> {
        let mut f = Fields::default();
        let c = Config::new(level, 8, -15, 8, 0).unwrap();
        let mut d = Deflate::new(Heap, c, &mut f).unwrap();
        let mut out = vec![0u8; 4096];
        let mut io = Io::new(x, &mut out);
        assert_eq!(d.deflate(&mut io, &mut f, Flush::None, None), Ret::Ok);
        let dropped = d.lz.lookahead;
        d.reset_keep(&mut f);
        let history = d.dictionary().to_vec();
        if dropped == 0 || history.len() + 2 > x.len() {
            return None;
        }
        let y = after(&history);
        let packed = finish(&mut d, &mut f, &y);
        Some((inflate_raw_with_history(&packed, &history, y.len()), y))
    }

    /// Input for the stream after a reset: B, a byte that is not C, T, then A B C T, where A is the last
    /// byte of the history and B, C the first two bytes that were dropped. A string at the end of the
    /// history that still held B and C would let that last A B C T match 23 bytes at the history's end.
    fn input_matching_the_dropped_bytes(x: &[u8], history: &[u8]) -> Vec<u8> {
        let s = history.len();
        let (a, b, c) = (x[s - 1], x[s], x[s + 1]);
        let t: Vec<u8> = (b'0'..b'0' + 20).collect();
        let mut y = vec![b, if c == b'Z' { b'Y' } else { b'Z' }];
        y.extend(&t);
        y.extend((0..40).map(|k| b'A' + k % 20));
        y.extend([a, b, c]);
        y.extend(&t[..4]);
        y.push(b'#');
        y.extend((0..40u32).map(|k| b'A' + (k * 7 % 26) as u8));
        y.extend([a, b, c]);
        y.extend(&t);
        y.push(b'!');
        y
    }

    /// Input for the stream after a reset: a byte that is not C, T, then A B C T, where A B are the last
    /// two bytes of the history and C the first byte that was dropped. A string at `strstart - 2` that
    /// still held C would let that last A B C T match 22 bytes at the history's second to last byte.
    fn input_matching_the_dropped_byte(x: &[u8], history: &[u8]) -> Vec<u8> {
        let s = history.len();
        let (a, b, c) = (x[s - 2], x[s - 1], x[s]);
        let t: Vec<u8> = (b'0'..b'0' + 20).collect();
        let mut y = vec![if c == b'Z' { b'Y' } else { b'Z' }];
        y.extend(&t);
        y.extend((0..40).map(|k| b'A' + k % 20));
        y.extend([a, b, c]);
        y.extend(&t[..4]);
        y.push(b'#');
        y.extend((0..40u32).map(|k| b'A' + (k * 7 % 26) as u8));
        y.extend([a, b, c]);
        y.extend(&t);
        y.push(b'!');
        y
    }

    #[test]
    fn a_reset_that_drops_buffered_input_leaves_no_strings_made_of_it() {
        // A text of 1000 letters is deflated and left with its last bytes buffered; deflateResetKeep drops
        // them and keeps the window up to strstart as history. This input is the one that decoded wrongly.
        let x = letters(1000, 1);
        let (got, want) = reset_then_finish(6, &x, |history| {
            input_matching_the_dropped_bytes(&x, history)
        })
        .expect("input was dropped");
        assert_eq!(got, want);
    }

    #[test]
    fn a_reset_that_drops_buffered_input_leaves_no_string_two_back_made_of_it() {
        // As above, for the string two bytes before strstart, which holds the first dropped byte.
        let x = letters(1000, 1);
        let (got, want) = reset_then_finish(1, &x, |history| {
            input_matching_the_dropped_byte(&x, history)
        })
        .expect("input was dropped");
        assert_eq!(got, want);
    }

    #[test]
    fn strings_at_the_end_of_the_history_are_made_again_from_the_new_input() {
        // After a reset that dropped input, input that continues the history's last two bytes with the
        // same 8 bytes each time is found through the strings at strstart - 2 and strstart - 1, made
        // again from the new input: 40 bytes (the output of zlib 1.4 with its pull request 1401).
        let x = letters(1000, 1);
        let (mut f, raw) = (Fields::default(), Config::new(6, 8, -15, 8, 0).unwrap());
        let mut d = Deflate::new(Heap, raw, &mut f).unwrap();
        let mut out = vec![0u8; 4096];
        let mut io = Io::new(&x, &mut out);
        assert_eq!(d.deflate(&mut io, &mut f, Flush::None, None), Ret::Ok);
        d.reset_keep(&mut f);
        let history = d.dictionary().to_vec();
        let s = history.len();
        let mut y = b"QRSTUVWX".to_vec();
        for r in 0..40u8 {
            y.extend([b'0' + r % 10, history[s - 2], history[s - 1]]);
            y.extend(b"QRSTUVWX");
        }
        let packed = finish(&mut d, &mut f, &y);
        assert_eq!(inflate_raw_with_history(&packed, &history, y.len()), y);
        assert_eq!(
            (s, packed.len(), crate::crc32::crc32(0, &packed)),
            (739, 40, 1376530956)
        );
    }

    #[test]
    fn input_after_a_reset_that_dropped_input_always_decodes_to_itself() {
        let (seeds, levels) = if cfg!(miri) {
            (1..4, vec![6])
        } else {
            (1..80, (1..=9).collect())
        };
        let mut dropped = 0;
        for level in levels {
            for seed in seeds.clone() {
                let x = letters(1000, seed);
                let traps: [Trap; 2] = [
                    input_matching_the_dropped_bytes,
                    input_matching_the_dropped_byte,
                ];
                for trap in traps {
                    if let Some((got, want)) = reset_then_finish(level, &x, |h| trap(&x, h)) {
                        dropped += 1;
                        assert_eq!(got, want, "level {level} seed {seed}");
                    }
                }
            }
        }
        assert!(dropped > 0);
    }

    #[test]
    fn a_reset_with_nothing_buffered_keeps_the_history_as_it_was() {
        // Whole streams back to back: the second finds the first's strings, so it is smaller than a
        // stream of its own, and its bytes are fixed (zlib 1.3.1 and 1.4 give the same).
        let first = letters(3000, 7);
        let mut second = first[1000..2000].to_vec();
        second.extend(letters(500, 9));
        let raw = Config::new(6, 8, -15, 8, 0).unwrap();
        let mut f = Fields::default();
        let mut d = Deflate::new(Heap, raw, &mut f).unwrap();
        finish(&mut d, &mut f, &first);
        d.reset_keep(&mut f);
        let packed = finish(&mut d, &mut f, &second);
        let mut f = Fields::default();
        let alone = finish(
            &mut Deflate::new(Heap, raw, &mut f).unwrap(),
            &mut f,
            &second,
        );
        assert!(packed.len() + 500 < alone.len());
        assert_eq!(
            (packed.len(), crate::crc32::crc32(0, &packed)),
            (346, 1464561349)
        );
    }

    #[test]
    fn an_unused_stream_zeroes_only_its_hash_heads() {
        let (d, _) = stream(6, 8);
        assert_eq!((d.lz_window_len(), d.pending.buffer().len()), (0, 0));
    }

    #[test]
    fn priming_past_the_pending_buffer_is_refused() {
        // Level 0 with a small output fills the pending buffer (mem_level 1: 512 bytes); priming more
        // bits than fit is refused, never written past the buffer.
        let data = noise(5000);
        let mut refused = false;
        for out_size in 1..40 {
            let (mut d, mut f) = stream(0, 1);
            let mut out = vec![0u8; out_size];
            let mut io = Io::new(&data, &mut out);
            d.deflate(&mut io, &mut f, Flush::None, None);
            for _ in 0..400 {
                if d.prime(16, 0xffff) == Ret::BufError {
                    refused = true;
                    break;
                }
            }
        }
        assert!(refused);
        let (mut d, _) = stream(6, 8);
        assert_eq!(
            (d.prime(17, 0), d.prime(-1, 0)),
            (Ret::BufError, Ret::BufError)
        );
    }

    #[test]
    fn priming_stops_short_of_the_buffered_symbols() {
        // With symbols buffered, the primed bytes may fill the buffer only up to where the symbols
        // start (lit_bufsize, 16384 bytes at mem_level 8): 8192 calls of 16 bits fit, the next is
        // refused, and the block then finishes. The symbols come through intact: the output is the
        // primed bytes placed in the output of the same calls without them.
        let data: Vec<u8> = (0..6000usize)
            .map(|i| b"the quick brown fox "[i % 20] ^ (i / 400) as u8)
            .collect();
        let run = |primes: usize| {
            let (mut d, mut f) = stream(6, 8);
            let mut out = vec![0u8; 200_000];
            let mut io = Io::new(&data, &mut out);
            assert_eq!(d.deflate(&mut io, &mut f, Flush::None, None), Ret::Ok);
            let before = f.total_out as usize;
            let mut accepted = 0;
            while accepted < primes && d.prime(16, 0xffff) == Ret::Ok {
                accepted += 1;
            }
            assert_eq!(
                d.deflate(&mut io, &mut f, Flush::Finish, None),
                Ret::StreamEnd
            );
            let total = f.total_out as usize;
            (accepted, before, out[..total].to_vec())
        };
        let (accepted, before, primed) = run(usize::MAX);
        assert_eq!(accepted, 8192);
        let (_, _, plain) = run(0);
        assert_eq!(primed.len(), plain.len() + 16384);
        assert_eq!(primed[..before], plain[..before]);
        assert!(primed[before..before + 16384].iter().all(|&b| b == 0xff));
        assert_eq!(primed[before + 16384..], plain[before..]);
    }

    #[test]
    fn params_needing_a_flush_without_buffers_and_tree_flushes_are_stream_errors() {
        let (mut d, mut f) = stream(6, 8);
        let data = noise(100);
        let mut out = vec![0u8; 1000];
        let mut io = Io::new(&data, &mut out);
        assert_eq!(d.deflate(&mut io, &mut f, Flush::None, None), Ret::Ok);
        assert_eq!(d.params(None, &mut f, 1, 0, None), Ret::StreamError);
        assert_eq!(f.msg, Msg::Set(c"stream error"));
        assert_eq!(d.params(None, &mut f, 10, 0, None), Ret::StreamError);
        assert_eq!(
            d.deflate(&mut io, &mut f, Flush::Trees, None),
            Ret::StreamError
        );
    }

    #[test]
    fn each_buffer_refused_is_a_memory_error() {
        // window, prev, head, pending: refusing any of the four fails the init.
        for left in 0..4 {
            let mut f = Fields::default();
            assert!(
                Deflate::new(
                    crate::alloc::Limited { left },
                    Config::new(6, 8, 15, 8, 0).unwrap(),
                    &mut f
                )
                .is_none()
            );
        }
        let mut f = Fields::default();
        assert!(
            Deflate::new(
                crate::alloc::Limited { left: 4 },
                Config::new(6, 8, 15, 8, 0).unwrap(),
                &mut f
            )
            .is_some()
        );
    }

    #[test]
    fn a_held_match_at_max_dist_survives_a_window_slide() {
        // Found by the deflate_diff fuzzer (testdata/deflate_diff-crash-5b235e2b.fuzz). With a 512-byte
        // window MAX_DIST is 250. The lazy matcher holds a match at exactly that distance, and the refill
        // before it's emitted slides the window: match_start (511) wraps below zero, as the slide allows,
        // and the held distance must still come out as 250. The fuzz case's schedule (one byte in and one
        // out per call, Z_BLOCK on every fourth byte) puts the slide at exactly that point.
        let data = include_bytes!("../../testdata/held-match-across-slide.bin");
        let mut f = Fields::default();
        let mut d = Deflate::new(Heap, Config::new(6, 8, -9, 1, 0).unwrap(), &mut f).unwrap();
        let mut packed = Vec::new();
        // Call deflate with a 1-byte output until it leaves room or stops, as the fuzz case does.
        let mut step = |d: &mut Deflate<Heap>, f: &mut Fields, mut input: &[u8], flush: Flush| loop {
            let mut out = [0u8; 1];
            let mut io = Io::new(input, &mut out);
            let r = d.deflate(&mut io, f, flush, None);
            let (unread, room) = (io.avail_in(), io.avail_out());
            packed.extend_from_slice(&out[..1 - room]);
            input = &input[input.len() - unread..];
            assert!(
                matches!(r, Ret::Ok | Ret::BufError | Ret::StreamEnd),
                "deflate returned {r:?}"
            );
            if r != Ret::Ok || room != 0 {
                return r;
            }
        };
        for (k, byte) in data.chunks(1).enumerate() {
            let flush = if k % 4 == 0 {
                Flush::Block
            } else {
                Flush::None
            };
            step(&mut d, &mut f, byte, flush);
        }
        assert_eq!(step(&mut d, &mut f, &[], Flush::Finish), Ret::StreamEnd);
        let mut f = Fields::default();
        let mut inf = crate::inflate::Inflate::new(Heap, -9, &mut f).unwrap();
        let mut back = vec![0u8; data.len() + 1];
        let cap = back.len();
        let mut io = Io::new(&packed, &mut back);
        assert_eq!(
            inf.inflate(&mut io, &mut f, Flush::Finish, None),
            Ret::StreamEnd
        );
        let n = cap - io.avail_out();
        assert_eq!(&back[..n], &data[..]);
    }

    #[test]
    fn bound_after_the_trailer() {
        // Once the trailer is written, the bound still counts the stream's own wrapper, as zlib 1.4
        // gives it: 1017 for zlib (with a dictionary id, since data went in), 1025 for gzip, 1007 raw.
        for (w_bits, bound) in [(15, 1017), (31, 1025), (-15, 1007)] {
            let mut f = Fields::default();
            let config = Config::new(6, 8, w_bits, 8, 0).unwrap();
            let mut d = Deflate::new(Heap, config, &mut f).unwrap();
            let mut out = vec![0u8; 100];
            let mut io = Io::new(b"abc", &mut out);
            assert_eq!(
                d.deflate(&mut io, &mut f, Flush::Finish, None),
                Ret::StreamEnd
            );
            assert_eq!(d.bound(1000, None), bound, "windowBits {w_bits}");
        }
    }

    #[test]
    fn bound_without_a_stream_allows_a_gzip_wrapper() {
        // zlib 1.4's deflateBound(Z_NULL, n): the larger worst case plus 18.
        assert_eq!(bound_without_state(1000), 1151);
        assert_eq!(bound_without_state(0), 25);
    }

    #[test]
    fn bounds_saturate_instead_of_wrapping() {
        // zlib 1.4's values: a bound that would pass the largest length is the largest length.
        let max = u64::MAX;
        let w12 = || {
            let mut f = Fields::default();
            Deflate::new(Heap, Config::new(6, 8, 12, 8, 0).unwrap(), &mut f).unwrap()
        };
        let (default, _) = stream(6, 8);
        // (length, compressBound, deflateBound without a stream, with defaults, with windowBits 12)
        let cases = [
            (max, max, max, max, max),
            (max - 20, max, max, max, max),
            (
                16_397_105_843_297_379_208,
                16_402_110_331_555_181_005,
                max,
                16_402_110_331_555_181_005,
                max,
            ),
            (
                1 << 40,
                1_099_847_204_877,
                1_243_393_032_214,
                1_099_847_204_877,
                1_243_393_032_202,
            ),
        ];
        for (n, compress, stateless, defaults, small_window) in cases {
            assert_eq!(crate::oneshot::compress_bound(n), compress, "{n}");
            assert_eq!(bound_without_state(n), stateless, "{n}");
            assert_eq!(default.bound(n, None), defaults, "{n}");
            assert_eq!(w12().bound(n, None), small_window, "{n}");
        }
    }

    #[test]
    fn raw_deflate_that_exactly_fills_the_output_ends_the_stream() {
        // A raw stream whose last block just fits returns Z_STREAM_END, as zlib.h promises (zlib 1.4).
        for level in [1, 3, 6, 9] {
            for n in [0, 7, 700, 2999] {
                let data = noise(n);
                let config = || Config::new(level, 8, -15, 8, 0).unwrap();
                let mut f = Fields::default();
                let mut d = Deflate::new(Heap, config(), &mut f).unwrap();
                let mut out = vec![0u8; n + 100];
                let mut io = Io::new(&data, &mut out);
                assert_eq!(
                    d.deflate(&mut io, &mut f, Flush::Finish, None),
                    Ret::StreamEnd
                );
                let size = io.produced;
                let mut f = Fields::default();
                let mut d = Deflate::new(Heap, config(), &mut f).unwrap();
                let mut exact = vec![0u8; size];
                let mut io = Io::new(&data, &mut exact);
                assert_eq!(
                    d.deflate(&mut io, &mut f, Flush::Finish, None),
                    Ret::StreamEnd,
                    "level {level}, {n} bytes"
                );
                assert_eq!(exact, out[..size]);
            }
        }
    }

    #[test]
    fn raw_set_dictionary_is_refused_once_input_is_in_the_window() {
        // zlib 1.4 refuses the call while data not yet in a block is in the window, which a raw
        // stream at level 0 holds without a lookahead. With nothing taken in yet, it is accepted.
        let mut f = Fields::default();
        let mut d = Deflate::new(Heap, Config::new(0, 8, -15, 8, 0).unwrap(), &mut f).unwrap();
        assert_eq!(d.set_dictionary(b"dictionary", &mut f), Ret::Ok);
        let mut out = vec![0u8; 100];
        let mut io = Io::new(b"0123456789", &mut out);
        assert_eq!(d.deflate(&mut io, &mut f, Flush::None, None), Ret::Ok);
        assert_eq!(d.set_dictionary(b"dictionary", &mut f), Ret::StreamError);
    }
}
