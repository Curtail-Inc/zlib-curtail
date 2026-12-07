//! Boundary: the inflateBack exports over `zcore::inflate::back`.

use crate::args::{CStrArg, Strm, bytes, bytes_mut};
use crate::ffi::{in_func, out_func, uInt};
use crate::handle::{Kind, Open, Slot, default_alloc, free_foreign, has_state};
use crate::zalloc::{fields, store};
use crate::zutil::*;
use core::ffi::{c_int, c_uchar, c_void};
use core::ptr;
use zcore::inflate::back::{Back, Callbacks};

struct State {
    /// The caller's window, `core.window_size()` bytes (inflateBackInit_).
    window: *mut u8,
    core: Back,
}

impl Kind for State {
    const TAG: u32 = 0x494e_4642;
    /// zlib allocates the same state for inflateBack as for inflate (`struct inflate_state`), and so
    /// does this library: a caller's allocator sees the same request.
    const C_SIZE: uInt = 7160;
    /// inflateBack checks only that there is a state.
    const STRICT: bool = false;
}

/// The caller's in() and out(), and where the last input chunk is (for next_in at the end).
struct CCallbacks {
    input: unsafe extern "C" fn(*mut c_void, *mut *mut c_uchar) -> uInt,
    in_desc: *mut c_void,
    output: unsafe extern "C" fn(*mut c_void, *mut c_uchar, uInt) -> c_int,
    out_desc: *mut c_void,
    chunk: *const u8,
    chunk_len: usize,
}

impl<'a> Callbacks<'a> for CCallbacks {
    fn input(&mut self) -> &'a [u8] {
        let mut p: *mut c_uchar = ptr::null_mut();
        // SAFETY: calling the caller's in() as zlib.h specifies, with its descriptor.
        let n = unsafe { (self.input)(self.in_desc, &mut p) } as usize;
        (self.chunk, self.chunk_len) = (p, n);
        // SAFETY: zlib.h: in() returns n bytes at *buf, unchanged until in() is called again or
        // inflateBack returns (the core reads a chunk only until it asks for the next).
        unsafe { bytes(p, n) }
    }

    fn output(&mut self, data: &[u8]) -> bool {
        // SAFETY: calling the caller's out() as zlib.h specifies: the window's first data.len() bytes.
        unsafe { (self.output)(self.out_desc, data.as_ptr().cast_mut(), data.len() as uInt) == 0 }
    }
}

exports! {
    pub unsafe extern "C" fn inflateBackInit_(
        mut strm: Strm,
        window_bits: c_int,
        window: *mut c_uchar,
        version: CStrArg,
        stream_size: c_int,
    ) -> c_int {
        if !version_ok(version, stream_size) {
            return Z_VERSION_ERROR;
        }
        let me = strm.ptr();
        let Some(z) = strm.get() else {
            return Z_STREAM_ERROR;
        };
        let Ok(core) = Back::new(window_bits) else {
            return Z_STREAM_ERROR;
        };
        if window.is_null() {
            return Z_STREAM_ERROR;
        }
        z.msg = ptr::null_mut();
        let Some(slot) = Slot::<State>::new(default_alloc(z)) else {
            return Z_MEM_ERROR;
        };
        z.state = slot.fill(me, State { window, core });
        Z_OK
    }

    pub unsafe extern "C" fn inflateBack(mut strm: Strm, in_fn: in_func, in_desc: *mut c_void, out_fn: out_func, out_desc: *mut c_void) -> c_int {
        let Some(mut o) = Open::<State>::get(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        let (Some(input), Some(output)) = (in_fn, out_fn) else {
            return Z_STREAM_ERROR;
        };
        let (s, st) = o.parts();
        let (next, have) = if s.next_in.is_null() { (ptr::null(), 0) } else { (s.next_in.cast_const(), s.avail_in as usize) };
        let mut cb = CCallbacks { input, in_desc, output, out_desc, chunk: next, chunk_len: have };
        // SAFETY: zlib.h: next_in has avail_in readable bytes; the window has 1 << windowBits bytes
        // (inflateBackInit_), which the application doesn't use during inflateBack.
        let (first, window) = unsafe { (bytes(next, have), bytes_mut(st.window, st.core.window_size())) };
        let mut f = fields(s);
        let end = st.core.run(first, window, &mut cb, &mut f);
        match end.left {
            Some(left) => {
                s.next_in = cb.chunk.wrapping_add(cb.chunk_len - left).cast_mut();
                s.avail_in = left as uInt;
            }
            None => {
                s.next_in = ptr::null_mut();
                s.avail_in = 0;
            }
        }
        if let Some(put) = end.fast_out {
            s.next_out = st.window.wrapping_add(put);
            s.avail_out = (st.core.window_size() - put) as uInt;
        }
        store(s, &f);
        end.ret.code()
    }

    pub extern "C" fn inflateBackEnd(mut strm: Strm) -> c_int {
        if !strm.get().is_some_and(|z| has_state(z)) {
            return Z_STREAM_ERROR;
        }
        // zlib frees whatever state it is given. Its own, and an inflate state, are ended properly (so an
        // inflate window doesn't leak); any other block is freed as it is.
        if let Some(o) = Open::<State>::get(&mut strm) {
            o.remove();
        } else if let Some(o) = Open::<crate::inflate::State>::get(&mut strm) {
            o.remove();
        } else {
            free_foreign(strm.get().expect("checked above"));
        }
        Z_OK
    }
}
