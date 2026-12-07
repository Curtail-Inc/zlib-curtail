//! Boundary: the Adler-32 exports over `zcore::adler32`.

use crate::ffi::{Bytef, uInt, uLong, z_off_t, z_off64_t, z_size_t};
use zcore::adler32 as ck;

exports! {
    /// # Safety
    /// `buf` must be valid for reading `len` bytes, or NULL. (zlib reads one byte from `buf` when `len`
    /// is 1 before it checks for NULL; a NULL with `len == 1` is undefined in both.)
    pub unsafe extern "C" fn adler32_z(adler: uLong, buf: *const Bytef, len: z_size_t) -> uLong {
        if buf.is_null() {
            return ck::INIT;
        }
        // SAFETY: the caller passes `len` readable bytes at `buf` (zlib.h).
        let data = unsafe { crate::args::bytes(buf, len) };
        ck::adler32(adler, data)
    }

    /// # Safety
    /// As [`adler32_z`].
    pub unsafe extern "C" fn adler32(adler: uLong, buf: *const Bytef, len: uInt) -> uLong {
        // SAFETY: the same contract, with a narrower length.
        unsafe { adler32_z(adler, buf, len as z_size_t) }
    }

    pub extern "C" fn adler32_combine(adler1: uLong, adler2: uLong, len2: z_off_t) -> uLong {
        ck::combine(adler1, adler2, len2 as z_off64_t)
    }

    pub extern "C" fn adler32_combine64(adler1: uLong, adler2: uLong, len2: z_off64_t) -> uLong {
        ck::combine(adler1, adler2, len2)
    }
}
