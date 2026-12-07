//! A stream's state behind `strm->state`.
//!
//! Each state is one block from the stream's `zalloc`, of the size C zlib's own state takes (so a
//! caller's allocator sees zlib's requests; a misaligned block is asked for again with room to align).
//! The block starts with the stream it belongs to and a tag at offset 8; zlib tells its state kinds
//! apart by the field there, and so does [`Open::get`], which is zlib's `inflateStateCheck` /
//! `deflateStateCheck`. Each call gives the state the stream's allocator as it is then ([`Kind::renew`]),
//! as zlib allocates and frees with the stream's functions at the time. Every access to a state block
//! goes through here.

use crate::args::{Strm, bytes, bytes_mut};
use crate::ffi::{uInt, voidpf, z_stream, z_streamp};
use crate::zalloc::{ZAlloc, fields, store};
use core::ffi::c_int;
use core::marker::PhantomData;
use core::ptr::NonNull;
use zcore::stream::{Fields, Io};

/// What every state block starts with.
#[repr(C)]
struct Head {
    owner: z_streamp,
    tag: u32,
    /// The block zalloc returned (the head is at or just after it).
    base: voidpf,
}

#[repr(C)]
struct Block<S> {
    head: Head,
    state: S,
}

/// A kind of stream state.
pub trait Kind: Sized {
    /// Marks a block as this kind.
    const TAG: u32;
    /// `sizeof` C zlib's state for this kind on LP64; the block is allocated at this size.
    const C_SIZE: uInt;
    /// zlib's state check (`zalloc` and `zfree` set, and the state belongs to this stream), or
    /// inflateBack's (a non-NULL state).
    const STRICT: bool = true;

    /// Take the stream's allocator as it is at this call: what the state allocates and frees from now
    /// on goes through it.
    fn renew(&mut self, _alloc: ZAlloc) {}

    /// The state of `strm`, if it is a stream of this kind.
    fn of(strm: &mut Strm) -> Option<&mut Self> {
        Open::<Self>::get(strm).map(Open::into_state)
    }

    /// Run `op` on the state and the fields the core updates, then write the fields back;
    /// `Z_STREAM_ERROR` if `strm` isn't a stream of this kind.
    fn with(mut strm: Strm, op: impl FnOnce(&mut Self, &mut Fields) -> c_int) -> c_int {
        match Open::<Self>::get(&mut strm) {
            Some(mut o) => o.with_fields(|st, _, f| op(st, f)),
            None => crate::zutil::Z_STREAM_ERROR,
        }
    }
}

/// A checked stream and its state of kind `S`, for one call.
pub struct Open<'a, S> {
    z: &'a mut z_stream,
    block: NonNull<Block<S>>,
}

impl<'a, S: Kind> Open<'a, S> {
    /// The stream and its state, if `strm` is a stream of kind `S` (zlib's state check).
    pub fn get(strm: &'a mut Strm) -> Option<Self> {
        let me = strm.ptr();
        let z = strm.get()?;
        let alloc = ZAlloc::of(z);
        if S::STRICT && !alloc.is_set() {
            return None;
        }
        let block = NonNull::new(z.state.cast::<Block<S>>())?;
        // SAFETY: a non-NULL `state` was set by this library (the `Strm` invariant), and every block it
        // sets starts with a `Head`. Only the head is read.
        let head = unsafe { &*block.as_ptr().cast::<Head>() };
        if head.tag != S::TAG || (S::STRICT && head.owner != me) {
            return None;
        }
        let mut open = Open { z, block };
        open.state().renew(alloc);
        Some(open)
    }

    /// The stream and its state, apart.
    pub fn parts(&mut self) -> (&mut z_stream, &mut S) {
        // SAFETY: the tag says the block is a `Block<S>`, written by `Slot::fill` and not yet removed
        // (`remove` consumes the `Open`). It is a separate allocation from the stream, and `&mut self`
        // makes the access exclusive.
        let st = unsafe { &mut (*self.block.as_ptr()).state };
        (self.z, st)
    }

    /// The state alone, for the rest of the call.
    pub fn into_state(self) -> &'a mut S {
        // SAFETY: as in `parts`; the `Open` is consumed, so this is the only reference to the state.
        unsafe { &mut (*self.block.as_ptr()).state }
    }

    pub fn state(&mut self) -> &mut S {
        self.parts().1
    }

    pub fn stream(&mut self) -> &mut z_stream {
        self.z
    }

    /// The stream's allocator as it is now.
    pub fn alloc(&self) -> ZAlloc {
        ZAlloc::of(self.z)
    }

    /// Run `op` on the state, the stream and the fields the core updates, then write the fields back.
    pub fn with_fields(
        &mut self,
        op: impl FnOnce(&mut S, &mut z_stream, &mut Fields) -> c_int,
    ) -> c_int {
        let (z, st) = self.parts();
        let mut f = fields(z);
        let ret = op(st, z, &mut f);
        store(z, &f);
        ret
    }

    /// Run `op` with the state, the stream's buffers as slices and the fields the core updates; then
    /// advance `next_*`/`avail_*` past what it used and write the fields back.
    ///
    /// With `check` (deflate, inflate), the buffers are zlib's to refuse first: `None`, and nothing done,
    /// for a NULL `next_out` or input at a NULL `next_in`. Without it (inflateSync), only the input is
    /// used.
    pub fn with_io<R>(
        &mut self,
        check: bool,
        op: impl FnOnce(&mut S, &mut Io, &mut Fields) -> R,
    ) -> Option<R> {
        let (z, st) = self.parts();
        if check && (z.next_out.is_null() || (z.avail_in != 0 && z.next_in.is_null())) {
            return None;
        }
        let out_len = if check { z.avail_out as usize } else { 0 };
        // SAFETY: the stream came from a `Strm`, whose invariant is zlib.h's rule for these fields:
        // `next_in` holds `avail_in` readable bytes and `next_out` `avail_out` writable ones, apart from
        // each other and from the state, during the call. The slices live only for `op`.
        let (input, output) = unsafe {
            (
                bytes(z.next_in, z.avail_in as usize),
                bytes_mut(z.next_out, out_len),
            )
        };
        let mut io = Io::new(input, output);
        let mut f = fields(z);
        let r = op(st, &mut io, &mut f);
        let (used, made) = (io.consumed, io.produced);
        z.next_in = z.next_in.wrapping_add(used);
        z.avail_in -= used as uInt;
        if check {
            z.next_out = z.next_out.wrapping_add(made);
            z.avail_out -= made as uInt;
        }
        store(z, &f);
        Some(r)
    }

    /// Drop the state (its buffers go back to the stream's `zfree`), free its block, and clear `state`.
    pub fn remove(self) {
        let block = self.block.as_ptr();
        // SAFETY: a `Block<S>` (as in `parts`): its head is read, then it is dropped once (the `Open` is
        // consumed and `state` is cleared below). Dropping frees what the state owns, with the stream's
        // allocator (`get` renewed it).
        let base = unsafe {
            let base = (*block).head.base;
            core::ptr::drop_in_place(block);
            base
        };
        // SAFETY: the block came from this stream's `zalloc` (`Slot::new`); its contents were dropped
        // above and nothing refers to it once `state` is cleared.
        unsafe { ZAlloc::of(self.z).free_raw(base) };
        self.z.state = core::ptr::null_mut();
    }
}

/// A block for a state of kind `S`, allocated but not yet filled; freed if dropped unfilled.
pub struct Slot<S: Kind> {
    block: NonNull<Block<S>>,
    /// The block zalloc returned.
    base: NonNull<core::ffi::c_void>,
    alloc: ZAlloc,
    kind: PhantomData<S>,
}

impl<S: Kind> Slot<S> {
    /// A block from `alloc`, of C's state size; `None` if `zalloc` refuses.
    pub fn new(alloc: ZAlloc) -> Option<Self> {
        const { assert!(size_of::<Block<S>>() <= S::C_SIZE as usize) };
        let (block, base) = alloc.aligned::<Block<S>>(1, S::C_SIZE)?;
        Some(Slot {
            block,
            base,
            alloc,
            kind: PhantomData,
        })
    }

    /// Put `state` in the block for the stream `owner`, and return the pointer to store in `state`.
    pub fn fill(self, owner: z_streamp, state: S) -> *mut crate::ffi::internal_state {
        let (block, base) = (self.block.as_ptr(), self.base.as_ptr());
        core::mem::forget(self);
        // SAFETY: the block holds C_SIZE >= size_of::<Block<S>>() bytes from `block`, aligned
        // (`ZAlloc::aligned`), and holds nothing yet; forgetting the slot hands its ownership to the stream.
        unsafe {
            block.write(Block {
                head: Head {
                    owner,
                    tag: S::TAG,
                    base,
                },
                state,
            })
        };
        block.cast()
    }
}

impl<S: Kind> Drop for Slot<S> {
    fn drop(&mut self) {
        // SAFETY: the block came from `alloc` and holds no state (unfilled).
        unsafe { self.alloc.free_raw(self.base.as_ptr()) };
    }
}

/// Free the block in `state` without dropping what it holds, and clear `state`: inflateBackEnd's
/// `ZFREE(strm, strm->state)` given a state of another kind, whose own allocations leak, as in zlib. The
/// stream's `zfree` must be set (inflateBackEnd checks it).
pub fn free_foreign(z: &mut z_stream) {
    let block = z.state.cast::<Head>();
    if !block.is_null() {
        // SAFETY: a non-NULL `state` is a block this library allocated with the stream's `zalloc` (the
        // `Strm` invariant), starting with a `Head`; nothing refers to it once `state` is cleared.
        unsafe { ZAlloc::of(z).free_raw((*block).base) };
    }
    z.state = core::ptr::null_mut();
}

/// Whether `z` is a stream with `zfree` and a state (inflateBackEnd's check; zlib doesn't need `zalloc`
/// to free).
pub fn has_state(z: &z_stream) -> bool {
    z.zfree.is_some() && !z.state.is_null()
}

/// Set the default allocator where the stream has none, as every *Init* does, and return it.
pub fn default_alloc(z: &mut z_stream) -> ZAlloc {
    if z.zalloc.is_none() {
        z.zalloc = Some(crate::zutil::zcalloc);
        z.opaque = core::ptr::null_mut();
    }
    if z.zfree.is_none() {
        z.zfree = Some(crate::zutil::zcfree);
    }
    ZAlloc::of(z)
}

/// Set a stream's `state` to NULL, as a failed inflateCopy or deflateCopy leaves `dest` (zlib 1.4).
pub fn clear_state(mut strm: Strm) {
    if let Some(z) = strm.get() {
        z.state = core::ptr::null_mut();
    }
}
