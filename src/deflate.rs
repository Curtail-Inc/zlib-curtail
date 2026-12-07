//! Boundary: the deflate exports over `zcore::deflate`.
//!
//! Each export opens the stream with zlib's state check ([`Open::get`]), calls the core on the
//! stream's buffers as slices, and writes back what zlib updates.

use crate::args::{CStrArg, HeaderArg, Out, Strm, bytes, bytes_mut};
use crate::ffi::{uInt, uLong};
use crate::handle::{Kind, Open, Slot, clear_state, default_alloc};
use crate::zalloc::{ZAlloc, fields, store};
use crate::zutil::*;
use core::ffi::{CStr, c_int};
use zcore::deflate::{Config, Deflate, GzHeader, bound_without_state};
use zcore::stream::{Flush, Msg};

pub(crate) struct State {
    /// The caller's gzip header (deflateSetHeader), read while the header is written.
    head: HeaderArg,
    core: Deflate<ZAlloc>,
}

impl Kind for State {
    const TAG: u32 = 0x4445_464c;
    /// zlib 1.3.1's `deflate_state`.
    const C_SIZE: uInt = 5952;

    fn renew(&mut self, alloc: ZAlloc) {
        self.core.renew_alloc(&alloc);
    }
}

/// The caller's `gz_header`, as the core reads it.
struct CHeader(HeaderArg);

impl GzHeader for CHeader {
    fn text(&self) -> bool {
        self.0.get_ref().is_some_and(|h| h.text != 0)
    }
    fn time(&self) -> u64 {
        self.0.get_ref().map_or(0, |h| h.time)
    }
    fn os(&self) -> i32 {
        self.0.get_ref().map_or(0, |h| h.os)
    }
    fn hcrc(&self) -> bool {
        self.0.get_ref().is_some_and(|h| h.hcrc != 0)
    }
    fn extra_len(&self) -> u32 {
        self.0.get_ref().map_or(0, |h| h.extra_len)
    }
    fn extra(&self) -> Option<&[u8]> {
        self.0.extra()
    }
    fn name(&self) -> Option<&CStr> {
        self.0.string(false)
    }
    fn comment(&self) -> Option<&CStr> {
        self.0.string(true)
    }
}

impl State {
    fn header(&self) -> Option<CHeader> {
        (!self.head.is_none()).then_some(CHeader(self.head))
    }
}

/// The header as the core takes it.
fn dyn_head(h: &Option<CHeader>) -> Option<&dyn GzHeader> {
    h.as_ref().map(|h| h as &dyn GzHeader)
}

exports! {
    pub extern "C" fn deflateInit_(strm: Strm, level: c_int, version: CStrArg, stream_size: c_int) -> c_int {
        deflateInit2_(strm, level, Z_DEFLATED, MAX_WBITS, 8, 0, version, stream_size)
    }

    #[allow(clippy::too_many_arguments)]
    pub extern "C" fn deflateInit2_(
        mut strm: Strm,
        level: c_int,
        method: c_int,
        window_bits: c_int,
        mem_level: c_int,
        strategy: c_int,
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
        z.msg = core::ptr::null_mut();
        let fns = default_alloc(z);
        let Ok(config) = Config::new(level, method, window_bits, mem_level, strategy) else {
            return Z_STREAM_ERROR;
        };
        let Some(slot) = Slot::<State>::new(fns) else {
            return Z_MEM_ERROR;
        };
        let mut f = fields(z);
        let core = Deflate::new(fns, config, &mut f);
        store(z, &f);
        match core {
            Some(core) => {
                z.state = slot.fill(me, State { head: HeaderArg::NONE, core });
                Z_OK
            }
            None => {
                z.state = core::ptr::null_mut();
                Z_MEM_ERROR
            }
        }
    }

    pub unsafe extern "C" fn deflateSetDictionary(mut strm: Strm, dictionary: *const u8, dict_length: uInt) -> c_int {
        if dictionary.is_null() {
            return Z_STREAM_ERROR;
        }
        let Some(mut o) = Open::<State>::get(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        // SAFETY: zlib.h: the dictionary holds dict_length bytes.
        let dict = unsafe { bytes(dictionary, dict_length as usize) };
        o.with_fields(|st, _, f| st.core.set_dictionary(dict, f).code())
    }

    pub unsafe extern "C" fn deflateGetDictionary(mut strm: Strm, dictionary: *mut u8, dict_length: Out<uInt>) -> c_int {
        let Some(st) = State::of(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        let dict = st.core.dictionary();
        if !dictionary.is_null() && !dict.is_empty() {
            // SAFETY: zlib.h: the caller's buffer holds a window (at least dict.len() bytes).
            unsafe { bytes_mut(dictionary, dict.len()) }.copy_from_slice(dict);
        }
        dict_length.set(dict.len() as uInt);
        Z_OK
    }

    pub extern "C" fn deflateResetKeep(strm: Strm) -> c_int {
        State::with(strm, |st, f| {
            // zlib.h: "The gzip header is returned to the default state by deflateReset()" (zlib 1.4
            // does it; 1.3.1's code didn't).
            st.head = HeaderArg::NONE;
            st.core.reset_keep(f);
            Z_OK
        })
    }

    pub extern "C" fn deflateReset(strm: Strm) -> c_int {
        State::with(strm, |st, f| {
            st.head = HeaderArg::NONE;
            st.core.reset(f);
            Z_OK
        })
    }

    pub extern "C" fn deflateSetHeader(mut strm: Strm, head: HeaderArg) -> c_int {
        match State::of(&mut strm) {
            Some(st) if st.core.takes_gzip_header() => {
                st.head = head;
                Z_OK
            }
            _ => Z_STREAM_ERROR,
        }
    }

    pub extern "C" fn deflatePending(mut strm: Strm, pending: Out<u32>, bits: Out<c_int>) -> c_int {
        let Some(st) = State::of(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        let (bytes, n) = st.core.pending();
        pending.set(bytes as u32);
        bits.set(n as c_int);
        Z_OK
    }

    pub extern "C" fn deflatePrime(mut strm: Strm, bits: c_int, value: c_int) -> c_int {
        State::of(&mut strm).map_or(Z_STREAM_ERROR, |st| st.core.prime(bits, value).code())
    }

    pub extern "C" fn deflateParams(mut strm: Strm, level: c_int, strategy: c_int) -> c_int {
        let Some(mut o) = Open::<State>::get(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        // With buffers zlib would refuse, the parameters change without a flush.
        let r = o.with_io(true, |st, io, f| {
            let head = st.header();
            st.core.params(Some(io), f, level, strategy, dyn_head(&head)).code()
        });
        r.unwrap_or_else(|| {
            o.with_fields(|st, _, f| {
                let head = st.header();
                st.core.params(None, f, level, strategy, dyn_head(&head)).code()
            })
        })
    }

    pub extern "C" fn deflateTune(mut strm: Strm, good_length: c_int, max_lazy: c_int, nice_length: c_int, max_chain: c_int) -> c_int {
        State::of(&mut strm).map_or(Z_STREAM_ERROR, |st| {
            st.core.tune(good_length, max_lazy, nice_length, max_chain);
            Z_OK
        })
    }

    #[allow(clippy::useless_conversion, reason = "uLong is C's unsigned long: 32 bits on some targets")]
    pub extern "C" fn deflateBound(mut strm: Strm, source_len: uLong) -> uLong {
        match State::of(&mut strm) {
            Some(st) => st.core.bound(source_len, dyn_head(&st.header())) as uLong,
            None => bound_without_state(source_len.into()) as uLong,
        }
    }

    pub extern "C" fn deflate(mut strm: Strm, flush: c_int) -> c_int {
        // Z_TREES and beyond are refused (deflate takes up to Z_BLOCK).
        let Some(flush) = Flush::from_code(flush).filter(|&f| f != Flush::Trees) else {
            return Z_STREAM_ERROR;
        };
        let Some(mut o) = Open::<State>::get(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        let r = o.with_io(true, |st, io, f| {
            let head = st.header();
            st.core.deflate(io, f, flush, dyn_head(&head)).code()
        });
        r.unwrap_or_else(|| {
            o.with_fields(|_, _, f| {
                f.msg = Msg::Set(c"stream error");
                Z_STREAM_ERROR
            })
        })
    }

    pub extern "C" fn deflateEnd(mut strm: Strm) -> c_int {
        let Some(mut o) = Open::<State>::get(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        let ret = o.state().core.end_status().code();
        // Dropping the state frees its buffers, in zlib's order, with the zfree they came from.
        o.remove();
        ret
    }

    pub extern "C" fn deflateCopy(mut dest: Strm, mut source: Strm) -> c_int {
        // zlib 1.4: on any failure dest is untouched but for a NULL state (1.3.1 could leave it holding
        // the source's state).
        if dest.ptr().is_null() {
            return Z_STREAM_ERROR;
        }
        let Some(mut src) = Open::<State>::get(&mut source) else {
            clear_state(dest);
            return Z_STREAM_ERROR;
        };
        let head = src.state().head;
        let alloc = src.alloc();
        let copy = Slot::<State>::new(alloc).and_then(|slot| Some((slot, src.state().core.try_clone(alloc)?)));
        let stream = *src.stream();
        // The source is not used after this point: dest may be the same stream.
        let Some((slot, core)) = copy else {
            clear_state(dest);
            return Z_MEM_ERROR;
        };
        let me = dest.ptr();
        let d = dest.get().expect("non-NULL: checked above");
        *d = stream;
        d.state = slot.fill(me, State { head, core });
        Z_OK
    }
}
