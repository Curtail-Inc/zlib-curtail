//! Boundary: the gz* exports over `zcore::gz`.
//!
//! A `gzFile` points to a `State` whose first member is the `struct gzFile_s` that zlib.h's
//! `gzgetc()` macro reads and advances. Each export takes those three fields as the caller left them,
//! calls the core, and writes them back. File I/O is libc's open/read/write/lseek/close on the
//! descriptor, as zlib does; gzprintf formats with libc's vsnprintf.

use crate::args::{CStrArg, Out, bytes, bytes_mut};
use crate::ffi::{gzFile, gzFile_s, z_off_t, z_off64_t};
use crate::zutil::*;
use core::ffi::{CStr, VaList, c_char, c_int, c_uint, c_void};
use core::ptr;
use std::ffi::CString;
use std::io::Write as _;
use zcore::alloc::{try_copy, try_cstring};
use zcore::gz::{File, Gz, IoError, Mode, Next, OpenMode, Whence};
use zcore::stream::Ret;

/// Marks a block as a gz state (zlib checks `state->mode`).
const TAG: u32 = 0x475a_4649;

#[repr(C)]
struct State {
    x: gzFile_s,
    tag: u32,
    core: Gz<Fd>,
}

const _: () = assert!(core::mem::offset_of!(State, x) == 0);

/// The file descriptor.
#[derive(Debug)]
struct Fd(c_int);

/// The error of the call that just failed: errno, and whether it is a non-blocking descriptor that
/// isn't ready (zlib's BLOCKED()).
fn last_error() -> IoError {
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    IoError {
        errno,
        blocked: errno == libc::EAGAIN || errno == libc::EWOULDBLOCK,
    }
}

impl File for Fd {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, IoError> {
        // SAFETY: `buf` is valid for writing `buf.len()` bytes.
        let n = unsafe { libc::read(self.0, buf.as_mut_ptr().cast(), buf.len()) };
        // zlib's gz_load reads into an int.
        let n = n as c_int;
        if n < 0 {
            Err(last_error())
        } else {
            Ok(n as usize)
        }
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize, IoError> {
        // SAFETY: `buf` is valid for reading `buf.len()` bytes.
        let n = unsafe { libc::write(self.0, buf.as_ptr().cast(), buf.len()) } as c_int;
        if n < 0 {
            Err(last_error())
        } else {
            Ok(n as usize)
        }
    }

    fn strerror(&self, errno: i32) -> Option<CString> {
        // SAFETY: strerror returns a NUL-terminated string valid until the next strerror call; it is
        // copied at once.
        try_cstring(&[unsafe { CStr::from_ptr(libc::strerror(errno)) }.to_bytes()])
    }

    fn seek(&mut self, offset: i64, whence: Whence) -> Option<i64> {
        let w = match whence {
            Whence::Set => libc::SEEK_SET,
            Whence::Cur => libc::SEEK_CUR,
            Whence::End => libc::SEEK_END,
        };
        // SAFETY: lseek has no memory effects.
        let at = unsafe { libc::lseek(self.0, offset, w) };
        (at != -1).then_some(at)
    }
}

/// A `gzFile` argument: NULL or a file this library's gzopen/gzdopen returned and that is not yet
/// closed, which nothing else uses during the call (zlib.h). It is only ever made by a C caller,
/// through the ABI.
#[repr(transparent)]
#[derive(Debug)]
pub struct GzArg(gzFile);

impl GzArg {
    /// The file's state, if it is one of ours.
    fn state(&mut self) -> Option<&mut State> {
        // SAFETY: NULL or a live State from `open` (the invariant); tied to `&mut self`.
        let st = unsafe { self.0.cast::<State>().as_mut() }?;
        (st.tag == TAG).then_some(st)
    }

    /// Take the file back from the caller, who gives it up (gzclose).
    fn into_box(self) -> Option<Box<State>> {
        let st = core::ptr::NonNull::new(self.0.cast::<State>())?;
        // SAFETY: a non-NULL file is a live State made by Box::into_raw in `open` (the invariant), and
        // the caller gives it up: this is its only owner from here.
        Some(unsafe { Box::from_raw(st.as_ptr()) })
    }
}

impl State {
    /// Take the public fields as the caller left them.
    fn take_public(&mut self) {
        let out = self.core.out_buffer();
        let at = (self.x.next as usize).wrapping_sub(out.as_ptr() as usize);
        let next = (!self.x.next.is_null() && !out.is_empty() && at <= out.len()).then_some(at);
        self.core.sync(self.x.have, next, self.x.pos);
    }

    /// Write the public fields back; `user` is the caller's buffer of this call, if any.
    fn put_public(&mut self, user: *mut u8) {
        self.x.have = self.core.have;
        self.x.pos = self.core.pos;
        match self.core.next {
            Next::Unset => self.x.next = ptr::null_mut(),
            Next::Out(o) => {
                self.x.next = self.core.out_buffer().as_ptr().wrapping_add(o).cast_mut()
            }
            Next::User(o) => {
                self.x.next = user.wrapping_add(o);
                self.core.next = Next::Stale;
            }
            Next::Stale => {}
        }
    }
}

/// Run `f` on the state of `file`, syncing the public fields around it; `none` if `file` isn't one.
fn with<R>(mut file: GzArg, none: R, user: *mut u8, f: impl FnOnce(&mut Gz<Fd>) -> R) -> R {
    let Some(st) = file.state() else { return none };
    st.take_public();
    let r = f(&mut st.core);
    st.put_public(user);
    r
}

// ---------------------------------------------------------------- gzlib.c

fn open(path: &CStr, fd: c_int, mode: CStrArg) -> gzFile {
    let Some(mode) = mode.get() else {
        return ptr::null_mut();
    };
    let Some(m) = OpenMode::parse(mode.to_bytes()) else {
        return ptr::null_mut();
    };
    // The state's memory and the path's copy, before the file is opened (created, truncated), as zlib
    // allocates both first. No memory: NULL, with the file untouched. Box::new would abort instead.
    let mut slot: Vec<State> = Vec::new();
    if slot.try_reserve_exact(1).is_err() {
        return ptr::null_mut();
    }
    let Some(path_copy) = try_copy(path.to_bytes()) else {
        return ptr::null_mut();
    };
    let flags = if m.cloexec { libc::O_CLOEXEC } else { 0 }
        | match m.mode {
            Mode::Read => libc::O_RDONLY,
            w => {
                libc::O_WRONLY
                    | libc::O_CREAT
                    | if m.exclusive { libc::O_EXCL } else { 0 }
                    | if w == Mode::Write {
                        libc::O_TRUNC
                    } else {
                        libc::O_APPEND
                    }
            }
        };
    let fd = if fd > -1 {
        fd
    } else {
        // SAFETY: `path` is NUL-terminated.
        unsafe { libc::open(path.as_ptr(), flags, 0o666 as c_uint) }
    };
    if fd == -1 {
        return ptr::null_mut();
    }
    let mut file = Fd(fd);
    let mut start = 0;
    match m.mode {
        // So that gzoffset() is right.
        Mode::Append => _ = file.seek(0, Whence::End),
        // Where to rewind to.
        Mode::Read => start = file.seek(0, Whence::Cur).unwrap_or(0),
        Mode::Write => {}
    }
    let core = Gz::new(file, path_copy, &m, start);
    // Into the room reserved above: neither the push nor the boxing allocates.
    slot.push(State {
        x: gzFile_s {
            have: 0,
            next: ptr::null_mut(),
            pos: 0,
        },
        tag: TAG,
        core,
    });
    let st: Box<[State; 1]> = slot.into_boxed_slice().try_into().ok().expect("one state");
    // A `[State; 1]` has the layout of a `State`, so `into_box` frees it as one.
    Box::into_raw(st).cast()
}

/// Close `file` after `finish` (zlib's gzclose_r and gzclose_w): free the state, close the descriptor.
fn close(mut file: GzArg, writing: bool, finish: impl FnOnce(&mut Gz<Fd>) -> Ret) -> c_int {
    let Some(st) = file.state() else {
        return Z_STREAM_ERROR;
    };
    if st.core.is_writing() != writing {
        return Z_STREAM_ERROR;
    }
    st.take_public();
    let mut ret = finish(&mut st.core).code();
    st.tag = 0;
    let st = file.into_box().expect("checked above");
    let fd = st.core.into_file().0;
    // SAFETY: the descriptor this file owns, closed once (the state is gone).
    if unsafe { libc::close(fd) } == -1 {
        ret = Z_ERRNO;
    }
    ret
}

unsafe extern "C" {
    fn vsnprintf(s: *mut c_char, n: usize, format: *const c_char, ap: VaList) -> c_int;
}

exports! {
    // ------------------------------------------------------------ gzlib.c

    pub extern "C" fn gzopen(path: CStrArg, mode: CStrArg) -> gzFile {
        match path.get() {
            Some(path) => open(path, -1, mode),
            None => ptr::null_mut(),
        }
    }

    pub extern "C" fn gzopen64(path: CStrArg, mode: CStrArg) -> gzFile {
        gzopen(path, mode)
    }

    pub extern "C" fn gzdopen(fd: c_int, mode: CStrArg) -> gzFile {
        if fd == -1 {
            return ptr::null_mut();
        }
        // "<fd:N>", formatted on the stack: open() makes the one allocated copy.
        let mut buf = [0u8; 32];
        let mut w = &mut buf[..];
        write!(w, "<fd:{fd}>\0").expect("fits in 32 bytes");
        let path = CStr::from_bytes_until_nul(&buf).expect("NUL-terminated");
        open(path, fd, mode)
    }

    pub extern "C" fn gzbuffer(file: GzArg, size: c_uint) -> c_int {
        with(file, -1, ptr::null_mut(), |g| g.buffer_size(size))
    }

    pub extern "C" fn gzrewind(file: GzArg) -> c_int {
        with(file, -1, ptr::null_mut(), Gz::rewind)
    }

    pub extern "C" fn gzseek64(file: GzArg, offset: z_off64_t, whence: c_int) -> z_off64_t {
        with(file, -1, ptr::null_mut(), |g| g.seek(offset, whence))
    }

    pub extern "C" fn gzseek(file: GzArg, offset: z_off_t, whence: c_int) -> z_off_t {
        gzseek64(file, offset, whence)
    }

    pub extern "C" fn gztell64(file: GzArg) -> z_off64_t {
        with(file, -1, ptr::null_mut(), |g| g.tell())
    }

    pub extern "C" fn gztell(file: GzArg) -> z_off_t {
        gztell64(file)
    }

    pub extern "C" fn gzoffset64(file: GzArg) -> z_off64_t {
        with(file, -1, ptr::null_mut(), Gz::offset)
    }

    pub extern "C" fn gzoffset(file: GzArg) -> z_off_t {
        gzoffset64(file)
    }

    pub extern "C" fn gzeof(file: GzArg) -> c_int {
        with(file, 0, ptr::null_mut(), |g| c_int::from(g.eof()))
    }

    pub extern "C" fn gzerror(mut file: GzArg, errnum: Out<c_int>) -> *const c_char {
        let Some(st) = file.state() else { return ptr::null() };
        let (err, msg) = st.core.error_state();
        errnum.set(err.code());
        // The message lives in the state until the error changes.
        msg.map_or(c"out of memory".as_ptr(), CStr::as_ptr)
    }

    pub extern "C" fn gzclearerr(file: GzArg) {
        with(file, (), ptr::null_mut(), Gz::clear_error)
    }

    // ------------------------------------------------------------ gzread.c

    pub unsafe extern "C" fn gzread(file: GzArg, buf: *mut c_void, len: c_uint) -> c_int {
        with(file, -1, buf.cast(), |g| {
            // zlib checks the file and the length before it uses `buf`, even a NULL one.
            if !g.read_checked(len as usize) {
                return -1;
            }
            // SAFETY: zlib.h: `buf` is valid for writing `len` bytes.
            g.read(unsafe { bytes_mut(buf.cast(), len as usize) })
        })
    }

    pub unsafe extern "C" fn gzfread(buf: *mut c_void, size: usize, nitems: usize, file: GzArg) -> usize {
        with(file, 0, buf.cast(), |g| match g.fread_checked(size, nitems) {
            // SAFETY: zlib.h: `buf` is valid for writing `size * nitems` bytes (`len`, checked not to
            // overflow).
            Some(len) => g.fread_items(unsafe { bytes_mut(buf.cast(), len) }, size),
            None => 0,
        })
    }

    pub extern "C" fn gzgetc(file: GzArg) -> c_int {
        with(file, -1, ptr::null_mut(), Gz::getc)
    }

    pub extern "C" fn gzgetc_(file: GzArg) -> c_int {
        gzgetc(file)
    }

    pub extern "C" fn gzungetc(c: c_int, file: GzArg) -> c_int {
        with(file, -1, ptr::null_mut(), |g| g.ungetc(c))
    }

    pub unsafe extern "C" fn gzgets(file: GzArg, buf: *mut c_char, len: c_int) -> *mut c_char {
        if buf.is_null() || len < 1 {
            return ptr::null_mut();
        }
        // SAFETY: zlib.h: `buf` is valid for writing `len` bytes.
        let out = unsafe { bytes_mut(buf.cast(), len as usize) };
        let got = with(file, None, ptr::null_mut(), |g| g.gets(out));
        if got.is_some() { buf } else { ptr::null_mut() }
    }

    pub extern "C" fn gzdirect(file: GzArg) -> c_int {
        with(file, 0, ptr::null_mut(), |g| c_int::from(g.direct()))
    }

    pub extern "C" fn gzclose_r(file: GzArg) -> c_int {
        close(file, false, Gz::close_read)
    }

    // ------------------------------------------------------------ gzwrite.c

    pub unsafe extern "C" fn gzwrite(file: GzArg, buf: *const c_void, len: c_uint) -> c_int {
        with(file, 0, ptr::null_mut(), |g| {
            // zlib checks the file and the length before it uses `buf`, even a NULL one.
            if !g.write_checked(len as usize) {
                return 0;
            }
            // SAFETY: zlib.h: `buf` is valid for reading `len` bytes.
            g.write(unsafe { bytes(buf.cast(), len as usize) })
        })
    }

    pub unsafe extern "C" fn gzfwrite(buf: *const c_void, size: usize, nitems: usize, file: GzArg) -> usize {
        with(file, 0, ptr::null_mut(), |g| match g.fwrite_checked(size, nitems) {
            // SAFETY: zlib.h: `buf` is valid for reading `size * nitems` bytes (`len`, checked not to
            // overflow).
            Some(len) => g.fwrite_items(unsafe { bytes(buf.cast(), len) }, size),
            None => 0,
        })
    }

    pub extern "C" fn gzputc(file: GzArg, c: c_int) -> c_int {
        with(file, -1, ptr::null_mut(), |g| g.putc(c))
    }

    pub extern "C" fn gzputs(file: GzArg, s: CStrArg) -> c_int {
        with(file, -1, ptr::null_mut(), |g| {
            if !g.writing_ok() {
                return -1;
            }
            // zlib reads the string only once its file checks out (a NULL string is undefined there).
            g.puts(s.get().map_or(&[][..], CStr::to_bytes))
        })
    }

    pub unsafe extern "C" fn gzvprintf(file: GzArg, format: *const c_char, va: VaList) -> c_int {
        with(file, Z_STREAM_ERROR, ptr::null_mut(), |g| {
            let slot = match g.printf_buffer() {
                Ok(slot) => slot,
                Err(r) => return r.code(),
            };
            // SAFETY: `format` and `va` as vsnprintf requires (zlib.h); the slot is `slot.len()` writable
            // bytes of the state's input buffer, unused until printf_done.
            let len = unsafe { vsnprintf(slot.as_mut_ptr().cast(), slot.len(), format, va) };
            g.printf_done(len)
        })
    }

    pub unsafe extern "C" fn gzprintf(file: GzArg, format: *const c_char, va: ...) -> c_int {
        // SAFETY: as gzvprintf.
        unsafe { gzvprintf(file, format, va) }
    }

    pub extern "C" fn gzflush(file: GzArg, flush: c_int) -> c_int {
        with(file, Z_STREAM_ERROR, ptr::null_mut(), |g| g.flush(flush).code())
    }

    pub extern "C" fn gzsetparams(file: GzArg, level: c_int, strategy: c_int) -> c_int {
        with(file, Z_STREAM_ERROR, ptr::null_mut(), |g| g.set_params(level, strategy).code())
    }

    pub extern "C" fn gzclose_w(file: GzArg) -> c_int {
        close(file, true, Gz::close_write)
    }

    // ------------------------------------------------------------ gzclose.c

    pub extern "C" fn gzclose(mut file: GzArg) -> c_int {
        let Some(st) = file.state() else { return Z_STREAM_ERROR };
        if st.core.is_writing() { gzclose_w(file) } else { gzclose_r(file) }
    }
}
