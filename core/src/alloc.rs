//! Where the core's large buffers come from.
//!
//! A zlib caller may pass its own allocator, and may make it fail (zlib's own tests do, to reach the
//! Z_MEM_ERROR paths). So the core asks for windows, hash chains and output buffers through
//! [`Alloc`] rather than the global allocator, and turns a refusal into a memory error. The
//! boundary implements it with the stream's `zalloc`/`zfree`; [`Heap`] is the global allocator, for
//! tests and for callers without one.

use core::ops::DerefMut;
use std::ffi::CString;

/// A copy of `bytes`, or `None` if memory is short (where `to_vec` would abort the process).
pub fn try_copy(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(bytes.len()).ok()?;
    v.extend_from_slice(bytes);
    Some(v)
}

/// `parts` joined as a C string, each cut at its first NUL; `None` if memory is short.
pub fn try_cstring(parts: &[&[u8]]) -> Option<CString> {
    fn cut(p: &[u8]) -> &[u8] {
        p.iter().position(|&b| b == 0).map_or(p, |n| &p[..n])
    }
    let len = parts.iter().map(|p| cut(p).len()).sum::<usize>() + 1;
    let mut v = Vec::new();
    // Exactly the room needed, so that making the CString doesn't reallocate.
    v.try_reserve_exact(len).ok()?;
    for p in parts {
        v.extend_from_slice(cut(p));
    }
    v.push(0);
    CString::from_vec_with_nul(v).ok()
}

/// A buffer of `capacity()` elements that are zero until written. Only a prefix of them may be in
/// memory yet: the slice it dereferences to. [`Buffer::ensure`] extends that prefix with zeros, so an
/// element brought in reads as zero, exactly as if the whole buffer had been zeroed up front; an index
/// past the prefix is out of bounds (a panic, never a read of memory not yet written).
///
/// A buffer that is only ever filled from the start (a window, a queue of output bytes) is cheaper this
/// way: its memory is written once, by the data, instead of first with zeros.
pub trait Buffer<T>: DerefMut<Target = [T]> {
    /// The size the buffer was allocated with.
    fn capacity(&self) -> usize;
    /// Bring the first `n` elements (`n` at most the capacity) into the slice, zeroing those that
    /// weren't in it.
    fn ensure(&mut self, n: usize);
    /// The whole buffer, zeroed where not yet written.
    fn full(&mut self) -> &mut [T] {
        let n = self.capacity();
        self.ensure(n);
        self
    }
}

/// A slice is all in memory (the eagerly zeroed buffers that tests compare with).
#[cfg(test)]
impl<T> Buffer<T> for Box<[T]> {
    fn capacity(&self) -> usize {
        self.len()
    }
    fn ensure(&mut self, n: usize) {
        assert!(n <= self.len(), "past the buffer");
    }
}

/// A source of buffers. Buffers are freed when dropped.
pub trait Alloc {
    type Bytes: Buffer<u8>;
    type Words: Buffer<u16>;

    /// Make `buf` be freed as this allocator frees, when it is dropped. zlib frees with the functions the
    /// stream has at the time, which its caller may have changed since the buffer was taken; a state given
    /// a new allocator passes it to every buffer it holds. Nothing to do for most allocators.
    fn renew_bytes(&self, _buf: &mut Self::Bytes) {}
    /// As [`Alloc::renew_bytes`], for a buffer of words.
    fn renew_words(&self, _buf: &mut Self::Words) {}

    /// A buffer of `items * size` bytes, or `None` if the allocator refuses. zlib asks its allocator for
    /// `items` of `size` bytes, and a caller's allocator sees the two numbers, so the core passes them
    /// as zlib does.
    fn bytes(&mut self, items: usize, size: usize) -> Option<Self::Bytes>;
    /// A buffer of `n` 16-bit words, or `None` if the allocator refuses.
    fn words(&mut self, n: usize) -> Option<Self::Words>;
}

/// A buffer from the global allocator: its memory is reserved at once and zeroed as it is brought in.
#[derive(Clone, Debug)]
pub struct Lazy<T> {
    v: Vec<T>,
    capacity: usize,
}

impl<T: Copy + Default> Lazy<T> {
    /// `capacity` elements, none in memory yet; `None` if the memory can't be reserved.
    pub fn try_new(capacity: usize) -> Option<Self> {
        let mut v = Vec::new();
        v.try_reserve_exact(capacity).ok()?;
        Some(Lazy { v, capacity })
    }
}

impl<T> core::ops::Deref for Lazy<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.v
    }
}

impl<T> DerefMut for Lazy<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.v
    }
}

impl<T: Copy + Default> Buffer<T> for Lazy<T> {
    fn capacity(&self) -> usize {
        self.capacity
    }
    fn ensure(&mut self, n: usize) {
        assert!(n <= self.capacity, "past the buffer");
        if n > self.v.len() {
            self.v.resize(n, T::default());
        }
    }
}

/// The global allocator. It refuses when the memory can't be reserved, as `malloc` returns NULL.
#[derive(Clone, Copy, Debug, Default)]
pub struct Heap;

impl Alloc for Heap {
    type Bytes = Lazy<u8>;
    type Words = Lazy<u16>;

    fn bytes(&mut self, items: usize, size: usize) -> Option<Lazy<u8>> {
        Lazy::try_new(items.checked_mul(size)?)
    }

    fn words(&mut self, n: usize) -> Option<Lazy<u16>> {
        Lazy::try_new(n)
    }
}

/// An allocator that refuses after a number of allocations: for tests of the out-of-memory paths.
#[derive(Clone, Copy, Debug)]
pub struct Limited {
    pub left: usize,
}

impl Alloc for Limited {
    type Bytes = Lazy<u8>;
    type Words = Lazy<u16>;

    fn bytes(&mut self, items: usize, size: usize) -> Option<Lazy<u8>> {
        self.left = self.left.checked_sub(1)?;
        Heap.bytes(items, size)
    }

    fn words(&mut self, n: usize) -> Option<Lazy<u16>> {
        self.left = self.left.checked_sub(1)?;
        Heap.words(n)
    }
}
