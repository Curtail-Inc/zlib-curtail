//! Boundary: the inflate exports over `zcore::inflate`.
//!
//! Each export opens the stream with zlib's state check ([`Open::get`]), calls the core on the
//! stream's buffers as slices, and writes back what zlib updates.

use crate::args::{CStrArg, HeaderArg, Out, Strm, bytes, bytes_mut};
use crate::ffi::{gz_header, uInt, uLong};
use crate::handle::{Kind, Open, Slot, clear_state, default_alloc};
use crate::zalloc::{ZAlloc, fields, store};
use crate::zutil::*;
use core::ffi::{c_int, c_long};
use zcore::inflate::{Field, Header, Inflate};
use zcore::stream::Flush;

/// What `strm->state` holds.
pub(crate) struct State {
    /// The caller's gzip header (`inflateGetHeader`), filled in while the core reads one.
    head: HeaderArg,
    core: Inflate<ZAlloc>,
}

impl Kind for State {
    const TAG: u32 = 0x494e_464c;
    /// zlib 1.3.1's `struct inflate_state` (zlib's own infcover sets byte limits from it).
    const C_SIZE: uInt = 7160;

    fn renew(&mut self, alloc: ZAlloc) {
        self.core.renew_alloc(alloc);
    }
}

/// The caller's `gz_header`, as the core fills it in.
struct CHeader(HeaderArg);

impl CHeader {
    fn h(&mut self) -> &mut gz_header {
        self.0
            .get()
            .expect("non-NULL: checked before a CHeader is made")
    }
}

impl Header for CHeader {
    fn set_done(&mut self, done: i32) {
        self.h().done = done;
    }
    fn set_text(&mut self, text: i32) {
        self.h().text = text;
    }
    fn set_time(&mut self, time: u64) {
        self.h().time = time as uLong;
    }
    fn set_os(&mut self, xflags: i32, os: i32) {
        let h = self.h();
        h.xflags = xflags;
        h.os = os;
    }
    fn set_extra_len(&mut self, len: u32) {
        self.h().extra_len = len;
    }
    fn extra_len(&self) -> u32 {
        self.0.get_ref().map_or(0, |h| h.extra_len)
    }
    fn extra(&mut self) -> Option<&mut [u8]> {
        self.0.buffer(Field::Extra)
    }
    fn name(&mut self) -> Option<&mut [u8]> {
        self.0.buffer(Field::Name)
    }
    fn comment(&mut self) -> Option<&mut [u8]> {
        self.0.buffer(Field::Comment)
    }
    fn clear(&mut self, field: Field) {
        let h = self.h();
        match field {
            Field::Extra => h.extra = core::ptr::null_mut(),
            Field::Name => h.name = core::ptr::null_mut(),
            Field::Comment => h.comment = core::ptr::null_mut(),
        }
    }
    fn set_hcrc(&mut self, hcrc: i32) {
        self.h().hcrc = hcrc;
    }
}

exports! {
    pub extern "C" fn inflateInit2_(mut strm: Strm, window_bits: c_int, version: CStrArg, stream_size: c_int) -> c_int {
        if !version_ok(version, stream_size) {
            return Z_VERSION_ERROR;
        }
        let me = strm.ptr();
        let Some(z) = strm.get() else {
            return Z_STREAM_ERROR;
        };
        z.msg = core::ptr::null_mut();
        let alloc = default_alloc(z);
        let Some(slot) = Slot::<State>::new(alloc) else {
            return Z_MEM_ERROR;
        };
        let mut f = fields(z);
        match Inflate::new(alloc, window_bits, &mut f) {
            Ok(core) => {
                z.state = slot.fill(me, State { head: HeaderArg::NONE, core });
                store(z, &f);
                Z_OK
            }
            Err(_) => {
                z.state = core::ptr::null_mut();
                Z_STREAM_ERROR
            }
        }
    }

    pub extern "C" fn inflateInit_(strm: Strm, version: CStrArg, stream_size: c_int) -> c_int {
        inflateInit2_(strm, DEF_WBITS, version, stream_size)
    }

    pub extern "C" fn inflateResetKeep(strm: Strm) -> c_int {
        State::with(strm, |st, f| {
            st.core.reset_keep(f);
            Z_OK
        })
    }

    pub extern "C" fn inflateReset(strm: Strm) -> c_int {
        State::with(strm, |st, f| {
            st.core.reset(f);
            Z_OK
        })
    }

    pub extern "C" fn inflateReset2(strm: Strm, window_bits: c_int) -> c_int {
        State::with(strm, |st, f| if st.core.reset2(window_bits, f).is_ok() { Z_OK } else { Z_STREAM_ERROR })
    }

    pub extern "C" fn inflatePrime(strm: Strm, bits: c_int, value: c_int) -> c_int {
        State::with(strm, |st, _| if st.core.prime(bits, value).is_ok() { Z_OK } else { Z_STREAM_ERROR })
    }

    pub extern "C" fn inflate(mut strm: Strm, flush: c_int) -> c_int {
        let Some(mut o) = Open::<State>::get(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        let flush = Flush::from_code(flush).unwrap_or(Flush::None);
        let ret = o.with_io(true, |st, io, f| {
            let mut header = CHeader(st.head);
            let head = (st.core.wants_header() && !st.head.is_none()).then_some(&mut header as &mut dyn Header);
            st.core.inflate(io, f, flush, head).code()
        });
        ret.unwrap_or(Z_STREAM_ERROR)
    }

    pub extern "C" fn inflateEnd(mut strm: Strm) -> c_int {
        match Open::<State>::get(&mut strm) {
            Some(o) => {
                // Dropping the state frees the window with the zfree it came from.
                o.remove();
                Z_OK
            }
            None => Z_STREAM_ERROR,
        }
    }

    pub unsafe extern "C" fn inflateGetDictionary(mut strm: Strm, dictionary: *mut u8, dict_length: Out<uInt>) -> c_int {
        let Some(st) = State::of(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        let have = st.core.dictionary_len();
        if !dictionary.is_null() && have > 0 {
            // SAFETY: zlib.h: dictionary has room for the window's contents (up to 32K).
            st.core.copy_dictionary(unsafe { bytes_mut(dictionary, have) });
        }
        dict_length.set(have as uInt);
        Z_OK
    }

    pub unsafe extern "C" fn inflateSetDictionary(mut strm: Strm, dictionary: *const u8, dict_length: uInt) -> c_int {
        let Some(mut o) = Open::<State>::get(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        let st = o.state();
        // SAFETY: zlib.h: dictionary has dict_length readable bytes.
        let dict = unsafe { bytes(dictionary, dict_length as usize) };
        st.core.set_dictionary(dict).code()
    }

    pub extern "C" fn inflateGetHeader(mut strm: Strm, mut head: HeaderArg) -> c_int {
        let Some(st) = State::of(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        if st.core.want_header().is_err() {
            return Z_STREAM_ERROR;
        }
        if let Some(h) = head.get() {
            h.done = 0;
        }
        st.head = head;
        Z_OK
    }

    pub extern "C" fn inflateSync(mut strm: Strm) -> c_int {
        let Some(mut o) = Open::<State>::get(&mut strm) else {
            return Z_STREAM_ERROR;
        };
        o.with_io(false, |st, io, f| st.core.sync(io, f).code()).expect("unchecked buffers are not refused")
    }

    pub extern "C" fn inflateSyncPoint(mut strm: Strm) -> c_int {
        State::of(&mut strm).map_or(Z_STREAM_ERROR, |st| c_int::from(st.core.sync_point()))
    }

    pub extern "C" fn inflateCopy(mut dest: Strm, mut source: Strm) -> c_int {
        // zlib 1.4: on any failure dest is untouched but for a NULL state.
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

    pub extern "C" fn inflateUndermine(mut strm: Strm, _subvert: c_int) -> c_int {
        // zlib 1.3.1 is built without INFLATE_ALLOW_INVALID_DISTANCE_TOOFAR_ARRR: it refuses.
        State::of(&mut strm).map_or(Z_STREAM_ERROR, |_| Z_DATA_ERROR)
    }

    pub extern "C" fn inflateValidate(mut strm: Strm, check: c_int) -> c_int {
        State::of(&mut strm).map_or(Z_STREAM_ERROR, |st| {
            st.core.validate(check != 0);
            Z_OK
        })
    }

    pub extern "C" fn inflateMark(mut strm: Strm) -> c_long {
        State::of(&mut strm).map_or(-(1 << 16), |st| st.core.mark() as c_long)
    }

    pub extern "C" fn inflateCodesUsed(mut strm: Strm) -> uLong {
        State::of(&mut strm).map_or(uLong::MAX, |st| st.core.codes_used() as uLong)
    }
}
