//! Boundary: compress, compress2, compressBound, uncompress, uncompress2 over `zcore::oneshot`.

use crate::args::{bytes, bytes_mut};
use crate::ffi::uLong;
use core::ffi::c_int;
use zcore::oneshot;

const Z_DEFAULT_COMPRESSION: c_int = -1;
const Z_STREAM_ERROR: c_int = -2;

exports! {
    pub unsafe extern "C" fn compress2(dest: *mut u8, dest_len: *mut uLong, source: *const u8, source_len: uLong, level: c_int) -> c_int {
        // SAFETY: `dest_len`, when not NULL, points to the size of `dest`, which is valid for that many
        // bytes; `source` is valid for `source_len` bytes (zlib.h).
        unsafe {
            if dest_len.is_null() {
                return Z_STREAM_ERROR;
            }
            let left = *dest_len as usize;
            *dest_len = 0;
            // zlib's deflate() refuses a NULL next_out, or a NULL next_in with input to read.
            if dest.is_null() || (source.is_null() && source_len != 0) {
                return Z_STREAM_ERROR;
            }
            let (ret, n) = oneshot::compress(bytes_mut(dest, left), bytes(source, source_len as usize), level);
            *dest_len = n as uLong;
            ret.code()
        }
    }

    pub unsafe extern "C" fn compress(dest: *mut u8, dest_len: *mut uLong, source: *const u8, source_len: uLong) -> c_int {
        // SAFETY: as compress2.
        unsafe { compress2(dest, dest_len, source, source_len, Z_DEFAULT_COMPRESSION) }
    }

    pub extern "C" fn compressBound(source_len: uLong) -> uLong {
        oneshot::compress_bound(source_len)
    }

    pub unsafe extern "C" fn uncompress2(dest: *mut u8, dest_len: *mut uLong, source: *const u8, source_len: *mut uLong) -> c_int {
        // SAFETY: `dest_len` and `source_len`, when not NULL, point to the sizes of `dest` and `source`,
        // valid for that many bytes (zlib.h).
        unsafe {
            if dest_len.is_null() || source_len.is_null() {
                return Z_STREAM_ERROR;
            }
            let left = *dest_len as usize;
            // zlib's inflate() refuses a NULL next_out with room in it, or a NULL next_in with input to
            // read, before it uses any input. A NULL dest with a zero destLen is never written.
            if (dest.is_null() && left != 0) || (source.is_null() && *source_len != 0) {
                if left != 0 {
                    *dest_len = 0;
                }
                *source_len = 0;
                return Z_STREAM_ERROR;
            }
            let r = oneshot::uncompress(bytes_mut(dest, left), bytes(source, *source_len as usize));
            if left != 0 {
                *dest_len = r.written as uLong;
            }
            // zlib reports the source bytes used.
            *source_len = r.used as uLong;
            r.ret.code()
        }
    }

    pub unsafe extern "C" fn uncompress(dest: *mut u8, dest_len: *mut uLong, source: *const u8, source_len: uLong) -> c_int {
        let mut source_len = source_len;
        // SAFETY: as uncompress2.
        unsafe { uncompress2(dest, dest_len, source, &mut source_len) }
    }
}
