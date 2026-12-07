//! `inflateBack`: a raw deflate stream decoded in one call, pulling input and pushing output through
//! the caller's functions, with the caller's window as the output buffer.
//!
//! What the caller sees is when its functions are called and with what: input is asked for only when
//! a code needs another byte, and output is written when the window is full and another byte is due,
//! and at the end. Matches that reach before the window's start read its end (it is circular).

use core::ffi::CStr;

use super::bits::BitBuf;
use super::decode::{self, History, Stop};
use super::tables::{self, CodeSet, ENOUGH, Entry, Kind};
use super::{BadParams, ORDER, Table, table};
use crate::stream::{Fields, Msg, Ret};

/// The caller's `in()` and `out()`.
pub trait Callbacks<'a> {
    /// More input; empty if there is none (or `in()` failed).
    fn input(&mut self) -> &'a [u8];
    /// Write the window's first `data.len()` bytes; false if `out()` failed.
    fn output(&mut self, data: &[u8]) -> bool;
}

/// How a call ended: its return, and the input left in the last chunk (`None`: `in()` gave none,
/// so `next_in` is NULL).
#[derive(Debug, PartialEq, Eq)]
pub struct BackEnd {
    pub ret: Ret,
    pub left: Option<usize>,
    /// Where in the window the last run of the fast loop stopped, if it ran. zlib passes the window
    /// position to its fast loop in `next_out`/`avail_out` and leaves it there, so the caller sees it.
    pub fast_out: Option<usize>,
}

/// The state kept between calls: only the window size and the table space.
pub struct Back {
    wbits: u32,
    lens: [u16; 320],
    codes: [Entry; ENOUGH],
}

impl core::fmt::Debug for Back {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Back")
            .field("wbits", &self.wbits)
            .finish_non_exhaustive()
    }
}

/// Where a call is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Type,
    Stored,
    Table,
    Len,
    Done,
    Bad,
}

/// Why a call stops early: `in()` gave nothing, or `out()` failed.
struct Leave;

/// One call's input, bit buffer and output position.
struct Run<'a, 'w, C> {
    cb: &'w mut C,
    chunk: &'a [u8],
    pos: usize,
    /// `in()` returned nothing.
    dry: bool,
    bb: BitBuf,
    window: &'w mut [u8],
    /// Next output byte's position in the window; the bytes after it are free.
    put: usize,
    /// History in the window: 0 in the first pass over it, its size after.
    have: usize,
    /// Where the last fast run stopped.
    fast_out: Option<usize>,
}

impl<'a, C: Callbacks<'a>> Run<'a, '_, C> {
    fn left(&self) -> usize {
        self.window.len() - self.put
    }

    /// Have input in the chunk, asking `in()` if it is used up.
    fn more(&mut self) -> Result<(), Leave> {
        if self.pos == self.chunk.len() {
            self.chunk = self.cb.input();
            self.pos = 0;
            if self.chunk.is_empty() {
                self.dry = true;
                return Err(Leave);
            }
        }
        Ok(())
    }

    fn pull(&mut self) -> Result<(), Leave> {
        self.more()?;
        self.bb.push(self.chunk[self.pos]);
        self.pos += 1;
        Ok(())
    }

    fn need(&mut self, n: u32) -> Result<(), Leave> {
        while self.bb.bits < n {
            self.pull()?;
        }
        Ok(())
    }

    /// Have room in the window, writing it out when full.
    fn room(&mut self) -> Result<(), Leave> {
        if self.put == self.window.len() {
            self.put = 0;
            self.have = self.window.len();
            if !self.cb.output(self.window) {
                return Err(Leave);
            }
        }
        Ok(())
    }

    /// The next code from `t`, pulling only the bytes it needs; its bits are dropped.
    fn decode(&mut self, codes: &[Entry; ENOUGH], t: Table, root: u32) -> Result<Entry, Leave> {
        let t = table(codes, t);
        let here = loop {
            let e = t[self.bb.peek(root) as usize];
            if u32::from(e.bits) <= self.bb.bits {
                break e;
            }
            self.pull()?;
        };
        let Kind::Link {
            bits: width,
            offset,
        } = here.kind()
        else {
            self.bb.drop(u32::from(here.bits));
            return Ok(here);
        };
        let first = u32::from(here.bits);
        loop {
            let e =
                t[usize::from(offset) + (self.bb.peek(first + u32::from(width)) >> first) as usize];
            if first + u32::from(e.bits) <= self.bb.bits {
                self.bb.drop(first + u32::from(e.bits));
                return Ok(e);
            }
            self.pull()?;
        }
    }
}

/// A decoding table pair for a block.
struct Codes {
    lencode: Table,
    lenbits: u32,
    distcode: Table,
    distbits: u32,
}

impl Back {
    /// For a window of `1 << window_bits` bytes (8..=15).
    pub fn new(window_bits: i32) -> Result<Self, BadParams> {
        if !(8..=15).contains(&window_bits) {
            return Err(BadParams);
        }
        Ok(Back {
            wbits: window_bits as u32,
            lens: [0; 320],
            codes: [Entry::ZERO; ENOUGH],
        })
    }

    /// The window size the caller's buffer must have.
    pub fn window_size(&self) -> usize {
        1 << self.wbits
    }

    /// Decode a raw deflate stream. `input` is what `next_in` holds at the start; `window` is the
    /// caller's window (`window_size()` bytes).
    pub fn run<'a, C: Callbacks<'a>>(
        &mut self,
        input: &'a [u8],
        window: &mut [u8],
        cb: &mut C,
        f: &mut Fields,
    ) -> BackEnd {
        f.msg = Msg::Clear;
        let mut r = Run {
            cb,
            chunk: input,
            pos: 0,
            dry: false,
            bb: BitBuf::default(),
            window,
            put: 0,
            have: 0,
            fast_out: None,
        };
        let ret = match self.blocks(&mut r, f) {
            Ok(ret) => ret,
            Err(Leave) => Ret::BufError,
        };
        let mut ret = ret;
        if r.put > 0 && !r.cb.output(&r.window[..r.put]) && ret == Ret::StreamEnd {
            ret = Ret::BufError;
        }
        BackEnd {
            ret,
            left: (!r.dry).then(|| r.chunk.len() - r.pos),
            fast_out: r.fast_out,
        }
    }

    fn fail(f: &mut Fields, msg: &'static CStr) -> Mode {
        f.msg = Msg::Set(msg);
        Mode::Bad
    }

    fn blocks<'a, C: Callbacks<'a>>(
        &mut self,
        r: &mut Run<'a, '_, C>,
        f: &mut Fields,
    ) -> Result<Ret, Leave> {
        let mut mode = Mode::Type;
        let mut last = false;
        let mut codes = Codes {
            lencode: Table::FixedLengths,
            lenbits: 9,
            distcode: Table::FixedDistances,
            distbits: 5,
        };
        loop {
            mode = match mode {
                Mode::Type => {
                    if last {
                        r.bb.drop(r.bb.bits & 7);
                        Mode::Done
                    } else {
                        r.need(3)?;
                        last = r.bb.take(1) == 1;
                        let kind = r.bb.take(2);
                        match kind {
                            0 => Mode::Stored,
                            1 => {
                                codes = Codes {
                                    lencode: Table::FixedLengths,
                                    lenbits: 9,
                                    distcode: Table::FixedDistances,
                                    distbits: 5,
                                };
                                Mode::Len
                            }
                            2 => Mode::Table,
                            _ => Self::fail(f, c"invalid block type"),
                        }
                    }
                }
                Mode::Stored => {
                    r.bb.drop(r.bb.bits & 7);
                    r.need(32)?;
                    if r.bb.hold & 0xffff != (r.bb.hold >> 16) ^ 0xffff {
                        Self::fail(f, c"invalid stored block lengths")
                    } else {
                        let mut length = (r.bb.hold & 0xffff) as usize;
                        r.bb.hold = 0;
                        r.bb.bits = 0;
                        while length != 0 {
                            r.more()?;
                            r.room()?;
                            let n = length.min(r.chunk.len() - r.pos).min(r.left());
                            r.window[r.put..r.put + n].copy_from_slice(&r.chunk[r.pos..r.pos + n]);
                            r.pos += n;
                            r.put += n;
                            length -= n;
                        }
                        Mode::Type
                    }
                }
                Mode::Table => match self.dynamic(r)? {
                    Ok(c) => {
                        codes = c;
                        Mode::Len
                    }
                    Err(msg) => Self::fail(f, msg),
                },
                Mode::Len => self.codes(r, &codes, f)?,
                Mode::Done => return Ok(Ret::StreamEnd),
                Mode::Bad => return Ok(Ret::DataError),
            }
        }
    }

    /// A dynamic block's header: the code-length code, then the lengths of the literal/length and
    /// distance codes, then their tables.
    fn dynamic<'a, C: Callbacks<'a>>(
        &mut self,
        r: &mut Run<'a, '_, C>,
    ) -> Result<Result<Codes, &'static CStr>, Leave> {
        r.need(14)?;
        let nlen = r.bb.take(5) as usize + 257;
        let ndist = r.bb.take(5) as usize + 1;
        let ncode = r.bb.take(4) as usize + 4;
        if nlen > 286 || ndist > 30 {
            return Ok(Err(c"too many length or distance symbols"));
        }
        for &i in &ORDER[..ncode] {
            r.need(3)?;
            self.lens[i] = r.bb.take(3) as u16;
        }
        for &i in &ORDER[ncode..] {
            self.lens[i] = 0;
        }
        let Ok(built) = tables::build(CodeSet::CodeLengths, &self.lens[..19], 7, &mut self.codes)
        else {
            return Ok(Err(c"invalid code lengths set"));
        };
        let root = built.root;
        let total = nlen + ndist;
        let mut have = 0;
        while have < total {
            // Look the code up without dropping it: a repeat reads its extra bits with it.
            let here = loop {
                let e = self.codes[r.bb.peek(root) as usize];
                if u32::from(e.bits) <= r.bb.bits {
                    break e;
                }
                r.pull()?;
            };
            let used = u32::from(here.bits);
            let symbol = here.code_length();
            if symbol < 16 {
                r.bb.drop(used);
                self.lens[have] = symbol;
                have += 1;
                continue;
            }
            let (len, repeat) = match symbol {
                16 => {
                    r.need(used + 2)?;
                    r.bb.drop(used);
                    if have == 0 {
                        return Ok(Err(c"invalid bit length repeat"));
                    }
                    (self.lens[have - 1], 3 + r.bb.take(2) as usize)
                }
                17 => {
                    r.need(used + 3)?;
                    r.bb.drop(used);
                    (0, 3 + r.bb.take(3) as usize)
                }
                _ => {
                    r.need(used + 7)?;
                    r.bb.drop(used);
                    (0, 11 + r.bb.take(7) as usize)
                }
            };
            if have + repeat > total {
                return Ok(Err(c"invalid bit length repeat"));
            }
            self.lens[have..have + repeat].fill(len);
            have += repeat;
        }
        if self.lens[256] == 0 {
            return Ok(Err(c"invalid code -- missing end-of-block"));
        }
        let Ok(lit) = tables::build(CodeSet::Lengths, &self.lens[..nlen], 9, &mut self.codes)
        else {
            return Ok(Err(c"invalid literal/lengths set"));
        };
        let at = lit.used;
        let Ok(dist) = tables::build(
            CodeSet::Distances,
            &self.lens[nlen..total],
            6,
            &mut self.codes[at..],
        ) else {
            return Ok(Err(c"invalid distances set"));
        };
        Ok(Ok(Codes {
            lencode: Table::Own(0),
            lenbits: lit.root,
            distcode: Table::Own(at),
            distbits: dist.root,
        }))
    }

    /// Decode a block's codes until its end (`Type`) or an error (`Bad`).
    fn codes<'a, C: Callbacks<'a>>(
        &mut self,
        r: &mut Run<'a, '_, C>,
        c: &Codes,
        f: &mut Fields,
    ) -> Result<Mode, Leave> {
        let wsize = r.window.len();
        loop {
            if r.chunk.len() - r.pos >= 6 && r.left() >= 258 {
                // zlib 1.3.1 set its history to `wsize - left` here, which let a distance on invalid data
                // reach the unwritten end of the caller's window and copy it out. zlib 1.4 removed that,
                // and so does this; but a distance past the window's size, which 1.3.1 takes as one into
                // this pass's output, is taken (History::reaches).
                let mut x = decode::Fast {
                    input: r.chunk,
                    pos: r.pos,
                    output: &mut *r.window,
                    out: r.put,
                    hold: r.bb.hold,
                    bits: r.bb.bits,
                };
                let stop = decode::fast(
                    &mut x,
                    table(&self.codes, c.lencode),
                    c.lenbits,
                    table(&self.codes, c.distcode),
                    c.distbits,
                    &History::Wrapped {
                        have: r.have,
                        entry: r.put,
                    },
                );
                (r.pos, r.put, r.bb.hold, r.bb.bits) = (x.pos, x.out, x.hold, x.bits);
                r.fast_out = Some(r.put);
                match stop {
                    Stop::Space => continue,
                    Stop::EndOfBlock => return Ok(Mode::Type),
                    Stop::Error(msg) => return Ok(Self::fail(f, msg)),
                }
            }
            let here = r.decode(&self.codes, c.lencode, c.lenbits)?;
            let (base, extra) = match here.kind() {
                Kind::Literal(v) => {
                    r.room()?;
                    r.window[r.put] = v as u8;
                    r.put += 1;
                    continue;
                }
                Kind::EndOfBlock => return Ok(Mode::Type),
                Kind::Base { base, extra } => (base, extra),
                Kind::Invalid | Kind::Link { .. } => {
                    return Ok(Self::fail(f, c"invalid literal/length code"));
                }
            };
            let mut length = usize::from(base);
            if extra != 0 {
                r.need(u32::from(extra))?;
                length += r.bb.take(u32::from(extra)) as usize;
            }
            let here = r.decode(&self.codes, c.distcode, c.distbits)?;
            let Kind::Base { base, extra } = here.kind() else {
                return Ok(Self::fail(f, c"invalid distance code"));
            };
            let mut dist = usize::from(base);
            if extra != 0 {
                r.need(u32::from(extra))?;
                dist += r.bb.take(u32::from(extra)) as usize;
            }
            // In the first pass over the window, only what is written so far is history.
            if dist > wsize - if r.have < wsize { r.left() } else { 0 } {
                return Ok(Self::fail(f, c"invalid distance too far back"));
            }
            while length != 0 {
                r.room()?;
                // From `dist` back, wrapping to the window's end, up to the window's end or the
                // source's.
                let (from, n) = if wsize - dist < r.left() {
                    (r.put + wsize - dist, dist - r.put)
                } else {
                    (r.put - dist, r.left())
                };
                let n = n.min(length);
                for i in 0..n {
                    r.window[r.put + i] = r.window[from + i];
                }
                r.put += n;
                length -= n;
            }
        }
    }
}
