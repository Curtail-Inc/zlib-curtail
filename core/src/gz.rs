//! gzip file access (zlib's gz* functions): buffered reading of gzip or plain files, and buffered
//! compressed writing, over a [`File`] the boundary provides.
//!
//! The caller sees the file operations (their sizes and order), the three public fields of `gzFile`
//! (`have`, `next`, `pos`, which zlib's `gzgetc` macro reads and advances itself), and the results.
//! So the buffering follows zlib's: buffer sizes, when the file is read and written and in what
//! pieces, when reads go straight into the caller's buffer, and where `next` points afterwards.
//!
//! Where zlib 1.3.1 has a bug that zlib 1.4 fixed, this follows 1.4, within 1.3.1's interface (no
//! new mode letters, no new functions): a stalled non-blocking descriptor is an error the caller can
//! retry, with partial counts; data read before an error is delivered before the error is reported;
//! a gzip stream is recognised by four header bytes, and only a member that made no output can be
//! trailing garbage; a failed write drops the caller's bytes; seeks check for overflow. Unlike 1.4,
//! a flush with nothing new to write doesn't start an empty gzip member (1.3.1's behaviour).

use crate::alloc::{Heap, try_cstring};
use crate::deflate::{Config, Deflate};
use crate::inflate::Inflate;
use crate::stream::{Fields, Flush, Io, Msg, Ret};
use std::ffi::{CStr, CString};

/// A failed `read()` or `write()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoError {
    pub errno: i32,
    /// A non-blocking descriptor that isn't ready (EAGAIN or EWOULDBLOCK): try again later.
    pub blocked: bool,
}

/// The file under a gzFile: the boundary's descriptor and libc calls.
pub trait File {
    /// `read()`: bytes read, or 0 at the end.
    fn read(&mut self, buf: &mut [u8]) -> core::result::Result<usize, IoError>;
    /// `write()`: bytes written.
    fn write(&mut self, buf: &[u8]) -> core::result::Result<usize, IoError>;
    /// `lseek()`; `None` on failure.
    fn seek(&mut self, offset: i64, whence: Whence) -> Option<i64>;
    /// strerror(`errno`), as zlib's messages give it; `None` if there is no memory for the copy.
    fn strerror(&self, errno: i32) -> Option<CString>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whence {
    Set,
    Cur,
    End,
}

/// zlib's size limits: the largest single read or write (1 GiB, gz_load's and gz_comp's `max`), and the most
/// of a caller's buffer gzread or gzwrite takes in one pass (`(unsigned)-1`). Only tests change them, to
/// reach the splits with small buffers (their expected results come from zlib built with the same limits).
#[derive(Clone, Copy, Debug)]
struct Limits {
    io: usize,
    pass: usize,
}

const LIMITS: Limits = Limits {
    io: (u32::MAX as usize >> 2) + 1,
    pass: u32::MAX as usize,
};
const GZBUFSIZE: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Read,
    Write,
    Append,
}

/// What `gzopen`'s mode string asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenMode {
    pub mode: Mode,
    pub level: i32,
    pub strategy: i32,
    pub transparent: bool,
    pub cloexec: bool,
    pub exclusive: bool,
}

impl OpenMode {
    /// Parse a mode string as zlib does: the last of r, w, a wins; digits set the level; f, h, R, F
    /// the strategy; T transparent writing; e close-on-exec; x exclusive; '+' is refused; anything
    /// else is ignored.
    pub fn parse(mode: &[u8]) -> Option<OpenMode> {
        let mut m = OpenMode {
            mode: Mode::Read,
            level: -1,
            strategy: 0,
            transparent: false,
            cloexec: false,
            exclusive: false,
        };
        let mut have_mode = false;
        for &c in mode {
            match c {
                b'0'..=b'9' => m.level = i32::from(c - b'0'),
                b'r' => (m.mode, have_mode) = (Mode::Read, true),
                b'w' => (m.mode, have_mode) = (Mode::Write, true),
                b'a' => (m.mode, have_mode) = (Mode::Append, true),
                b'+' => return None,
                b'e' => m.cloexec = true,
                b'x' => m.exclusive = true,
                b'f' => m.strategy = 1,
                b'h' => m.strategy = 2,
                b'R' => m.strategy = 3,
                b'F' => m.strategy = 4,
                b'T' => m.transparent = true,
                _ => {}
            }
        }
        // A transparent read can't be forced.
        (have_mode && !(m.mode == Mode::Read && m.transparent)).then_some(m)
    }
}

/// How reading proceeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    /// Look for a gzip header.
    Look,
    /// Copy the file as it is.
    Copy,
    /// Decompress a gzip stream.
    Gzip,
}

/// Where the public `next` points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Not set yet.
    Unset,
    /// Into the output buffer, at this offset.
    Out(usize),
    /// Into the caller's buffer of this call, at this offset (a large read decompressed there).
    User(usize),
    /// Where the boundary last put it (a caller's buffer of an earlier call).
    Stale,
}

/// Reading: what a data error in the current gzip member means (zlib 1.4's `junk`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Member {
    /// At the start of the file: gzip or a plain file is still to be decided.
    Start,
    /// A gzip member known to be one (its header bytes, or output made): its data errors are errors.
    Proven,
    /// A member after the first that has made no output yet: a data error means trailing garbage,
    /// which ends the file.
    Unproven,
}

/// One gzip file.
#[derive(Debug)]
pub struct Gz<F: File> {
    file: F,
    /// The path, or `<fd:N>`, for error messages.
    path: Vec<u8>,
    writing: bool,
    /// Buffer size once allocated (0 before), and the size asked for.
    size: usize,
    want: usize,
    input: Vec<u8>,
    out: Vec<u8>,
    /// Copying without gzip (read), or writing without compressing.
    direct: bool,
    how: How,
    /// Where the data started, for rewinding.
    start: i64,
    eof: bool,
    past: bool,
    level: i32,
    strategy: i32,
    /// A new gzip member is due once there is data (after a Z_FINISH).
    reset: bool,
    member: Member,
    /// Bytes of a forward seek still to skip (reading) or write as zeros (writing).
    skip: i64,
    /// The last read or write stalled on a non-blocking descriptor: its errno.
    again: Option<i32>,
    err: Ret,
    msg: Option<CString>,
    // The public fields.
    pub have: u32,
    pub next: Next,
    pub pos: i64,
    // The inflate or deflate stream: its input in `input` (offset, length), its output in `out`.
    inflate: Option<Inflate<Heap>>,
    deflate: Option<Deflate<Heap>>,
    strm: Fields,
    /// The stream's last message (inflate's, for data errors).
    strm_msg: Option<&'static CStr>,
    in_pos: usize,
    avail_in: usize,
    out_pos: usize,
    /// Writing: how much of the output buffer is written to the file (where the public `next` points).
    written: usize,
    avail_out: usize,
    limits: Limits,
}

/// A failure already recorded in the state (zlib's -1 returns).
#[derive(Debug)]
pub struct Failed;

type Result<T = ()> = core::result::Result<T, Failed>;

/// A zeroed buffer, or `None` if memory is short (zlib's malloc failing).
fn buffer(n: usize) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.resize(n, 0);
    Some(v)
}

impl<F: File> Gz<F> {
    /// After `open()` (and, appending, the seek to the end; reading, `start` is the position). The
    /// caller copies `path` before opening the file, as zlib allocates before it opens.
    pub fn new(file: F, path: Vec<u8>, m: &OpenMode, start: i64) -> Self {
        let writing = m.mode != Mode::Read;
        let mut g = Gz {
            file,
            path,
            writing,
            size: 0,
            want: GZBUFSIZE,
            limits: LIMITS,
            input: Vec::new(),
            out: Vec::new(),
            // An empty file reads as transparent.
            direct: m.transparent || !writing,
            how: How::Look,
            start,
            eof: false,
            past: false,
            level: m.level,
            strategy: m.strategy,
            reset: false,
            member: Member::Start,
            skip: 0,
            again: None,
            err: Ret::Ok,
            msg: None,
            have: 0,
            next: Next::Unset,
            pos: 0,
            inflate: None,
            deflate: None,
            strm: Fields::default(),
            strm_msg: None,
            in_pos: 0,
            avail_in: 0,
            out_pos: 0,
            written: 0,
            avail_out: 0,
        };
        g.clear();
        g
    }

    /// The file, once the gzFile is closed.
    pub fn into_file(self) -> F {
        self.file
    }

    pub fn is_writing(&self) -> bool {
        self.writing
    }

    /// The output buffer (where `Next::Out` points).
    pub fn out_buffer(&self) -> &[u8] {
        &self.out
    }

    /// Take the public fields as the caller left them (`gzgetc` may have advanced them): `next` as
    /// an offset into the output buffer, if it points there.
    pub fn sync(&mut self, have: u32, next_out: Option<usize>, pos: i64) {
        self.pos = pos;
        if let Some(o) = next_out {
            self.next = Next::Out(o);
            if self.writing {
                self.written = o;
            }
        }
        // `have` bytes are read from `next`: keep them within the buffer.
        self.have = match self.next {
            Next::Out(o) => have.min(self.out.len().saturating_sub(o) as u32),
            _ => 0,
        };
    }

    /// zlib's gz_reset.
    fn clear(&mut self) {
        self.have = 0;
        self.past = false;
        if self.writing {
            self.reset = false;
        } else {
            self.eof = false;
            self.how = How::Look;
            self.member = Member::Start;
        }
        self.again = None;
        self.skip = 0;
        self.error(Ret::Ok, None);
        self.pos = 0;
        self.avail_in = 0;
    }

    /// Set the error state: the code and "path: message" (zlib's gz_error). Buffered output stays
    /// readable (zlib 1.4: data read before an error is delivered first).
    fn error(&mut self, err: Ret, msg: Option<&[u8]>) {
        self.msg = None;
        self.err = err;
        let Some(msg) = msg else { return };
        // Out of memory: gzerror() gives a fixed text.
        if err == Ret::MemError {
            return;
        }
        // No memory for the message: zlib records the error as Z_MEM_ERROR instead.
        match try_cstring(&[&self.path, b": ", msg]) {
            Some(text) => self.msg = Some(text),
            None => self.err = Ret::MemError,
        }
    }

    /// Z_ERRNO with strerror(`errno`), or Z_MEM_ERROR if there is no memory for the text.
    fn fail_errno<T>(&mut self, errno: i32) -> Result<T> {
        match self.file.strerror(errno) {
            Some(t) => self.fail(Ret::Errno, t.as_bytes()),
            None => self.fail(Ret::MemError, b"out of memory"),
        }
    }

    /// A write failed: noted as a stall if it would block, and the error recorded.
    fn write_failed<T>(&mut self, e: IoError) -> Result<T> {
        if e.blocked {
            self.again = Some(e.errno);
        }
        self.fail_errno(e.errno)
    }

    fn fail<T>(&mut self, err: Ret, msg: &[u8]) -> Result<T> {
        self.error(err, Some(msg));
        Err(Failed)
    }

    /// Move the uncompressed position on by `n` bytes, or fail with "position overflow" if that passes
    /// the largest offset.
    fn advance(&mut self, n: usize) -> Result {
        match i64::try_from(n).ok().and_then(|n| self.pos.checked_add(n)) {
            Some(pos) => {
                self.pos = pos;
                Ok(())
            }
            None => {
                self.position_overflow();
                Err(Failed)
            }
        }
    }

    fn position_overflow(&mut self) {
        self.error(Ret::DataError, Some(b"position overflow"));
    }

    /// The most bytes that can still be counted before the position passes the largest offset.
    fn position_room(&self) -> usize {
        // A position of -1 (after a gzungetc at the start) leaves more room than an i64 can count.
        i64::MAX
            .checked_sub(self.pos)
            .and_then(|room| usize::try_from(room).ok())
            .unwrap_or(usize::MAX)
    }

    fn ok_or_buf(&self) -> bool {
        self.err == Ret::Ok || self.err == Ret::BufError
    }

    fn reading_ok(&self) -> bool {
        !self.writing && self.ok_or_buf()
    }

    /// The read functions' entry: reading, and no serious error, or one that is a stall to retry, or
    /// data read before the error still to deliver. A stall's error is cleared for the retry.
    fn read_entry(&mut self) -> bool {
        if self.writing || (!self.ok_or_buf() && self.again.is_none() && self.have == 0) {
            return false;
        }
        if self.again.is_some() {
            self.error(Ret::Ok, None);
        }
        true
    }

    /// Writing, with no error or only a stall to retry.
    pub fn writing_ok(&self) -> bool {
        self.writing && (self.err == Ret::Ok || self.again.is_some())
    }

    /// The write functions' entry: `writing_ok`, and the error (a stall's) cleared for the retry.
    fn write_entry(&mut self) -> bool {
        let ok = self.writing_ok();
        if ok {
            self.error(Ret::Ok, None);
        }
        ok
    }

    // ---- gzlib.c

    pub fn buffer_size(&mut self, size: u32) -> i32 {
        if self.size != 0 || size.checked_mul(2).is_none() {
            return -1;
        }
        self.want = size.max(8) as usize;
        0
    }

    pub fn rewind(&mut self) -> i32 {
        if !self.reading_ok() {
            return -1;
        }
        if self.file.seek(self.start, Whence::Set).is_none() {
            return -1;
        }
        self.clear();
        0
    }

    pub fn seek(&mut self, offset: i64, whence: i32) -> i64 {
        if !self.ok_or_buf() || (whence != 0 && whence != 1) {
            return -1;
        }
        // The new position; before the start or past the largest offset fails, changing nothing.
        let base = if whence == 0 { 0 } else { self.tell() };
        let Some(pos) = base.checked_add(offset).filter(|&p| p >= 0) else {
            return -1;
        };
        // Copying: just move in the file.
        if !self.writing && self.how == How::Copy {
            let Some(back) = pos
                .checked_sub(self.pos)
                .and_then(|d| d.checked_sub(i64::from(self.have)))
            else {
                return -1;
            };
            if self.file.seek(back, Whence::Cur).is_none() {
                return -1;
            }
            self.have = 0;
            self.eof = false;
            self.past = false;
            self.skip = 0;
            self.error(Ret::Ok, None);
            self.avail_in = 0;
            self.pos = pos;
            return pos;
        }
        // Back: only when reading, by rewinding and skipping forward.
        if pos < self.pos && (self.writing || self.rewind() == -1) {
            return -1;
        }
        let Some(mut offset) = pos.checked_sub(self.pos) else {
            return -1;
        };
        if !self.writing {
            let n = i64::from(self.have).min(offset);
            self.skip_buffered(n as u32);
            offset -= n;
        }
        // The seek sets the position again, so a read past the end no longer hides the skip.
        self.past = false;
        self.skip = offset;
        pos
    }

    fn skip_buffered(&mut self, n: u32) {
        self.have -= n;
        if let Next::Out(o) = &mut self.next {
            *o += n as usize;
        }
        self.pos += i64::from(n);
    }

    pub fn tell(&self) -> i64 {
        self.pos + if self.past { 0 } else { self.skip }
    }

    pub fn offset(&mut self) -> i64 {
        let Some(at) = self.file.seek(0, Whence::Cur) else {
            return -1;
        };
        // Reading: input buffered but not used isn't counted.
        if self.writing {
            at
        } else {
            at.checked_sub(self.avail_in as i64).unwrap_or(-1)
        }
    }

    pub fn eof(&self) -> bool {
        !self.writing && self.past
    }

    /// gzerror: the code, and the message (`None`: "out of memory"; empty if none).
    pub fn error_state(&self) -> (Ret, Option<&CStr>) {
        if self.err == Ret::MemError {
            return (self.err, None);
        }
        (self.err, Some(self.msg.as_deref().unwrap_or(c"")))
    }

    pub fn clear_error(&mut self) {
        if !self.writing {
            self.eof = false;
            self.past = false;
        }
        self.error(Ret::Ok, None);
    }

    // ---- gzread.c

    /// Read until `buf` is full or the file ends (zlib's gz_load): the bytes read, and the error if
    /// reading failed. A non-blocking descriptor that stalls after some bytes is not an error: those
    /// bytes are returned, and `again` notes the stall.
    fn load(
        file: &mut F,
        buf: &mut [u8],
        max: usize,
        eof: &mut bool,
        again: &mut Option<i32>,
    ) -> (usize, core::result::Result<(), IoError>) {
        *again = None;
        let mut have = 0;
        loop {
            let get = (buf.len() - have).min(max);
            match file.read(&mut buf[have..have + get]) {
                Ok(0) => {
                    *eof = true;
                    return (have, Ok(()));
                }
                Ok(n) => {
                    have += n;
                    if have >= buf.len() {
                        return (have, Ok(()));
                    }
                }
                Err(e) => {
                    if e.blocked {
                        *again = Some(e.errno);
                        if have != 0 {
                            return (have, Ok(()));
                        }
                    }
                    return (have, Err(e));
                }
            }
        }
    }

    /// `load`, recording a failure: the bytes read (also when it failed), and the result.
    fn load_into(&mut self, buf: &mut [u8]) -> (usize, Result) {
        let (n, r) = Self::load(
            &mut self.file,
            buf,
            self.limits.io,
            &mut self.eof,
            &mut self.again,
        );
        (n, r.or_else(|e| self.fail_errno(e.errno)))
    }

    /// Fill the input buffer after what is left in it (zlib's gz_avail).
    fn avail(&mut self) -> Result {
        if !self.ok_or_buf() {
            return Err(Failed);
        }
        if !self.eof {
            if self.avail_in != 0 {
                self.input
                    .copy_within(self.in_pos..self.in_pos + self.avail_in, 0);
            }
            self.in_pos = 0;
            let mut input = core::mem::take(&mut self.input);
            let (got, r) = self.load_into(&mut input[self.avail_in..self.size]);
            self.input = input;
            r?;
            self.avail_in += got;
        }
        Ok(())
    }

    fn reset_inflate(&mut self, member: Member) {
        if let Some(i) = &mut self.inflate {
            i.reset(&mut self.strm);
        }
        self.note_msg();
        self.how = How::Gzip;
        self.member = member;
        self.direct = false;
    }

    /// Decide how to read on (zlib's gz_look): at the start of the file, gzip or a plain copy; after
    /// a gzip member, another member once there is input. `how` stays `Look` while there is none.
    fn look(&mut self) -> Result {
        if self.size == 0 {
            let (Some(input), Some(out)) = (buffer(self.want), buffer(2 * self.want)) else {
                return self.fail(Ret::MemError, b"out of memory");
            };
            (self.input, self.out) = (input, out);
            self.size = self.want;
            self.avail_in = 0;
            self.strm = Fields::default();
            // Inflate::new only refuses a bad windowBits, and allocates its window when first needed.
            self.inflate = Some(
                Inflate::new(Heap, 15 + 16, &mut self.strm).expect("gzip with a 32 KiB window"),
            );
            self.note_msg();
        }
        if self.member == Member::Proven {
            // After a member: wait for input before starting the next, which proves itself by its
            // output (anything else is trailing garbage).
            if self.avail_in == 0 {
                self.avail()?;
                if self.avail_in == 0 {
                    return Ok(());
                }
            }
            self.reset_inflate(Member::Unproven);
            return Ok(());
        }
        // At the start: four bytes that can begin a gzip header (an empty file is a plain one). A
        // stalled non-blocking read waits for all four.
        self.avail()?;
        if self.avail_in == 0 || (self.again.is_some() && self.avail_in < 4) {
            return Ok(());
        }
        if let [31, 139, 8, flags, ..] = self.input[self.in_pos..self.in_pos + self.avail_in]
            && flags < 32
        {
            self.reset_inflate(Member::Proven);
            return Ok(());
        }
        // A plain file: what was read so far is output.
        let n = self.avail_in;
        self.out[..n].copy_from_slice(&self.input[self.in_pos..self.in_pos + n]);
        self.next = Next::Out(0);
        self.have = n as u32;
        self.avail_in = 0;
        self.how = How::Copy;
        Ok(())
    }

    fn note_msg(&mut self) {
        match self.strm.msg {
            Msg::Keep => {}
            Msg::Clear => self.strm_msg = None,
            Msg::Set(m) => self.strm_msg = Some(m),
        }
        self.strm.msg = Msg::Keep;
    }

    /// Decompress into `dst` until it is full or the gzip stream ends (zlib's gz_decomp); `have` is
    /// what was made, from the start of `dst`, also when it fails. Input that stalls is not an error;
    /// input that ends is "unexpected end of file" (Z_BUF_ERROR, and the call succeeds).
    fn decomp(&mut self, dst: &mut [u8]) -> Result {
        let mut made = 0;
        let mut ret = Ret::Ok;
        loop {
            if self.avail_in == 0 && self.avail().is_err() {
                ret = self.err;
                break;
            }
            if self.avail_in == 0 {
                if self.again.is_none() {
                    self.error(Ret::BufError, Some(b"unexpected end of file"));
                }
                break;
            }
            let inflate = self.inflate.as_mut().expect("allocated by look()");
            let mut io = Io::new(
                &self.input[self.in_pos..self.in_pos + self.avail_in],
                &mut dst[made..],
            );
            ret = inflate.inflate(&mut io, &mut self.strm, Flush::None, None);
            let (used, wrote) = (io.consumed, io.produced);
            self.in_pos += used;
            self.avail_in -= used;
            made += wrote;
            self.note_msg();
            if made != 0 {
                self.member = Member::Proven;
            }
            match ret {
                Ret::StreamError | Ret::NeedDict => {
                    self.error(
                        Ret::StreamError,
                        Some(b"internal error: inflate stream corrupt"),
                    );
                    break;
                }
                Ret::MemError => {
                    self.error(Ret::MemError, Some(b"out of memory"));
                    break;
                }
                Ret::DataError if self.member == Member::Unproven => {
                    // Not a gzip member after all: trailing garbage, which ends the file.
                    self.avail_in = 0;
                    self.eof = true;
                    self.how = How::Look;
                    ret = Ret::Ok;
                    break;
                }
                Ret::DataError => {
                    let m = self
                        .strm_msg
                        .map_or(&b"compressed data error"[..], |m| m.to_bytes());
                    self.error(Ret::DataError, Some(m));
                    break;
                }
                _ => {}
            }
            if made == dst.len() || ret == Ret::StreamEnd {
                break;
            }
        }
        self.have = made as u32;
        match ret {
            Ret::StreamEnd => {
                self.member = Member::Proven;
                self.how = How::Look;
                Ok(())
            }
            Ret::Ok => Ok(()),
            _ => Err(Failed),
        }
    }

    /// Get output into the output buffer (zlib's gz_fetch). It can fail with output made before the
    /// error, in `have`.
    fn fetch(&mut self) -> Result {
        // After a serious error, only what is buffered is delivered.
        if !self.ok_or_buf() && self.again.is_none() {
            return Err(Failed);
        }
        loop {
            match self.how {
                How::Look => {
                    self.look()?;
                    if self.how == How::Look {
                        return Ok(());
                    }
                }
                How::Copy => {
                    let mut out = core::mem::take(&mut self.out);
                    let n = 2 * self.size;
                    let (got, r) = self.load_into(&mut out[..n]);
                    self.out = out;
                    self.have = got as u32;
                    self.next = Next::Out(0);
                    return r;
                }
                How::Gzip => {
                    let mut out = core::mem::take(&mut self.out);
                    let n = 2 * self.size;
                    let r = self.decomp(&mut out[..n]);
                    self.out = out;
                    self.next = Next::Out(0);
                    r?;
                }
            }
            if !(self.have == 0 && (!self.eof || self.avail_in != 0)) {
                return Ok(());
            }
        }
    }

    /// Apply as much of a pending skip as the buffered output allows (zlib 1.4's gz_skip_have).
    fn skip_have(&mut self) {
        let n = i64::from(self.have).min(self.skip);
        self.skip_buffered(n as u32);
        self.skip -= n;
    }

    /// Skip the pending `skip` bytes of output (zlib's gz_skip).
    fn skip_output(&mut self) -> Result {
        while self.skip != 0 {
            if self.have != 0 {
                self.skip_have();
            } else if self.eof && self.avail_in == 0 {
                self.end_of_input();
                self.skip = 0;
                self.past = true;
            } else if self.fetch().is_err() && self.have == 0 {
                return Err(Failed);
            }
        }
        Ok(())
    }

    /// A pending seek, before reading.
    fn pending_skip(&mut self) -> Result {
        self.skip_output()
    }

    /// The input is used up: inside a gzip member, that is a cut stream.
    fn end_of_input(&mut self) {
        if self.how == How::Gzip && self.err == Ret::Ok {
            self.error(Ret::BufError, Some(b"unexpected end of file"));
        }
    }

    /// Reading: the buffered output, as its offset in the output buffer and its length, if there is any.
    /// Buffered bytes are always in the output buffer (`next` points elsewhere only when `have` is 0).
    fn buffered(&self) -> Option<(usize, usize)> {
        match self.next {
            Next::Out(o) if self.have != 0 => Some((o, self.have as usize)),
            _ => None,
        }
    }

    /// Copy `dst.len()` buffered bytes, from offset `o` (`buffered`), to `dst`.
    fn take_buffered(&mut self, o: usize, dst: &mut [u8]) {
        let n = dst.len();
        dst.copy_from_slice(&self.out[o..o + n]);
        self.next = Next::Out(o + n);
        self.have -= n as u32;
    }

    /// Read into `buf` (zlib's gz_read): the bytes read, less than asked at the end or on an error.
    /// An error after some bytes is left for the next call to report.
    fn read_into(&mut self, buf: &mut [u8]) -> usize {
        if buf.is_empty() || self.pending_skip().is_err() {
            return 0;
        }
        let mut got = 0;
        let mut failed = false;
        while got < buf.len() && !failed {
            let mut n = (buf.len() - got).min(self.limits.pass);
            if self.position_room() == 0 {
                // Only data past the largest offset is an overflow; the end of input is not.
                if self.buffered().is_some() {
                    self.position_overflow();
                    break;
                }
                if self.eof && self.avail_in == 0 {
                    self.end_of_input();
                    break;
                }
                failed = self.fetch().is_err() && self.have == 0;
                continue;
            }
            n = n.min(self.position_room());
            if let Some((o, have)) = self.buffered() {
                n = n.min(have);
                self.take_buffered(o, &mut buf[got..got + n]);
                // An error from the fetch that made these bytes.
                failed = self.err != Ret::Ok;
            } else if self.eof && self.avail_in == 0 {
                self.end_of_input();
                break;
            } else if self.how == How::Look || n < 2 * self.size {
                // Small reads go through the output buffer (leaving room for a gzungetc()).
                failed = self.fetch().is_err() && self.have == 0;
                continue;
            } else if self.how == How::Copy {
                let (k, r) = self.load_into(&mut buf[got..got + n]);
                n = k;
                failed = r.is_err();
            } else {
                // Large reads decompress straight into the caller's buffer.
                failed = self.decomp(&mut buf[got..got + n]).is_err();
                self.next = Next::User(got);
                n = self.have as usize;
                self.have = 0;
            }
            got += n;
            if self.advance(n).is_err() {
                break;
            }
        }
        if got < buf.len() && self.eof {
            self.past = true;
        }
        got
    }

    pub fn read(&mut self, buf: &mut [u8]) -> i32 {
        if !self.read_checked(buf.len()) {
            return -1;
        }
        let n = self.read_into(buf);
        if n == 0 {
            if !self.ok_or_buf() {
                return -1;
            }
            // Input stalled with nothing to show for it: not the end of the file.
            if let Some(errno) = self.again {
                let _ = self.fail_errno::<()>(errno);
                return -1;
            }
        }
        n as i32
    }

    /// gzread's checks, made before the caller's buffer is used: `false` if the read can't go ahead
    /// (with the error set when `len` doesn't fit in an int).
    pub fn read_checked(&mut self, len: usize) -> bool {
        if !self.read_entry() {
            return false;
        }
        if len > i32::MAX as usize {
            // A pending serious error is the one to report.
            if self.ok_or_buf() {
                self.error(Ret::StreamError, Some(b"request does not fit in an int"));
            }
            return false;
        }
        true
    }

    /// gzfread after its checks: read into `buf` (`size * nitems` bytes), in whole items.
    pub fn fread_checked(&mut self, size: usize, nitems: usize) -> Option<usize> {
        if !self.read_entry() {
            return None;
        }
        self.items_len(size, nitems)
    }

    /// The read for gzfread: whole items of `size` read into `buf`.
    pub fn fread_items(&mut self, buf: &mut [u8], size: usize) -> usize {
        if buf.is_empty() {
            0
        } else {
            self.read_into(buf) / size
        }
    }

    pub fn getc(&mut self) -> i32 {
        if !self.read_entry() {
            return -1;
        }
        if let Some((o, _)) = self.buffered() {
            if self.advance(1).is_err() {
                return -1;
            }
            let mut b = [0u8];
            self.take_buffered(o, &mut b);
            return i32::from(b[0]);
        }
        let mut b = [0u8];
        if self.read_into(&mut b) < 1 {
            -1
        } else {
            i32::from(b[0])
        }
    }

    pub fn ungetc(&mut self, c: i32) -> i32 {
        if self.writing {
            return -1;
        }
        if self.how == How::Look && self.have == 0 {
            let _ = self.look();
        }
        // After an error a byte can still be pushed back (it is data read before the error), if there
        // is a buffer to put it in.
        if !self.ok_or_buf() && self.again.is_none() && self.size == 0 {
            return -1;
        }
        if self.again.is_some() {
            self.error(Ret::Ok, None);
        }
        if self.pending_skip().is_err() || c < 0 {
            return -1;
        }
        let end = 2 * self.size;
        let Some((mut o, have)) = self.buffered() else {
            self.have = 1;
            self.next = Next::Out(end - 1);
            self.out[end - 1] = c as u8;
            self.pos -= 1;
            self.past = false;
            return c;
        };
        if have == end {
            if self.ok_or_buf() {
                self.error(Ret::DataError, Some(b"out of room to push characters"));
            }
            return -1;
        }
        // Make room before the data by moving it to the end of the buffer.
        if o == 0 {
            self.out.copy_within(0..have, end - have);
            o = end - have;
        }
        o -= 1;
        self.out[o] = c as u8;
        self.next = Next::Out(o);
        self.have += 1;
        self.pos -= 1;
        self.past = false;
        c
    }

    /// gzgets into `buf` (its length is `len`, at least 1): the length of the line read with its
    /// terminating zero, or `None` (end of file with nothing read, or an error). With room for the
    /// zero only, the line is empty.
    pub fn gets(&mut self, buf: &mut [u8]) -> Option<usize> {
        if !self.read_entry() || self.pending_skip().is_err() {
            return None;
        }
        let mut left = buf.len() - 1;
        let mut at = 0;
        while left != 0 {
            if self.have == 0 && self.fetch().is_err() && self.have == 0 {
                break;
            }
            let Some((o, have)) = self.buffered() else {
                self.past = true;
                break;
            };
            let n = left.min(have);
            let line = self.out[o..o + n].iter().position(|&b| b == b'\n');
            let n = line.map_or(n, |i| i + 1);
            if self.advance(n).is_err() {
                break;
            }
            self.take_buffered(o, &mut buf[at..at + n]);
            left -= n;
            at += n;
            if line.is_some() {
                break;
            }
        }
        if at == 0 && buf.len() > 1 {
            return None;
        }
        buf[at] = 0;
        Some(at)
    }

    pub fn direct(&mut self) -> bool {
        if !self.writing && self.how == How::Look && self.have == 0 {
            let _ = self.look();
            self.skip_have();
        }
        self.direct
    }

    /// gzclose_r before the file is closed: its result unless closing fails.
    pub fn close_read(&mut self) -> Ret {
        self.inflate = None;
        let err = if self.err == Ret::BufError {
            Ret::BufError
        } else {
            Ret::Ok
        };
        self.error(Ret::Ok, None);
        err
    }

    // ---- gzwrite.c

    /// Allocate the buffers and the deflate stream (zlib's gz_init).
    fn init(&mut self) -> Result {
        let Some(input) = buffer(2 * self.want) else {
            return self.fail(Ret::MemError, b"out of memory");
        };
        self.input = input;
        if !self.direct {
            let Some(out) = buffer(self.want) else {
                self.input = Vec::new();
                return self.fail(Ret::MemError, b"out of memory");
            };
            let config = Config::new(self.level, 8, 15 + 16, 8, self.strategy);
            let Some(d) = config
                .ok()
                .and_then(|c| Deflate::new(Heap, c, &mut self.strm))
            else {
                self.input = Vec::new();
                return self.fail(Ret::MemError, b"out of memory");
            };
            self.out = out;
            self.deflate = Some(d);
            self.in_pos = 0;
        }
        self.size = self.want;
        if !self.direct {
            self.avail_out = self.size;
            self.out_pos = 0;
            self.written = 0;
            self.next = Next::Out(0);
        }
        Ok(())
    }

    /// Compress the buffered input and write what is made (zlib's gz_comp).
    fn comp(&mut self, flush: Flush) -> Result {
        self.comp_from(flush, None, &mut 0)
    }

    /// Compress (or, transparent, write) `user` and write what is made: the bytes of `user` used, also
    /// when it fails.
    fn comp_user(&mut self, user: &[u8]) -> (usize, Result) {
        let mut used = 0;
        let r = self.comp_from(Flush::None, Some(user), &mut used);
        (used, r)
    }

    fn comp_from(&mut self, flush: Flush, user: Option<&[u8]>, used_user: &mut usize) -> Result {
        if self.size == 0 {
            self.init()?;
        }
        if self.direct {
            let data = match user {
                Some(u) => u,
                None => &self.input[self.in_pos..self.in_pos + self.avail_in],
            };
            let mut done = 0;
            let mut r = Ok(());
            while done < data.len() {
                let put = (data.len() - done).min(self.limits.io);
                self.again = None;
                match self.file.write(&data[done..done + put]) {
                    Ok(w) => done += w,
                    Err(e) => {
                        r = Err(e);
                        break;
                    }
                }
            }
            if user.is_none() {
                self.in_pos += done;
                self.avail_in -= done;
            }
            *used_user = done;
            return r.or_else(|e| self.write_failed(e));
        }
        let avail = user.map_or(self.avail_in, <[u8]>::len);
        if self.reset {
            // A new member only once there is data for it: zlib 1.3.1's rule, kept (1.4 also starts an
            // empty member on a flush). Output left unwritten by a stalled finish is the exception: a flush
            // starts the empty member, as 1.4 does, so that the loop writes the output.
            if avail == 0 && (flush == Flush::None || self.out_pos == self.written) {
                return Ok(());
            }
            self.deflate.as_mut().expect("init()").reset(&mut self.strm);
            self.reset = false;
        }
        let mut user_pos = 0;
        let mut ret = Ret::Ok;
        loop {
            if self.avail_out == 0
                || (flush != Flush::None && (flush != Flush::Finish || ret == Ret::StreamEnd))
            {
                while self.out_pos > self.written {
                    let from = self.written;
                    let put = (self.out_pos - from).min(self.limits.io);
                    self.again = None;
                    match self.file.write(&self.out[from..from + put]) {
                        Ok(w) => self.written = from + w,
                        Err(e) => return self.write_failed(e),
                    }
                    self.next = Next::Out(self.written);
                }
                if self.avail_out == 0 {
                    self.avail_out = self.size;
                    self.out_pos = 0;
                    self.written = 0;
                    self.next = Next::Out(0);
                }
            }
            let had = self.avail_out;
            let input = match user {
                Some(u) => &u[user_pos..],
                None => &self.input[self.in_pos..self.in_pos + self.avail_in],
            };
            let mut io = Io::new(
                input,
                &mut self.out[self.out_pos..self.out_pos + self.avail_out],
            );
            ret = self.deflate.as_mut().expect("init()").deflate(
                &mut io,
                &mut self.strm,
                flush,
                None,
            );
            let (used, made) = (io.consumed, io.produced);
            if user.is_some() {
                user_pos += used;
                *used_user = user_pos;
            } else {
                self.in_pos += used;
                self.avail_in -= used;
            }
            self.out_pos += made;
            self.avail_out -= made;
            if ret == Ret::StreamError {
                return self.fail(Ret::StreamError, b"internal error: deflate stream corrupt");
            }
            if had == self.avail_out {
                break;
            }
        }
        if flush == Flush::Finish {
            self.reset = true;
        }
        Ok(())
    }

    /// Compress the pending `skip` zeros (a forward seek while writing; zlib's gz_zero). `skip` and
    /// `pos` count the zeros as they are used, so a stalled write can be retried for the rest.
    fn zero(&mut self) -> Result {
        if self.size == 0 {
            self.init()?;
        }
        if self.avail_in != 0 {
            self.comp(Flush::None)?;
        }
        let mut first = true;
        while self.skip != 0 {
            let n = (self.size as i64).min(self.skip) as usize;
            if first {
                self.input[..n].fill(0);
                first = false;
            }
            self.avail_in = n;
            self.in_pos = 0;
            let r = self.comp(Flush::None);
            let used = n - self.avail_in;
            let moved = self.advance(used);
            self.skip -= used as i64;
            if r.is_err() || moved.is_err() {
                // The zeros not used are made again on the retry.
                self.avail_in = 0;
                self.in_pos = 0;
                return r;
            }
        }
        Ok(())
    }

    /// A pending seek, before writing.
    fn pending_zero(&mut self) -> Result {
        if self.skip != 0 { self.zero() } else { Ok(()) }
    }

    /// Where new input goes in the input buffer.
    fn input_end(&mut self) -> usize {
        if self.avail_in == 0 {
            self.in_pos = 0;
        }
        self.in_pos + self.avail_in
    }

    /// Write `buf` (zlib's gz_write): `buf.len()`; on an error 0, or, if a non-blocking write stalled,
    /// the bytes taken (buffered or compressed). The caller's bytes not taken are dropped.
    fn write_from(&mut self, mut buf: &[u8]) -> usize {
        let put = buf.len();
        if put == 0 {
            return 0;
        }
        if self.size == 0 && self.init().is_err() {
            return 0;
        }
        if self.pending_zero().is_err() {
            return 0;
        }
        if put > self.position_room() {
            self.position_overflow();
            return 0;
        }
        if buf.len() < self.size {
            // Small writes are buffered, compressed when the buffer is full.
            loop {
                let at = self.input_end();
                let n = (self.size - at).min(buf.len());
                self.input[at..at + n].copy_from_slice(&buf[..n]);
                self.avail_in += n;
                if self.advance(n).is_err() {
                    return 0;
                }
                buf = &buf[n..];
                if buf.is_empty() {
                    break;
                }
                if self.comp(Flush::None).is_err() {
                    return if self.again.is_some() {
                        put - buf.len()
                    } else {
                        0
                    };
                }
            }
        } else {
            // Large writes are compressed straight from the caller's buffer.
            if self.avail_in != 0 && self.comp(Flush::None).is_err() {
                return 0;
            }
            while !buf.is_empty() {
                let n = buf.len().min(self.limits.pass);
                let (used, r) = self.comp_user(&buf[..n]);
                let moved = self.advance(used);
                buf = &buf[used..];
                if r.is_err() || moved.is_err() {
                    return if self.again.is_some() {
                        put - buf.len()
                    } else {
                        0
                    };
                }
            }
        }
        put
    }

    pub fn write(&mut self, buf: &[u8]) -> i32 {
        if !self.write_checked(buf.len()) {
            return 0;
        }
        self.write_from(buf) as i32
    }

    /// gzwrite's checks, made before the caller's buffer is used: `false` if the write can't go ahead
    /// (with the error set when `len` doesn't fit in an int).
    pub fn write_checked(&mut self, len: usize) -> bool {
        if !self.write_entry() {
            return false;
        }
        if len > i32::MAX as usize {
            self.error(
                Ret::DataError,
                Some(b"requested length does not fit in int"),
            );
            return false;
        }
        true
    }

    /// gzfwrite's checks: the byte count, or `None` (with the error set on overflow).
    pub fn fwrite_checked(&mut self, size: usize, nitems: usize) -> Option<usize> {
        if !self.write_entry() {
            return None;
        }
        self.items_len(size, nitems)
    }

    /// `size * nitems` in bytes, or `None` when it overflows a `size_t` (an error, unless a serious
    /// one is pending: that is the one to report).
    fn items_len(&mut self, size: usize, nitems: usize) -> Option<usize> {
        let len = nitems.wrapping_mul(size);
        if size != 0 && len / size != nitems {
            if self.ok_or_buf() {
                self.error(Ret::StreamError, Some(b"request does not fit in a size_t"));
            }
            return None;
        }
        Some(len)
    }

    /// The write for gzfwrite: whole items of `size` written from `buf`.
    pub fn fwrite_items(&mut self, buf: &[u8], size: usize) -> usize {
        if buf.is_empty() {
            0
        } else {
            self.write_from(buf) / size
        }
    }

    pub fn putc(&mut self, c: i32) -> i32 {
        if !self.write_entry() || self.pending_zero().is_err() {
            return -1;
        }
        if self.size != 0 {
            let at = self.input_end();
            if at < self.size {
                if self.advance(1).is_err() {
                    return -1;
                }
                self.input[at] = c as u8;
                self.avail_in += 1;
                return c & 0xff;
            }
        }
        if self.write_from(&[c as u8]) != 1 {
            return -1;
        }
        c & 0xff
    }

    /// gzputs: the bytes written (fewer if a non-blocking write stalled), or -1 if none.
    pub fn puts(&mut self, s: &[u8]) -> i32 {
        if !self.write_entry() {
            return -1;
        }
        if s.len() > i32::MAX as usize {
            self.error(Ret::StreamError, Some(b"string length does not fit in int"));
            return -1;
        }
        let put = self.write_from(s);
        if !s.is_empty() && put == 0 {
            -1
        } else {
            put as i32
        }
    }

    /// Before and after gzprintf formats into the input buffer: if the buffered input runs into the
    /// second half, compress it and move what is left to the start (zlib 1.4's gz_vacate). True if
    /// more than half is still taken (a stalled write).
    fn vacate(&mut self) -> bool {
        if self.in_pos + self.avail_in <= self.size {
            return false;
        }
        let _ = self.comp(Flush::None);
        if self.avail_in != 0 {
            self.input
                .copy_within(self.in_pos..self.in_pos + self.avail_in, 0);
        }
        self.in_pos = 0;
        self.avail_in > self.size
    }

    /// gzprintf, first half: where the formatted text goes (`size` bytes after the buffered input,
    /// its last byte zeroed), or the result to return.
    pub fn printf_buffer(&mut self) -> core::result::Result<&mut [u8], Ret> {
        if !self.write_entry() {
            return Err(Ret::StreamError);
        }
        if self.size == 0 && self.init().is_err() {
            return Err(self.err);
        }
        if self.pending_zero().is_err() {
            return Err(self.err);
        }
        // zlib 1.4 vacates the buffer here, and reports a stall that leaves no room. There is always room:
        // only printf_done puts more than `size` bytes in it, and it vacates them or drops its text before
        // it returns (`gzprintf_always_has_room_after_the_buffered_input`).
        debug_assert!(
            self.in_pos + self.avail_in <= self.size,
            "gzprintf without room"
        );
        let at = self.input_end();
        let size = self.size;
        let slot = &mut self.input[at..at + size];
        slot[size - 1] = 0;
        Ok(slot)
    }

    /// gzprintf, second half: `len` bytes were formatted into the buffer (vsnprintf's result).
    pub fn printf_done(&mut self, len: i32) -> i32 {
        let at = self.in_pos + self.avail_in;
        if len <= 0 || len as usize >= self.size || self.input[at + self.size - 1] != 0 {
            return 0;
        }
        if self.advance(len as usize).is_err() {
            return self.err.code();
        }
        self.avail_in += len as usize;
        if self.vacate() {
            // A stalled write: the formatted text is dropped, to be made again by the retry.
            self.avail_in -= len as usize;
            self.pos -= i64::from(len);
            if self.again.is_some() {
                self.error(Ret::BufError, Some(b"stalled write on gzprintf"));
            }
            return self.err.code();
        }
        if self.err != Ret::Ok && self.again.is_none() {
            return self.err.code();
        }
        len
    }

    pub fn flush(&mut self, flush: i32) -> Ret {
        if !self.write_entry() {
            return Ret::StreamError;
        }
        let Some(f) = Flush::from_code(flush).filter(|_| (0..=4).contains(&flush)) else {
            return Ret::StreamError;
        };
        if self.pending_zero().is_err() {
            return self.err;
        }
        let _ = self.comp(f);
        self.err
    }

    pub fn set_params(&mut self, level: i32, strategy: i32) -> Ret {
        if !self.writing_ok() || self.direct {
            return Ret::StreamError;
        }
        self.error(Ret::Ok, None);
        if level == self.level && strategy == self.strategy {
            return Ret::Ok;
        }
        if self.pending_zero().is_err() {
            return self.err;
        }
        if self.size != 0 {
            if self.avail_in != 0 && self.comp(Flush::Block).is_err() {
                return self.err;
            }
            let d = self.deflate.as_mut().expect("init()");
            let mut io = Io::new(
                &[],
                &mut self.out[self.out_pos..self.out_pos + self.avail_out],
            );
            d.params(Some(&mut io), &mut self.strm, level, strategy, None);
            let made = io.produced;
            self.out_pos += made;
            self.avail_out -= made;
        }
        self.level = level;
        self.strategy = strategy;
        Ret::Ok
    }

    /// gzclose_w before the file is closed: its result unless closing fails.
    pub fn close_write(&mut self) -> Ret {
        let mut ret = Ret::Ok;
        if self.pending_zero().is_err() {
            ret = self.err;
        }
        if self.comp(Flush::Finish).is_err() {
            ret = self.err;
        }
        self.deflate = None;
        self.error(Ret::Ok, None);
        ret
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in memory, logging each operation's size.
    #[derive(Debug, Default)]
    struct Mem {
        data: Vec<u8>,
        at: usize,
        log: Vec<(char, usize)>,
        /// Every write fails (like /dev/full).
        full: bool,
        /// Reads fail once this many have been made.
        reads_left: Option<usize>,
        /// The errno of those failures (default EIO).
        read_errno: Option<i32>,
        /// Reads and writes stall, as a non-blocking descriptor that isn't ready.
        stall: bool,
        /// Reads return at most this many bytes, and writes take at most this many.
        piece: Option<usize>,
        /// Reads stall at this offset.
        stall_at: Option<usize>,
        /// Reads return zeros for any length, whatever the offset (a device that never ends).
        zeros: bool,
        /// Every seek returns this.
        seek_result: Option<i64>,
    }

    const EIO: i32 = 5;
    const EAGAIN: i32 = 11;
    const ENOSPC: i32 = 28;

    impl File for Mem {
        fn read(&mut self, buf: &mut [u8]) -> core::result::Result<usize, IoError> {
            if self.zeros {
                buf.fill(0);
                return Ok(buf.len());
            }
            if self.stall {
                return Err(IoError {
                    errno: EAGAIN,
                    blocked: true,
                });
            }
            if let Some(left) = &mut self.reads_left {
                if *left == 0 {
                    return Err(IoError {
                        errno: self.read_errno.unwrap_or(EIO),
                        blocked: false,
                    });
                }
                *left -= 1;
            }
            let limit = match self.stall_at {
                Some(at) if self.at >= at => {
                    return Err(IoError {
                        errno: EAGAIN,
                        blocked: true,
                    });
                }
                Some(at) => at,
                None => self.data.len(),
            };
            let n = buf
                .len()
                .min(limit.saturating_sub(self.at))
                .min(self.piece.unwrap_or(usize::MAX));
            if n > 0 {
                buf[..n].copy_from_slice(&self.data[self.at..self.at + n]);
            }
            self.at += n;
            self.log.push(('r', buf.len()));
            Ok(n)
        }
        fn write(&mut self, buf: &[u8]) -> core::result::Result<usize, IoError> {
            if self.stall {
                return Err(IoError {
                    errno: EAGAIN,
                    blocked: true,
                });
            }
            self.log.push(('w', buf.len()));
            if self.full {
                return Err(IoError {
                    errno: ENOSPC,
                    blocked: false,
                });
            }
            let buf = &buf[..buf.len().min(self.piece.unwrap_or(usize::MAX))];
            self.data.truncate(self.at);
            self.data.extend_from_slice(buf);
            self.at += buf.len();
            Ok(buf.len())
        }
        fn seek(&mut self, offset: i64, whence: Whence) -> Option<i64> {
            if self.seek_result.is_some() {
                return self.seek_result;
            }
            let base = match whence {
                Whence::Set => 0,
                Whence::Cur => self.at as i64,
                Whence::End => self.data.len() as i64,
            };
            let to = base.checked_add(offset).filter(|&t| t >= 0)?;
            self.at = to as usize;
            Some(to)
        }
        /// The text of the errnos Mem gives; any other has none, as when there is no memory for it.
        fn strerror(&self, errno: i32) -> Option<CString> {
            let texts = [
                (EIO, c"Input/output error"),
                (EAGAIN, c"Resource temporarily unavailable"),
                (ENOSPC, c"No space left on device"),
            ];
            texts.iter().find(|t| t.0 == errno).map(|t| t.1.to_owned())
        }
    }

    fn open(mode: &[u8], file: Mem) -> Gz<Mem> {
        Gz::new(file, b"mem".to_vec(), &OpenMode::parse(mode).unwrap(), 0)
    }

    fn written(text: &[u8], mode: &[u8]) -> Vec<u8> {
        let mut w = open(mode, Mem::default());
        assert_eq!(w.write(text), text.len() as i32);
        assert_eq!(w.close_write(), Ret::Ok);
        w.into_file().data
    }

    /// The data zlib 1.3.1 wrote and read with the small limits, for the expected results below.
    fn limits_data() -> Vec<u8> {
        let mut x: u64 = 7;
        (0..50_000)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                b"abcdefgh\n"[((x >> 16) % 9) as usize]
            })
            .collect()
    }

    /// The limits zlib 1.3.1 was built with for the expected results: gz_load's and gz_comp's 1 GiB limit at
    /// 1000 and gz_read's and gz_write's `(unsigned)-1` at 20000.
    const SMALL: Limits = Limits {
        io: 1000,
        pass: 20_000,
    };

    /// A file's reads and writes as excluded-limits.c prints them: each size asked, runs as `xN`.
    fn io_log(log: &[(char, usize)]) -> String {
        let mut out: Vec<String> = Vec::new();
        let mut i = 0;
        while i < log.len() {
            let run = log[i..].iter().take_while(|&&e| e == log[i]).count();
            out.push(if run > 1 {
                format!("{}{}x{run}", log[i].0, log[i].1)
            } else {
                format!("{}{}", log[i].0, log[i].1)
            });
            i += run;
        }
        out.join(" ")
    }

    /// The splits the C coverage gate excludes as impractical (more than 1 GiB or 4 GiB in one call:
    /// gzread.c 20-21 and 288, gzwrite.c 77, 106, 222 and 229), with the limits small on both sides: the
    /// sizes of every read and write, and the bytes, are zlib's.
    #[test]
    fn reads_and_writes_split_where_zlib_splits_them() {
        let data = limits_data();
        let crc = |b: &[u8]| crate::crc32::crc32(0, b);
        // gz_write's direct path in passes; gz_comp writing its buffer in pieces.
        let mut w = open(b"wb", Mem::default());
        w.limits = SMALL;
        assert_eq!(w.write(&data), 50_000);
        assert_eq!(w.close_write(), Ret::Ok);
        let gz = w.into_file();
        // The CRC skips the gzip header, whose OS byte differs between platforms.
        assert_eq!(
            (crc(&gz.data[10..]), io_log(&gz.log).as_str()),
            (0x1970_bea1, "w1000x8 w192 w1000x8 w192 w1000x7 w338")
        );
        // gz_comp writing straight from the caller, transparent.
        let mut w = open(b"wT", Mem::default());
        w.limits = SMALL;
        assert_eq!(w.write(&data), 50_000);
        assert_eq!(w.close_write(), Ret::Ok);
        let raw = w.into_file();
        assert_eq!(
            (crc(&raw.data), io_log(&raw.log).as_str()),
            (0x4204_35ae, "w1000x50")
        );
        // gz_read inflating into the caller's buffer a pass at a time; gz_load reading in pieces.
        let mut back = vec![0u8; 50_100];
        let mut r = open(
            b"rb",
            Mem {
                data: gz.data,
                ..Mem::default()
            },
        );
        r.limits = SMALL;
        assert_eq!(r.read(&mut back), 50_000);
        assert!(back[..50_000] == data[..]);
        assert_eq!(
            io_log(&r.into_file().log),
            "r1000x8 r192 r1000x8 r192 r1000x8 r854"
        );
        // gz_read copying a plain file.
        let mut r = open(
            b"rb",
            Mem {
                data: raw.data,
                ..Mem::default()
            },
        );
        r.limits = SMALL;
        assert_eq!(r.read(&mut back), 50_000);
        assert!(back[..50_000] == data[..]);
        assert_eq!(io_log(&r.into_file().log), "r1000x8 r192 r1000x43");
    }

    #[test]
    fn modes() {
        assert_eq!(OpenMode::parse(b"rb").unwrap().mode, Mode::Read);
        assert_eq!(
            OpenMode::parse(b"w9h").map(|m| (m.level, m.strategy)),
            Some((9, 2))
        );
        assert!(
            OpenMode::parse(b"r+").is_none()
                && OpenMode::parse(b"rT").is_none()
                && OpenMode::parse(b"b").is_none()
        );
    }

    #[test]
    fn write_then_read_lines_back() {
        let text = b"one\ntwo\nthree, a longer line\n".repeat(50);
        let z = written(&text, b"wb6");
        assert_eq!(&z[..2], &[31, 139]);
        let mut r = open(
            b"rb",
            Mem {
                data: z,
                ..Mem::default()
            },
        );
        assert!(!r.direct());
        let mut line = [0u8; 64];
        assert_eq!(r.gets(&mut line), Some(4));
        assert_eq!(&line[..5], b"one\n\0");
        assert_eq!(r.getc(), i32::from(b't'));
        assert_eq!(r.ungetc(i32::from(b'T')), i32::from(b'T'));
        assert_eq!(r.tell(), 4);
        let mut rest = vec![0u8; text.len()];
        let n = r.read(&mut rest) as usize;
        assert_eq!(n, text.len() - 4);
        assert_eq!(&rest[..n], &[b"Two".as_slice(), &text[7..]].concat()[..]);
        assert_eq!(r.read(&mut rest), 0);
        assert!(r.eof());
        // Back to the start by rewinding and skipping.
        assert_eq!(r.seek(8, 0), 8);
        assert_eq!(r.getc(), i32::from(b't'));
        assert_eq!(r.close_read(), Ret::Ok);
    }

    /// A [`Mem`] the test can look at while a `Gz` owns it.
    #[derive(Clone, Default)]
    struct Shared(std::rc::Rc<core::cell::RefCell<Mem>>);

    impl Shared {
        fn data(&self) -> Vec<u8> {
            self.0.borrow().data.clone()
        }
    }

    impl File for Shared {
        fn read(&mut self, buf: &mut [u8]) -> core::result::Result<usize, IoError> {
            self.0.borrow_mut().read(buf)
        }
        fn write(&mut self, buf: &[u8]) -> core::result::Result<usize, IoError> {
            self.0.borrow_mut().write(buf)
        }
        fn seek(&mut self, offset: i64, whence: Whence) -> Option<i64> {
            self.0.borrow_mut().seek(offset, whence)
        }
        fn strerror(&self, errno: i32) -> Option<CString> {
            self.0.borrow().strerror(errno)
        }
    }

    /// A gzflush(Z_FINISH) that stalls, then retried once the descriptor is ready: the stream reaches the
    /// file, as the member and then the empty member that zlib 1.4's retry leaves.
    #[test]
    fn a_retried_finish_after_a_stall_writes_the_stream() {
        let text = b"hello, hello, hello, non-blocking world\n";
        let disk = Shared::default();
        let mut w = Gz::new(
            disk.clone(),
            b"mem".to_vec(),
            &OpenMode::parse(b"w").unwrap(),
            0,
        );
        assert_eq!(w.write(text), text.len() as i32);
        disk.0.borrow_mut().stall = true;
        assert_eq!(w.flush(4), Ret::Errno);
        assert!(w.writing_ok(), "a stall can be retried");
        disk.0.borrow_mut().stall = false;
        assert_eq!(w.flush(4), Ret::Ok);
        assert_eq!(w.close_write(), Ret::Ok);
        let mut file = disk.clone();
        file.seek(0, Whence::Set);
        let mut r = Gz::new(file, b"mem".to_vec(), &OpenMode::parse(b"r").unwrap(), 0);
        let mut back = vec![0u8; 2 * text.len()];
        assert_eq!(r.read(&mut back), text.len() as i32);
        assert_eq!(&back[..text.len()], &text[..]);
        // The member, and an empty one: a header, an empty block and a trailer.
        assert_eq!(disk.data().len(), 68);
    }

    /// zlib.h: gzflush "flushes all pending output into the compressed file". This checks that the bytes
    /// are in the file before close: after a sync or full flush the file already ends at the flush's
    /// empty stored block, and close only adds to it.
    #[test]
    fn gzflush_puts_the_flushed_data_in_the_file_before_close() {
        let text = b"flushed before close; ".repeat(40);
        for flush in [2, 3] {
            let disk = Shared::default();
            let mut w = Gz::new(
                disk.clone(),
                b"mem".to_vec(),
                &OpenMode::parse(b"wb6").unwrap(),
                0,
            );
            assert_eq!(w.write(&text), text.len() as i32);
            assert!(
                disk.data().is_empty(),
                "nothing written before the flush (the buffer holds it)"
            );
            assert_eq!(w.flush(flush), Ret::Ok);
            let at_flush = disk.data();
            assert!(
                at_flush.ends_with(&[0, 0, 0xff, 0xff]),
                "flush {flush}: the file ends at the flush's stored block"
            );
            assert_eq!(w.close_write(), Ret::Ok);
            let whole = disk.data();
            assert!(
                whole.len() > at_flush.len() && whole.starts_with(&at_flush),
                "close only appends"
            );
            // Read back from the same file, from its start.
            let mut back_file = disk.clone();
            assert_eq!(back_file.seek(0, Whence::Set), Some(0));
            let mut r = Gz::new(
                back_file,
                b"mem".to_vec(),
                &OpenMode::parse(b"rb").unwrap(),
                0,
            );
            let mut back = vec![0u8; text.len() + 1];
            assert_eq!(r.read(&mut back), text.len() as i32);
            assert_eq!(&back[..text.len()], &text[..]);
        }
    }

    #[test]
    fn plain_files_copy_and_trailing_garbage_is_ignored() {
        let mut r = open(
            b"r",
            Mem {
                data: b"not gzip".to_vec(),
                ..Mem::default()
            },
        );
        let mut b = [0u8; 16];
        assert_eq!(r.read(&mut b), 8);
        assert!(r.direct());
        let mut z = written(b"hello", b"w");
        z.extend_from_slice(b"junk");
        let mut r = open(
            b"r",
            Mem {
                data: z,
                ..Mem::default()
            },
        );
        assert_eq!(r.read(&mut b), 5);
        assert_eq!(r.read(&mut b), 0);
        assert_eq!(r.error_state().0, Ret::Ok);
    }

    #[test]
    fn a_cut_stream_and_bad_data_report_errors() {
        let z = written(&[7u8; 1000], b"w");
        let mut r = open(
            b"r",
            Mem {
                data: z[..z.len() - 3].to_vec(),
                ..Mem::default()
            },
        );
        let mut b = [0u8; 2000];
        assert_eq!(r.read(&mut b), 1000);
        assert_eq!(
            r.error_state(),
            (Ret::BufError, Some(c"mem: unexpected end of file"))
        );
        let mut bad = z.clone();
        bad[10] = 0xff;
        let mut r = open(
            b"r",
            Mem {
                data: bad,
                ..Mem::default()
            },
        );
        assert_eq!(r.read(&mut b), -1);
        assert_eq!(r.error_state().0, Ret::DataError);
    }

    #[test]
    fn writes_are_buffered_and_forward_seeks_write_zeros() {
        let mut w = open(b"w", Mem::default());
        assert_eq!(w.buffer_size(16), 0);
        assert_eq!(w.putc(i32::from(b'a')), i32::from(b'a'));
        assert_eq!(w.puts(b"bc"), 2);
        assert_eq!(w.seek(10, 1), 13);
        // A pending forward seek nets with the next; a failed one changes nothing.
        assert_eq!(w.seek(-1, 1), 12);
        assert_eq!(w.seek(-20, 1), -1);
        assert_eq!(w.seek(i64::MAX, 1), -1);
        assert_eq!(w.tell(), 12);
        assert_eq!(w.seek(1, 1), 13);
        assert_eq!(w.write(b"z"), 1);
        assert_eq!(w.flush(2), Ret::Ok);
        assert_eq!(w.set_params(1, 0), Ret::Ok);
        assert_eq!(w.close_write(), Ret::Ok);
        let f = w.into_file();
        // Every write is at most the 16-byte buffer.
        assert!(f.log.iter().all(|&(op, n)| op == 'w' && n <= 16));
        let mut r = open(
            b"r",
            Mem {
                data: f.data,
                ..Mem::default()
            },
        );
        let mut b = [0u8; 32];
        assert_eq!(r.read(&mut b), 14);
        assert_eq!(&b[..14], b"abc\0\0\0\0\0\0\0\0\0\0z");
    }

    #[test]
    fn a_failed_large_write_drops_the_callers_bytes() {
        // zlib 1.4: the stream no longer points at the caller's buffer after the call, so close has
        // nothing more to write.
        let mut w = open(
            b"wT",
            Mem {
                full: true,
                ..Mem::default()
            },
        );
        assert_eq!(w.buffer_size(64), 0);
        let noise: Vec<u8> = (0..1000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        assert_eq!(w.write(&noise), 0);
        assert_eq!(
            w.error_state(),
            (Ret::Errno, Some(c"mem: No space left on device"))
        );
        assert_eq!(w.write(b"more"), 0);
        assert_eq!(w.close_write(), Ret::Ok);
        assert_eq!(w.into_file().log, [('w', 1000)]);
    }

    #[test]
    fn data_read_before_an_error_is_delivered_first() {
        // A large copy: the buffered bytes come back, and the read error with the next call.
        let data = b"plain text, not gzip. ".repeat(100);
        let mut r = open(
            b"r",
            Mem {
                data,
                reads_left: Some(1),
                ..Mem::default()
            },
        );
        assert_eq!(r.buffer_size(64), 0);
        let mut b = [0u8; 4];
        assert_eq!(r.read(&mut b), 4);
        assert!(r.direct());
        let mut big = [0u8; 1000];
        assert_eq!(r.read(&mut big), 60);
        assert_eq!(
            r.error_state(),
            (Ret::Errno, Some(c"mem: Input/output error"))
        );
        assert_eq!(r.read(&mut big), -1);
        // Stored data with a bad check value: all of it is output, then the error.
        let text = b"stored, then a bad check value".repeat(10);
        let mut z = written(&text, b"w0");
        let n = z.len();
        z[n - 8] ^= 1;
        let mut r = open(
            b"r",
            Mem {
                data: z,
                ..Mem::default()
            },
        );
        let mut back = vec![0u8; 1000];
        assert_eq!(r.read(&mut back), text.len() as i32);
        assert_eq!(
            r.error_state(),
            (Ret::DataError, Some(c"mem: incorrect data check"))
        );
        assert_eq!(r.read(&mut back), -1);
        assert_eq!(r.getc(), -1);
    }

    #[test]
    fn a_byte_can_be_pushed_back_after_an_error() {
        let mut z = written(b"abc", b"w");
        let n = z.len();
        z[n - 8] ^= 1;
        let mut r = open(
            b"r",
            Mem {
                data: z,
                ..Mem::default()
            },
        );
        assert_eq!(r.getc(), i32::from(b'a'));
        let mut b = [0u8; 8];
        assert_eq!(r.read(&mut b), 2);
        assert_eq!(r.error_state().0, Ret::DataError);
        assert_eq!(r.ungetc(i32::from(b'c')), i32::from(b'c'));
        assert_eq!(r.getc(), i32::from(b'c'));
        assert_eq!(r.getc(), -1);
    }

    #[test]
    fn four_header_bytes_make_a_gzip_file_and_unproven_members_are_garbage() {
        // Two bytes of a gzip header are a plain file.
        let mut r = open(
            b"r",
            Mem {
                data: vec![31, 139],
                ..Mem::default()
            },
        );
        let mut b = [0u8; 8];
        assert_eq!(r.read(&mut b), 2);
        assert!(r.direct());
        assert_eq!(r.error_state().0, Ret::Ok);
        // A second "member" that is a gzip header and then bad data, with no output: garbage.
        let mut z = written(b"hello", b"w");
        z.extend_from_slice(&[31, 139, 8, 0, 0, 0, 0, 0, 0, 3, 0xff, 0xff, 0xff]);
        let mut r = open(
            b"r",
            Mem {
                data: z,
                ..Mem::default()
            },
        );
        assert_eq!(r.read(&mut b), 5);
        assert_eq!(r.read(&mut b), 0);
        assert_eq!(r.error_state().0, Ret::Ok);
        // A second member cut short: the stream was a member, so it is a cut stream.
        let mut z = written(b"hello", b"w");
        let second = written(b"world", b"w");
        z.extend_from_slice(&second[..second.len() - 4]);
        let mut r = open(
            b"r",
            Mem {
                data: z,
                ..Mem::default()
            },
        );
        assert_eq!(r.read(&mut b), 8);
        assert_eq!(&b, b"hellowor");
        assert_eq!(r.read(&mut b), 2);
        assert_eq!(
            r.error_state(),
            (Ret::BufError, Some(c"mem: unexpected end of file"))
        );
    }

    #[test]
    fn gets_with_room_for_the_zero_only_reads_an_empty_line() {
        let mut r = open(
            b"r",
            Mem {
                data: written(b"line\n", b"w"),
                ..Mem::default()
            },
        );
        let mut one = [9u8; 1];
        assert_eq!(r.gets(&mut one), Some(0));
        assert_eq!(one, [0]);
        let mut b = [0u8; 8];
        assert_eq!(r.gets(&mut b), Some(5));
    }

    #[test]
    fn a_stalled_read_is_an_error_to_retry() {
        let text = b"non-blocking input arrives in pieces. ".repeat(20);
        let z = written(&text, b"w");
        // Two bytes, then nothing yet: not enough to tell gzip from a plain file.
        let mut r = open(
            b"r",
            Mem {
                data: z.clone(),
                stall_at: Some(2),
                ..Mem::default()
            },
        );
        let mut back = vec![0u8; text.len() + 1];
        assert_eq!(r.read(&mut back), -1);
        assert_eq!(
            r.error_state(),
            (Ret::Errno, Some(c"mem: Resource temporarily unavailable"))
        );
        assert!(!r.eof());
        // Half the file.
        r.file.stall_at = Some(z.len() / 2);
        let first = r.read(&mut back);
        assert!(first > 0, "{first}");
        assert!(!r.direct());
        // A stall with no output to show: an error, and not the end of the file.
        let before = r.tell();
        assert_eq!(r.read(&mut back[first as usize..]), -1);
        assert_eq!(r.error_state().0, Ret::Errno);
        assert_eq!(r.tell(), before);
        // The rest.
        r.file.stall_at = None;
        let rest = r.read(&mut back[first as usize..]);
        assert_eq!((first + rest) as usize, text.len());
        assert_eq!(&back[..text.len()], &text[..]);
        assert_eq!(r.close_read(), Ret::Ok);
    }

    #[test]
    fn a_stalled_write_counts_what_it_took_and_is_retried() {
        let noise: Vec<u8> = (0..5000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        for (mode, chunk) in [(&b"w"[..], 1000), (b"w", 10), (b"wT", 1000), (b"wT", 10)] {
            let disk = Shared::default();
            let mut w = Gz::new(
                disk.clone(),
                b"mem".to_vec(),
                &OpenMode::parse(mode).unwrap(),
                0,
            );
            assert_eq!(w.buffer_size(64), 0);
            let mut at = 0;
            let mut stalls = 0;
            while at < noise.len() {
                // Every other call stalls.
                disk.0.borrow_mut().stall = at % 2 == 0 && stalls < 50;
                let end = (at + chunk).min(noise.len());
                let n = w.write(&noise[at..end]);
                if disk.0.borrow().stall {
                    stalls += 1;
                    assert!(w.writing_ok(), "a stall can be retried");
                    if n == 0 {
                        assert_eq!(
                            w.error_state(),
                            (Ret::Errno, Some(c"mem: Resource temporarily unavailable"))
                        );
                        // An odd offset, so the retry doesn't stall.
                        disk.0.borrow_mut().stall = false;
                        let m = w.write(&noise[at..at + 1]);
                        assert_eq!(m, 1, "{mode:?} {chunk}");
                        at += 1;
                        continue;
                    }
                }
                assert!(n > 0, "{mode:?} {chunk} at {at}");
                at += n as usize;
            }
            disk.0.borrow_mut().stall = false;
            assert_eq!(w.tell(), noise.len() as i64);
            assert_eq!(w.close_write(), Ret::Ok);
            assert!(stalls > 0);
            let mut file = disk.clone();
            file.seek(0, Whence::Set);
            let mut r = Gz::new(file, b"mem".to_vec(), &OpenMode::parse(b"r").unwrap(), 0);
            let mut back = vec![0u8; noise.len() + 1];
            assert_eq!(r.read(&mut back), noise.len() as i32, "{mode:?} {chunk}");
            assert_eq!(&back[..noise.len()], &noise[..]);
        }
    }

    #[test]
    fn a_stalled_gzprintf_asks_to_be_tried_again() {
        let disk = Shared::default();
        let mut w = Gz::new(
            disk.clone(),
            b"mem".to_vec(),
            &OpenMode::parse(b"wT").unwrap(),
            0,
        );
        assert_eq!(w.buffer_size(16), 0);
        let printf = |w: &mut Gz<Shared>, text: &[u8]| -> i32 {
            match w.printf_buffer() {
                Ok(slot) => {
                    slot[..text.len()].copy_from_slice(text);
                    slot[text.len()] = 0;
                    w.printf_done(text.len() as i32)
                }
                Err(r) => r.code(),
            }
        };
        assert_eq!(printf(&mut w, b"0123456789"), 10);
        disk.0.borrow_mut().stall = true;
        // Past the first half: the write stalls with more than half the buffer taken.
        assert_eq!(printf(&mut w, b"abcdefghij"), Ret::BufError.code());
        assert_eq!(
            w.error_state(),
            (Ret::BufError, Some(c"mem: stalled write on gzprintf"))
        );
        assert_eq!(w.tell(), 10);
        disk.0.borrow_mut().stall = false;
        assert_eq!(printf(&mut w, b"abcdefghij"), 10);
        assert_eq!(w.close_write(), Ret::Ok);
        assert_eq!(disk.data(), b"0123456789abcdefghij");

        // A write that fails is not a stall: gzprintf reports it, and refuses after it.
        let disk = Shared::default();
        let mut w = Gz::new(
            disk.clone(),
            b"mem".to_vec(),
            &OpenMode::parse(b"wT").unwrap(),
            0,
        );
        assert_eq!(w.buffer_size(16), 0);
        assert_eq!(printf(&mut w, b"0123456789"), 10);
        disk.0.borrow_mut().full = true;
        assert_eq!(printf(&mut w, b"abcdefghij"), Ret::Errno.code());
        assert_eq!(printf(&mut w, b"abcdefghij"), Ret::StreamError.code());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "Miri stops at an allocation it can't make instead of failing it"
    )]
    fn buffers_that_cannot_be_allocated_are_out_of_memory() {
        // More than any allocation can hold: refused by try_reserve_exact without allocating.
        let mut r = open(
            b"r",
            Mem {
                data: written(b"text", b"w"),
                ..Mem::default()
            },
        );
        r.want = isize::MAX as usize;
        assert_eq!(r.getc(), -1);
        assert_eq!(r.error_state(), (Ret::MemError, None));
        // No output buffer to push a byte back into (zlib 1.4's gzungetc).
        assert_eq!(r.ungetc(i32::from(b'x')), -1);
        let mut w = open(b"w", Mem::default());
        w.want = isize::MAX as usize;
        assert_eq!(w.write(b"x"), 0);
        assert_eq!(w.error_state(), (Ret::MemError, None));
    }

    #[test]
    #[cfg_attr(miri, ignore = "allocates 2 GiB")]
    fn puts_refuses_a_string_longer_than_an_int() {
        // Zeroed and never read, so only address space is used.
        let long = vec![0u8; i32::MAX as usize + 1];
        let mut w = open(b"w", Mem::default());
        assert_eq!(w.puts(&long), -1);
        assert_eq!(
            w.error_state(),
            (
                Ret::StreamError,
                Some(c"mem: string length does not fit in int")
            )
        );
    }

    #[test]
    fn puts_needs_a_healthy_write_file_and_offset_counts_unused_input() {
        let z = written(b"some text", b"w");
        let len = z.len() as i64;
        let mut r = open(
            b"r",
            Mem {
                data: z,
                ..Mem::default()
            },
        );
        assert_eq!(r.puts(b"x"), -1);
        assert_eq!(r.getc(), i32::from(b's'));
        // All of the file was read; what is buffered but not yet inflated doesn't count.
        assert_eq!(r.offset(), len - r.avail_in as i64);
        let mut w = open(
            b"a",
            Mem {
                data: b"old".to_vec(),
                ..Mem::default()
            },
        );
        assert_eq!(w.file.seek(0, Whence::End), Some(3));
        assert_eq!(w.offset(), 3);
    }

    #[test]
    fn writing_resumes_after_clearerr() {
        let mut w = open(
            b"wT",
            Mem {
                full: true,
                ..Mem::default()
            },
        );
        assert_eq!(w.buffer_size(64), 0);
        assert_eq!(w.write(&[1u8; 500]), 0);
        w.clear_error();
        w.file.full = false;
        assert_eq!(w.write(b"after"), 5);
        assert_eq!(w.close_write(), Ret::Ok);
        assert_eq!(w.into_file().data, b"after");
    }

    #[test]
    fn set_params_with_the_same_level_still_changes_the_strategy() {
        let text = b"abcabcabc, again and again. ".repeat(40);
        let compress = |strategy: Option<i32>| {
            let mut w = open(b"wb6", Mem::default());
            if let Some(s) = strategy {
                assert_eq!(w.set_params(6, s), Ret::Ok);
            }
            assert_eq!(w.write(&text), text.len() as i32);
            assert_eq!(w.close_write(), Ret::Ok);
            w.into_file().data
        };
        let (default, huffman) = (compress(None), compress(Some(2)));
        // Huffman only finds no matches, so the repeated text no longer shrinks.
        assert!(
            huffman.len() > default.len() * 4,
            "{} vs {}",
            huffman.len(),
            default.len()
        );
        assert_eq!(compress(Some(0)), default);
    }

    #[test]
    fn transparent_writing() {
        assert_eq!(written(b"as is", b"wT"), b"as is");
    }
    #[test]
    fn gzprintf_always_has_room_after_the_buffered_input() {
        // printf_buffer relies on it (zlib 1.4 vacates the buffer there): whatever writes, printfs and
        // flushes came before, stalled, failed or partial, at most `size` bytes are buffered.
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..if cfg!(miri) { 10 } else { 2000 } {
            let mode: &[u8] = if rnd(2) == 0 { b"w" } else { b"wT" };
            let disk = Shared::default();
            let mut w = Gz::new(
                disk.clone(),
                b"mem".to_vec(),
                &OpenMode::parse(mode).unwrap(),
                0,
            );
            let size = 8 + rnd(40);
            assert_eq!(w.buffer_size(size as u32), 0);
            disk.0.borrow_mut().piece = if rnd(2) == 0 {
                Some(1 + rnd(20) as usize)
            } else {
                None
            };
            for _ in 0..40 {
                {
                    let mut d = disk.0.borrow_mut();
                    d.stall = rnd(3) == 0;
                    d.full = rnd(25) == 0;
                }
                match rnd(4) {
                    0 | 1 => {
                        let len = rnd(3 * size) as usize;
                        if let Ok(slot) = w.printf_buffer() {
                            let n = len.min(slot.len() - 1);
                            slot[..n].fill(b'p');
                            slot[n] = 0;
                            let _ = w.printf_done(n as i32);
                        }
                    }
                    2 => {
                        let _ = w.write(&vec![b'x'; rnd(3 * size) as usize]);
                    }
                    _ => {
                        let _ = w.flush(rnd(5) as i32);
                    }
                }
                assert!(w.size == 0 || w.in_pos + w.avail_in <= w.size);
            }
        }
    }

    #[test]
    fn a_read_error_without_text_for_it_is_out_of_memory() {
        // The error's message holds strerror's text: with no memory for it, the error is Z_MEM_ERROR,
        // as zlib's gz_error makes it when it can't allocate the message.
        let mut r = open(
            b"r",
            Mem {
                data: written(b"text", b"w"),
                reads_left: Some(0),
                read_errno: Some(77),
                ..Mem::default()
            },
        );
        let mut b = [0u8; 8];
        assert_eq!(r.read(&mut b), -1);
        assert_eq!(r.error_state(), (Ret::MemError, None));
    }

    #[test]
    fn a_member_that_ends_with_the_input_buffer_is_followed_by_the_next() {
        let first = written(b"first member, ", b"w");
        let mut data = first.clone();
        data.extend(written(b"second member", b"w"));
        // The input buffer holds the first member exactly: the next one takes another read.
        let mut r = open(
            b"r",
            Mem {
                data,
                ..Mem::default()
            },
        );
        assert_eq!(r.buffer_size(first.len() as u32), 0);
        let mut back = [0u8; 64];
        let n = r.read(&mut back);
        assert_eq!(&back[..n as usize], b"first member, second member");
        assert_eq!(r.error_state().0, Ret::Ok);
    }

    #[test]
    fn every_cut_of_a_gzip_member_is_an_unexpected_end_of_file() {
        // zlib 1.4: input that ends inside a member is reported however the output buffer lines up with
        // it, also when the last byte of input fills the output buffer exactly. Stored, so output keeps
        // pace with input.
        let text: Vec<u8> = (0..300u32).map(|i| (i * 7 % 251) as u8).collect();
        let z = written(&text, b"w0");
        for size in [8u32, 16, 33] {
            for cut in 10..z.len() {
                for step in [1usize, 7, 64] {
                    let mut r = open(
                        b"r",
                        Mem {
                            data: z[..cut].to_vec(),
                            ..Mem::default()
                        },
                    );
                    assert_eq!(r.buffer_size(size), 0);
                    let mut got = Vec::new();
                    let mut b = vec![0u8; step];
                    loop {
                        let n = r.read(&mut b);
                        if n <= 0 {
                            assert_eq!(n, 0, "size {size} cut {cut} step {step}");
                            break;
                        }
                        got.extend_from_slice(&b[..n as usize]);
                    }
                    assert_eq!(got, text[..got.len()], "size {size} cut {cut} step {step}");
                    assert_eq!(
                        r.error_state(),
                        (Ret::BufError, Some(c"mem: unexpected end of file")),
                        "size {size} cut {cut} step {step}"
                    );
                }
            }
        }
    }

    #[test]
    fn reading_nothing_after_a_stall_reports_the_stall() {
        // zlib 1.4's gzread clears a stall's error on entry; a read that gives nothing while input is
        // stalled reports it again, so that it isn't taken for the end of the file.
        let mut r = open(
            b"r",
            Mem {
                data: written(b"text", b"w"),
                stall: true,
                ..Mem::default()
            },
        );
        let mut b = [0u8; 8];
        assert_eq!(r.read(&mut b), -1);
        assert_eq!(
            r.error_state(),
            (Ret::Errno, Some(c"mem: Resource temporarily unavailable"))
        );
        assert_eq!(r.read(&mut []), -1);
        assert_eq!(
            r.error_state(),
            (Ret::Errno, Some(c"mem: Resource temporarily unavailable"))
        );
        r.file.stall = false;
        assert_eq!(r.read(&mut b), 4);
        assert_eq!(&b[..4], b"text");
    }

    #[test]
    fn ungetc_after_a_stall_clears_it_and_pushes_the_byte() {
        // zlib 1.4's gzungetc: a stall is not a serious error.
        let mut r = open(
            b"r",
            Mem {
                data: written(b"text", b"w"),
                stall: true,
                ..Mem::default()
            },
        );
        assert_eq!(r.getc(), -1);
        assert_eq!(r.error_state().0, Ret::Errno);
        assert_eq!(r.ungetc(i32::from(b'>')), i32::from(b'>'));
        assert_eq!(r.error_state().0, Ret::Ok);
        r.file.stall = false;
        let mut b = [0u8; 8];
        assert_eq!(r.read(&mut b), 5);
        assert_eq!(&b[..5], b">text");
    }

    #[test]
    fn gets_on_stalled_input_fails_and_reads_the_line_once_it_comes() {
        let mut r = open(
            b"r",
            Mem {
                data: written(b"a line\nmore", b"w"),
                stall: true,
                ..Mem::default()
            },
        );
        let mut b = [0u8; 16];
        assert_eq!(r.gets(&mut b), None);
        assert_eq!(
            r.error_state(),
            (Ret::Errno, Some(c"mem: Resource temporarily unavailable"))
        );
        r.file.stall = false;
        assert_eq!(r.gets(&mut b), Some(7));
        assert_eq!(&b[..8], b"a line\n\0");
    }

    #[test]
    fn a_write_after_a_stalled_finish_is_refused_by_deflate() {
        // As zlib 1.4 does for a non-blocking finish followed by a write: a gzflush(Z_FINISH)
        // that stalls leaves deflate finishing its stream, so a write that needs deflate before the flush
        // is retried is refused, reported as an internal error. Retrying the flush first ends the member,
        // and the write starts another.
        let noise: Vec<u8> = (0..8000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        for retry in [false, true] {
            let disk = Shared::default();
            let mut w = Gz::new(
                disk.clone(),
                b"mem".to_vec(),
                &OpenMode::parse(b"wb1").unwrap(),
                0,
            );
            assert_eq!(w.buffer_size(1000), 0);
            assert_eq!(w.write(&noise[..3000]), 3000);
            disk.0.borrow_mut().stall = true;
            assert_eq!(w.flush(4), Ret::Errno);
            disk.0.borrow_mut().stall = false;
            if !retry {
                assert_eq!(w.write(&noise[3000..]), 0);
                assert_eq!(
                    w.error_state(),
                    (
                        Ret::StreamError,
                        Some(c"mem: internal error: deflate stream corrupt")
                    )
                );
                continue;
            }
            assert_eq!(w.flush(4), Ret::Ok);
            assert_eq!(w.write(&noise[3000..]), 5000);
            assert_eq!(w.close_write(), Ret::Ok);
            let mut file = disk.clone();
            file.seek(0, Whence::Set);
            let mut r = Gz::new(file, b"mem".to_vec(), &OpenMode::parse(b"r").unwrap(), 0);
            let mut back = vec![0u8; noise.len() + 1];
            assert_eq!(r.read(&mut back), noise.len() as i32);
            assert_eq!(&back[..noise.len()], &noise[..]);
        }
    }

    fn zeros_reader() -> Gz<Mem> {
        let mut r = open(
            b"r",
            Mem {
                zeros: true,
                ..Mem::default()
            },
        );
        let mut b = [0u8; 1];
        assert_eq!(r.read(&mut b), 1);
        r
    }

    fn assert_position_overflow<F: File>(g: &Gz<F>) {
        assert_eq!(
            g.error_state(),
            (Ret::DataError, Some(c"mem: position overflow"))
        );
    }

    #[test]
    fn read_to_the_largest_position_refuses_to_go_further() {
        let mut r = zeros_reader();
        assert_eq!(r.seek(i64::MAX, 0), i64::MAX);
        let mut b = [0u8; 16];
        assert_eq!(r.read(&mut b), -1);
        assert_position_overflow(&r);
        assert_eq!(r.tell(), i64::MAX);
    }

    #[test]
    fn read_stops_at_the_largest_position() {
        let mut r = zeros_reader();
        assert_eq!(r.seek(i64::MAX - 4, 0), i64::MAX - 4);
        let mut b = [0u8; 16];
        assert_eq!(r.read(&mut b), 4);
        assert_eq!(r.tell(), i64::MAX);
        assert_eq!(r.read(&mut b), -1);
        assert_position_overflow(&r);
    }

    #[test]
    fn getc_and_gets_at_the_largest_position_refuse() {
        let mut r = zeros_reader();
        assert_eq!(r.seek(i64::MAX, 0), i64::MAX);
        assert_eq!(r.getc(), -1);
        assert_position_overflow(&r);
        assert_eq!(r.tell(), i64::MAX);

        let mut r = zeros_reader();
        assert_eq!(r.seek(i64::MAX, 0), i64::MAX);
        let mut b = [0u8; 8];
        assert_eq!(r.gets(&mut b), None);
        assert_position_overflow(&r);
    }

    #[test]
    fn write_past_the_largest_position_refuses() {
        for len in [100, 100_000] {
            let mut w = open(b"w", Mem::default());
            w.pos = i64::MAX - 10;
            assert_eq!(w.write(&vec![b'x'; len]), 0);
            assert_position_overflow(&w);
            assert_eq!(w.tell(), i64::MAX - 10);
        }
    }

    #[test]
    fn putc_and_printf_past_the_largest_position_refuse() {
        let mut w = open(b"w", Mem::default());
        w.pos = i64::MAX;
        assert_eq!(w.putc(i32::from(b'x')), -1);
        assert_position_overflow(&w);
        assert_eq!(w.tell(), i64::MAX);

        let mut w = open(b"w", Mem::default());
        w.pos = i64::MAX - 2;
        let buf = w.printf_buffer().unwrap();
        buf[..5].copy_from_slice(b"hello");
        assert_eq!(w.printf_done(5), Ret::DataError.code());
        assert_position_overflow(&w);
        assert_eq!(w.tell(), i64::MAX - 2);
    }

    #[test]
    fn offset_is_refused_only_when_the_subtraction_overflows() {
        let mut r = open(
            b"r",
            Mem {
                seek_result: Some(i64::MIN + 1),
                ..Mem::default()
            },
        );
        r.avail_in = 10;
        assert_eq!(r.offset(), -1);
        let mut r = open(
            b"r",
            Mem {
                seek_result: Some(-5000),
                ..Mem::default()
            },
        );
        r.avail_in = 10;
        assert_eq!(r.offset(), -5010);
        let mut w = open(
            b"w",
            Mem {
                seek_result: Some(-5000),
                ..Mem::default()
            },
        );
        assert_eq!(w.offset(), -5000);
    }

    #[test]
    fn end_of_file_at_the_largest_position_is_not_an_overflow() {
        let open_at_max = || {
            let mut r = open(
                b"r",
                Mem {
                    data: b"hello world\n".to_vec(),
                    ..Mem::default()
                },
            );
            let mut b = [0u8; 1];
            assert_eq!(r.read(&mut b), 1);
            assert_eq!(r.seek(i64::MAX, 0), i64::MAX);
            r
        };
        let mut r = open_at_max();
        let mut b = [0u8; 16];
        assert_eq!(r.read(&mut b), 0);
        assert_eq!(r.error_state().0, Ret::Ok);
        assert!(r.eof());
        let mut r = open_at_max();
        assert_eq!(r.getc(), -1);
        assert_eq!(r.error_state().0, Ret::Ok);
        assert!(r.eof());
        let mut r = open_at_max();
        assert_eq!(r.gets(&mut b), None);
        assert_eq!(r.error_state().0, Ret::Ok);
        assert!(r.eof());
    }

    #[test]
    fn seek_after_reading_to_the_end_keeps_the_pending_skip() {
        // Upstream zlib pull request 1407: after a read past the end, successive SEEK_CURs add up and gztell
        // agrees with gzseek, as in zlib 1.3.1. zlib 1.4 gives 3000 and 3010.
        let data = written(&[0u8; 3000], b"w");
        let drained = || {
            let mut r = open(
                b"r",
                Mem {
                    data: data.clone(),
                    ..Mem::default()
                },
            );
            let mut b = [0u8; 512];
            while r.read(&mut b) > 0 {}
            assert!(r.eof());
            assert_eq!(r.tell(), 3000);
            r
        };
        let mut r = drained();
        assert_eq!(r.seek(187, 1), 3187);
        assert_eq!(r.tell(), 3187);
        assert_eq!(r.seek(10, 1), 3197);
        assert_eq!(r.tell(), 3197);
        // The skip still ends at the end of the file when a read applies it.
        let mut b = [0u8; 16];
        assert_eq!(r.read(&mut b), 0);
        assert_eq!(r.tell(), 3000);
        let mut r = drained();
        assert_eq!(r.seek(3187, 0), 3187);
        assert_eq!(r.tell(), 3187);
    }

    #[test]
    fn seek_after_ungetc_at_the_start_refuses_a_position_it_cannot_reach() {
        let mut r = open(
            b"r",
            Mem {
                data: b"hello world\n".to_vec(),
                ..Mem::default()
            },
        );
        assert_eq!(r.ungetc(i32::from(b'x')), i32::from(b'x'));
        assert_eq!(r.tell(), -1);
        assert_eq!(r.seek(i64::MAX, 0), -1);
        assert_eq!(r.tell(), -1);
        let mut b = [0u8; 4];
        assert_eq!(r.read(&mut b), 4);
        assert_eq!(&b, b"xhel");
    }
}
