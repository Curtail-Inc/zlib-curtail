//! zutil.c: version, compile flags, error strings and the default allocator.

use crate::args::CStrArg;
use crate::ffi::{uInt, uLong, voidpf, z_stream};
use core::ffi::{c_char, c_int};

pub const Z_OK: c_int = 0;
pub const Z_STREAM_END: c_int = 1;
pub const Z_NEED_DICT: c_int = 2;
pub const Z_ERRNO: c_int = -1;
pub const Z_STREAM_ERROR: c_int = -2;
pub const Z_DATA_ERROR: c_int = -3;
pub const Z_MEM_ERROR: c_int = -4;
pub const Z_BUF_ERROR: c_int = -5;
pub const Z_VERSION_ERROR: c_int = -6;

pub const Z_NO_FLUSH: c_int = 0;
pub const Z_PARTIAL_FLUSH: c_int = 1;
pub const Z_SYNC_FLUSH: c_int = 2;
pub const Z_FULL_FLUSH: c_int = 3;
pub const Z_FINISH: c_int = 4;
pub const Z_BLOCK: c_int = 5;
pub const Z_TREES: c_int = 6;

pub const Z_DEFLATED: c_int = 8;
pub const MAX_WBITS: c_int = 15;
pub const DEF_WBITS: c_int = MAX_WBITS;

pub static ZLIB_VERSION: &core::ffi::CStr = c"1.3.1";

/// z_errmsg[], indexed as ERR_MSG does: 2 - err, or 9 when out of range.
static Z_ERRMSG: [&core::ffi::CStr; 10] = [
    c"need dictionary",      // Z_NEED_DICT       2
    c"stream end",           // Z_STREAM_END      1
    c"",                     // Z_OK              0
    c"file error",           // Z_ERRNO         (-1)
    c"stream error",         // Z_STREAM_ERROR  (-2)
    c"data error",           // Z_DATA_ERROR    (-3)
    c"insufficient memory",  // Z_MEM_ERROR     (-4)
    c"buffer error",         // Z_BUF_ERROR     (-5)
    c"incompatible version", // Z_VERSION_ERROR (-6)
    c"",
];

/// ERR_MSG(err)
pub fn err_msg(err: c_int) -> *mut c_char {
    let i = if !(-6..=2).contains(&err) {
        9
    } else {
        (2 - err) as usize
    };
    Z_ERRMSG[i].as_ptr().cast_mut()
}

/// zlibCompileFlags' value, computed for the target when it is built: two bits each for the sizes of
/// uInt, uLong, voidpf and z_off_t (16 bits 0, 32 bits 1, 64 bits 2, other 3), and no optional features.
const COMPILE_FLAGS: uLong = {
    let sizes = [
        size_of::<uInt>(),
        size_of::<uLong>(),
        size_of::<voidpf>(),
        size_of::<crate::ffi::z_off_t>(),
    ];
    let mut flags = 0;
    let mut i = 0;
    while i < sizes.len() {
        let code = match sizes[i] {
            2 => 0,
            4 => 1,
            8 => 2,
            _ => 3,
        };
        flags |= code << (2 * i);
        i += 1;
    }
    flags
};

exports! {
    pub extern "C" fn zlibVersion() -> *const c_char {
        ZLIB_VERSION.as_ptr()
    }

    /// sizeof(uInt) 4, uLong 8, voidpf 8, z_off_t 8; no optional features: 0xa9, as C zlib 1.3.1 here.
    pub extern "C" fn zlibCompileFlags() -> uLong {
        COMPILE_FLAGS
    }

    pub extern "C" fn zError(err: c_int) -> *const c_char {
        err_msg(err)
    }
}

/// zcalloc: malloc(items * size), with C's 32-bit unsigned multiplication (it wraps).
pub unsafe extern "C" fn zcalloc(_opaque: voidpf, items: uInt, size: uInt) -> voidpf {
    // SAFETY: malloc has no preconditions.
    unsafe { libc::malloc(items.wrapping_mul(size) as usize) }
}

/// zcfree: free(ptr).
///
/// # Safety
/// `ptr` is NULL or came from zcalloc and is not used again.
pub unsafe extern "C" fn zcfree(_opaque: voidpf, ptr: voidpf) {
    // SAFETY: the contract.
    unsafe { libc::free(ptr) }
}

/// The version check every *Init*_ function starts with: zlib compares only the first character.
pub fn version_ok(version: CStrArg, stream_size: c_int) -> bool {
    version.first() == Some(ZLIB_VERSION.to_bytes()[0] as c_char)
        && stream_size == size_of::<z_stream>() as c_int
}
