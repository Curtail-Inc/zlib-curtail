//! The pointer arguments of zlib's functions.
//!
//! Each type here is `#[repr(transparent)]` over the raw pointer zlib.h declares, so the exported
//! signatures are zlib's. A value of one of these types only comes from a C caller (or from an `unsafe`
//! constructor), and zlib.h's rule for that argument is its invariant: a stream is NULL or a valid
//! `z_stream` whose buffers hold what `avail_in`/`avail_out` say; an out-parameter is NULL or writable;
//! a string is NULL or NUL-terminated. Every dereference of a C pointer that depends only on that rule
//! happens here, once, so the exports themselves need no `unsafe`.
//!
//! A pointer whose valid length is another argument (`crc32(crc, buf, len)`) can't carry its rule
//! alone. Those are turned into slices with [`bytes`] / [`bytes_mut`] at the call site, in an `unsafe`
//! block that names the pairing.

use crate::ffi::{gz_header, z_stream, z_streamp};
use core::ffi::{CStr, c_char};

/// The `len` bytes at `p` as a slice; NULL or a zero length is the empty slice.
///
/// # Safety
/// Unless `p` is NULL or `len` is 0, `p` must be valid for reading `len` bytes for `'a`, and they must
/// not be written through another pointer meanwhile.
pub unsafe fn bytes<'a>(p: *const u8, len: usize) -> &'a [u8] {
    if p.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: non-NULL and `len` > 0 here; validity for `len` bytes is the caller's contract.
    unsafe { core::slice::from_raw_parts(p, len) }
}

/// The `len` bytes at `p` as a mutable slice; NULL or a zero length is the empty slice.
///
/// # Safety
/// Unless `p` is NULL or `len` is 0, `p` must be valid for reading and writing `len` bytes for `'a`,
/// with no other access to them meanwhile.
pub unsafe fn bytes_mut<'a>(p: *mut u8, len: usize) -> &'a mut [u8] {
    if p.is_null() || len == 0 {
        return &mut [];
    }
    // SAFETY: non-NULL and `len` > 0 here; validity and exclusivity are the caller's contract.
    unsafe { core::slice::from_raw_parts_mut(p, len) }
}

/// A `z_streamp` argument: NULL or a valid `z_stream` that nothing else uses during the call, as zlib.h
/// requires. Its `next_in` holds `avail_in` readable bytes and `next_out` `avail_out` writable ones,
/// apart from each other; its `state` is NULL or was set by this library; and what it points to (a
/// `gz_header` given to `deflateSetHeader` or `inflateGetHeader`, inflateBack's window) stays valid while
/// the stream uses it. Two arguments may be the same stream (`inflateCopy(s, s)`): each is opened
/// through `&mut`, one at a time.
#[repr(transparent)]
#[derive(Debug)]
pub struct Strm(z_streamp);

impl Strm {
    /// # Safety
    /// `p` satisfies the rule above for as long as the `Strm` and what it opens are used.
    pub unsafe fn new(p: z_streamp) -> Strm {
        Strm(p)
    }

    /// The pointer itself (to compare, or to store as a state's owner).
    pub fn ptr(&self) -> z_streamp {
        self.0
    }

    /// The stream, if not NULL.
    pub fn get(&mut self) -> Option<&mut z_stream> {
        // SAFETY: NULL or a valid z_stream that only this call uses (the invariant); the reference is
        // tied to `&mut self`, so only one is live per argument.
        unsafe { self.0.as_mut() }
    }
}

/// An out-parameter: NULL, or a `T` the call may write. It is only ever made by a C caller, through
/// the ABI.
#[repr(transparent)]
#[derive(Debug)]
pub struct Out<T>(*mut T);

impl<T> Out<T> {
    /// Store `v`, unless the pointer is NULL.
    pub fn set(&self, v: T) {
        // SAFETY: NULL or writable (the invariant); written through the pointer, with no reference kept.
        if let Some(p) = unsafe { self.0.as_mut() } {
            *p = v;
        }
    }
}

/// A `const char *` argument: NULL or a NUL-terminated string that stays unchanged during the call.
#[repr(transparent)]
#[derive(Debug, Clone, Copy)]
pub struct CStrArg(*const c_char);

impl CStrArg {
    /// # Safety
    /// `p` is NULL or a NUL-terminated string, unchanged while the result is used.
    pub unsafe fn new(p: *const c_char) -> CStrArg {
        CStrArg(p)
    }

    pub fn get(&self) -> Option<&CStr> {
        // SAFETY: NULL or NUL-terminated (the invariant).
        (!self.0.is_null()).then(|| unsafe { CStr::from_ptr(self.0) })
    }

    /// The first byte, without reading further (zlib's version check reads only `version[0]`).
    pub fn first(&self) -> Option<c_char> {
        // SAFETY: a non-NULL string has at least its terminating byte (the invariant).
        (!self.0.is_null()).then(|| unsafe { *self.0 })
    }
}

/// A `gz_headerp` argument (`deflateSetHeader`, `inflateGetHeader`): NULL or a `gz_header` that stays
/// valid while the stream uses it, with its `extra`, `name` and `comment` buffers as zlib.h describes
/// (for inflate, `extra_max`/`name_max`/`comm_max` bytes; for deflate, `extra_len` bytes and
/// NUL-terminated strings). Kept in the stream's state.
#[repr(transparent)]
#[derive(Debug, Clone, Copy)]
pub struct HeaderArg(*mut gz_header);

impl HeaderArg {
    pub const NONE: HeaderArg = HeaderArg(core::ptr::null_mut());

    /// # Safety
    /// `p` satisfies the rule above.
    pub unsafe fn new(p: *mut gz_header) -> HeaderArg {
        HeaderArg(p)
    }

    pub fn is_none(&self) -> bool {
        self.0.is_null()
    }

    /// The header, if not NULL. Each use is short; none is held across another.
    pub fn get(&mut self) -> Option<&mut gz_header> {
        // SAFETY: NULL or a valid gz_header that the stream uses alone while it is set (the invariant).
        unsafe { self.0.as_mut() }
    }

    pub fn get_ref(&self) -> Option<&gz_header> {
        // SAFETY: as in `get`, shared.
        unsafe { self.0.as_ref() }
    }

    /// Inflate's field buffers: `extra`, `name`, `comment` with their `*_max` sizes, if not NULL.
    pub fn buffer(&mut self, field: zcore::inflate::Field) -> Option<&mut [u8]> {
        use zcore::inflate::Field;
        let h = self.get()?;
        let (p, n) = match field {
            Field::Extra => (h.extra, h.extra_max),
            Field::Name => (h.name, h.name_max),
            Field::Comment => (h.comment, h.comm_max),
        };
        // SAFETY: zlib.h: each buffer holds its `*_max` bytes when not NULL (the invariant).
        (!p.is_null()).then(|| unsafe { bytes_mut(p, n as usize) })
    }

    /// Deflate's `extra` (the low 16 bits of `extra_len` bytes, as zlib writes), if not NULL.
    pub fn extra(&self) -> Option<&[u8]> {
        let h = self.get_ref()?;
        // SAFETY: zlib.h: `extra` holds `extra_len` bytes when not NULL (the invariant).
        (!h.extra.is_null()).then(|| unsafe { bytes(h.extra, (h.extra_len & 0xffff) as usize) })
    }

    /// Deflate's `name` or `comment` string, if not NULL.
    pub fn string(&self, comment: bool) -> Option<&CStr> {
        let h = self.get_ref()?;
        let p = if comment { h.comment } else { h.name };
        // SAFETY: zlib.h: NULL or NUL-terminated (the invariant).
        (!p.is_null()).then(|| unsafe { CStr::from_ptr(p.cast()) })
    }
}
