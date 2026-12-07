//! Boundary: the CRC-32 exports over `zcore::crc32`.

use crate::ffi::{uInt, uLong, z_crc_t, z_off_t, z_off64_t, z_size_t};
use zcore::crc32 as ck;

exports! {
    pub extern "C" fn get_crc_table() -> *const z_crc_t {
        ck::TABLE.as_ptr()
    }

    /// # Safety
    /// `buf` must be valid for reading `len` bytes, or NULL.
    pub unsafe extern "C" fn crc32_z(crc: uLong, buf: *const u8, len: z_size_t) -> uLong {
        if buf.is_null() {
            return 0;
        }
        // SAFETY: the caller passes `len` readable bytes at `buf` (zlib.h).
        ck::crc32(crc, unsafe { crate::args::bytes(buf, len) })
    }

    /// # Safety
    /// As [`crc32_z`].
    pub unsafe extern "C" fn crc32(crc: uLong, buf: *const u8, len: uInt) -> uLong {
        // SAFETY: the same contract, with a narrower length.
        unsafe { crc32_z(crc, buf, len as z_size_t) }
    }

    pub extern "C" fn crc32_combine64(crc1: uLong, crc2: uLong, len2: z_off64_t) -> uLong {
        ck::combine(crc1, crc2, len2)
    }

    pub extern "C" fn crc32_combine(crc1: uLong, crc2: uLong, len2: z_off_t) -> uLong {
        ck::combine(crc1, crc2, len2 as z_off64_t)
    }

    pub extern "C" fn crc32_combine_gen64(len2: z_off64_t) -> uLong {
        ck::combine_gen(len2)
    }

    pub extern "C" fn crc32_combine_gen(len2: z_off_t) -> uLong {
        ck::combine_gen(len2 as z_off64_t)
    }

    pub extern "C" fn crc32_combine_op(crc1: uLong, crc2: uLong, op: uLong) -> uLong {
        ck::combine_op(crc1, crc2, op)
    }
}
