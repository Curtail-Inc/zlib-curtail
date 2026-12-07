//! Boundary: the caller's `zalloc`/`zfree` as the core's allocator, and the stream fields the core
//! reads and updates.

use crate::ffi::{uInt, voidpf, z_stream};
use core::ffi::{c_char, c_void};
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;
use zcore::alloc::{Alloc, Buffer};
use zcore::stream::{Fields, Msg};

type AllocFn = unsafe extern "C" fn(voidpf, uInt, uInt) -> voidpf;
type FreeFn = unsafe extern "C" fn(voidpf, voidpf);

/// A stream's allocator: its `zalloc`, `zfree` and `opaque`, as they are at one call.
#[derive(Clone, Copy, Debug)]
pub struct ZAlloc {
    zalloc: Option<AllocFn>,
    zfree: Option<FreeFn>,
    opaque: voidpf,
}

impl ZAlloc {
    /// The allocator of `strm` as it is now.
    pub fn of(strm: &z_stream) -> ZAlloc {
        ZAlloc {
            zalloc: strm.zalloc,
            zfree: strm.zfree,
            opaque: strm.opaque,
        }
    }

    /// Whether both functions are set (zlib's state check).
    pub fn is_set(&self) -> bool {
        self.zalloc.is_some() && self.zfree.is_some()
    }

    /// `zalloc(opaque, items, size)`: NULL if it refuses or isn't set.
    pub fn raw(&self, items: uInt, size: uInt) -> *mut c_void {
        match self.zalloc {
            // SAFETY: calling the caller's allocator as zlib.h specifies it (any items and size; it may
            // return NULL).
            Some(zalloc) => unsafe { zalloc(self.opaque, items, size) },
            None => core::ptr::null_mut(),
        }
    }

    /// `zfree(opaque, p)`; nothing if `zfree` isn't set (a stream that allocated has it, unless its
    /// caller cleared it, as zlib would then crash).
    ///
    /// # Safety
    /// `p` came from this stream's `zalloc` and is not used or freed again.
    pub unsafe fn free_raw(&self, p: *mut c_void) {
        if let Some(zfree) = self.zfree {
            // SAFETY: the caller's contract; zfree accepts what zalloc returned (zlib.h).
            unsafe { zfree(self.opaque, p) }
        }
    }

    /// At least `items * size` bytes aligned for `T`: zlib's `zalloc(items, size)`, or, if that block
    /// is misaligned, a second request with room to align within it (the sizes asked for are not part
    /// of the interface). The aligned pointer and the block to free; `None` if `zalloc` refuses.
    pub fn aligned<T>(&self, items: uInt, size: uInt) -> Option<(NonNull<T>, NonNull<c_void>)> {
        // A block refused for its alignment goes straight back.
        let give_back = |base: NonNull<c_void>| {
            // SAFETY: just returned by zalloc, not handed out.
            unsafe { self.free_raw(base.as_ptr()) }
        };
        let base = NonNull::new(self.raw(items, size))?;
        if base.cast::<T>().as_ptr().is_aligned() {
            return Some((base.cast(), base));
        }
        give_back(base);
        let bytes = (items as usize)
            .checked_mul(size as usize)?
            .checked_add(align_of::<T>() - 1)?;
        let base = NonNull::new(self.raw(1, uInt::try_from(bytes).ok()?))?;
        let skip = base.as_ptr().cast::<u8>().align_offset(align_of::<T>());
        // The block holds `items * size` bytes from `skip` (< the alignment it was enlarged by).
        match NonNull::new(base.as_ptr().cast::<u8>().wrapping_add(skip).cast::<T>()) {
            Some(ptr) if skip < align_of::<T>() => Some((ptr, base)),
            _ => {
                give_back(base);
                None
            }
        }
    }

    /// Room for `n` items of `T` from `zalloc(items, size)` (`n * size_of::<T>() == items * size`), if
    /// it gives it. Nothing is written: the items come into use with `ensure`.
    fn buffer<T: Copy>(&self, items: usize, size: usize) -> Option<ZBuf<T>> {
        let n = items.checked_mul(size)? / size_of::<T>();
        let (ptr, base) =
            self.aligned::<T>(uInt::try_from(items).ok()?, uInt::try_from(size).ok()?)?;
        Some(ZBuf {
            ptr,
            base,
            cap: n,
            len: 0,
            alloc: *self,
        })
    }
}

impl Alloc for ZAlloc {
    type Bytes = ZBuf<u8>;
    type Words = ZBuf<u16>;

    fn bytes(&mut self, items: usize, size: usize) -> Option<ZBuf<u8>> {
        self.buffer(items, size)
    }

    fn words(&mut self, n: usize) -> Option<ZBuf<u16>> {
        self.buffer(n, 2)
    }

    fn renew_bytes(&self, buf: &mut ZBuf<u8>) {
        buf.alloc = *self;
    }

    fn renew_words(&self, buf: &mut ZBuf<u16>) {
        buf.alloc = *self;
    }
}

/// A block from a stream's `zalloc`, freed with the stream's `zfree` when dropped: as it was at the last
/// call ([`Alloc::renew_bytes`]), as zlib frees with the stream's functions at the time. Its first `len`
/// items are initialized (zeroed by `ensure`, or written since); the rest are memory zalloc gave, never
/// read.
#[derive(Debug)]
pub struct ZBuf<T> {
    /// The items, aligned, within the block.
    ptr: NonNull<T>,
    /// The block zalloc returned.
    base: NonNull<c_void>,
    /// Items the block holds.
    cap: usize,
    /// Items initialized, from the start.
    len: usize,
    alloc: ZAlloc,
}

impl<T> Deref for ZBuf<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        // SAFETY: the first `len` items at `ptr` are initialized (`ensure`), within the block of `cap`
        // items this ZBuf owns (ZAlloc::buffer).
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl<T> DerefMut for ZBuf<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: as in deref, and `&mut self` makes the access exclusive.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl<T: Copy> Buffer<T> for ZBuf<T> {
    fn capacity(&self) -> usize {
        self.cap
    }

    fn ensure(&mut self, n: usize) {
        assert!(n <= self.cap, "past the buffer");
        if n > self.len {
            // SAFETY: items `len..n` are within the block (n <= cap) and owned by this ZBuf; zeroing
            // them makes each a valid T (T is u8 or u16 here), so the first `n` are initialized.
            unsafe { core::ptr::write_bytes(self.ptr.as_ptr().add(self.len), 0, n - self.len) };
            self.len = n;
        }
    }
}

impl<T> Drop for ZBuf<T> {
    fn drop(&mut self) {
        // SAFETY: the block came from this stream's zalloc (the same functions, or the stream's at a later
        // call: `renew_bytes`) and is freed once.
        unsafe { self.alloc.free_raw(self.base.as_ptr()) }
    }
}

/// The stream fields a call may update, as the core sees them.
pub fn fields(s: &z_stream) -> Fields {
    Fields {
        total_in: s.total_in,
        total_out: s.total_out,
        adler: s.adler,
        data_type: s.data_type,
        msg: Msg::Keep,
    }
}

/// Write back what the core changed.
pub fn store(s: &mut z_stream, f: &Fields) {
    s.total_in = f.total_in;
    s.total_out = f.total_out;
    s.adler = f.adler;
    s.data_type = f.data_type;
    match f.msg {
        Msg::Keep => {}
        Msg::Clear => s.msg = core::ptr::null_mut(),
        Msg::Set(m) => s.msg = m.as_ptr().cast_mut().cast::<c_char>(),
    }
}
