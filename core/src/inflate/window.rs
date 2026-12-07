//! The sliding window: the last `size` bytes of output, kept between calls so that matches can reach
//! back into earlier calls' output.
//!
//! It is allocated only when first needed, as zlib does: a stream inflated in one call with Z_FINISH
//! never allocates one, and the caller's allocator sees exactly the allocations zlib makes.

use crate::alloc::{Alloc, Buffer};

/// A circular buffer of recent output.
#[derive(Debug)]
pub struct Window<B> {
    buf: Option<B>,
    /// Its size, once in use (0 until then, and after a reset).
    pub size: usize,
    /// Bytes of history it holds.
    pub have: usize,
    /// Where the next byte goes.
    pub next: usize,
}

/// A view of a window's history for reading, with no buffer type attached.
#[derive(Clone, Copy)]
pub struct Ring<'a> {
    /// The window's bytes (its size), empty until it is in use.
    buf: &'a [u8],
    /// Bytes of history it holds.
    pub have: usize,
    /// Where the next byte goes.
    next: usize,
}

impl Ring<'_> {
    /// Fill `dst` with history starting `back` bytes before its end (`dst.len() <= back <= have`).
    #[inline]
    pub fn copy_back(&self, back: usize, dst: &mut [u8]) {
        let size = self.buf.len();
        // next < size and back <= have <= size, so one subtraction brings it into range.
        let start = self.next + size - back;
        let start = if start >= size { start - size } else { start };
        let n = dst.len();
        if start + n <= size {
            // The usual case: one piece, not across the end of the ring.
            super::decode::copy_short(dst, &self.buf[start..start + n]);
            return;
        }
        let (a, b) = dst.split_at_mut(size - start);
        a.copy_from_slice(&self.buf[start..]);
        b.copy_from_slice(&self.buf[..b.len()]);
    }
}

/// Reading the history needs only the bytes in memory.
impl<B: core::ops::DerefMut<Target = [u8]>> Window<B> {
    /// The history, for reading.
    #[inline]
    pub fn ring(&self) -> Ring<'_> {
        let buf = self.buf.as_deref().map_or(&[][..], |b| &b[..self.size]);
        Ring {
            buf,
            have: self.have,
            next: self.next,
        }
    }

    /// The history, oldest byte first, into `dst` (`have` bytes).
    pub fn history(&self, dst: &mut [u8]) {
        if self.have > 0 {
            self.ring().copy_back(self.have, &mut dst[..self.have]);
        }
    }
}

impl<B: Buffer<u8>> Window<B> {
    pub const fn new() -> Self {
        Window {
            buf: None,
            size: 0,
            have: 0,
            next: 0,
        }
    }

    /// Forget the history (the buffer is kept).
    pub fn reset(&mut self) {
        self.size = 0;
        self.have = 0;
        self.next = 0;
    }

    /// Have the buffer freed as `alloc` frees ([`Alloc::renew_bytes`]).
    pub fn renew<A: Alloc<Bytes = B>>(&mut self, alloc: &A) {
        if let Some(b) = &mut self.buf {
            alloc.renew_bytes(b);
        }
    }

    /// Free the buffer.
    pub fn free(&mut self) {
        self.buf = None;
    }

    pub fn is_allocated(&self) -> bool {
        self.buf.is_some()
    }

    /// Append `recent` (the newest output) to the history, allocating a buffer of `1 << wbits` bytes
    /// first if there is none. `None` if the allocator refuses.
    pub fn update<A: Alloc<Bytes = B>>(
        &mut self,
        alloc: &mut A,
        wbits: u32,
        recent: &[u8],
    ) -> Option<()> {
        let want = 1usize << wbits;
        if self
            .buf
            .as_ref()
            .is_none_or(|b| b.len() < want && self.size == 0)
        {
            self.buf = None;
            let mut b = alloc.bytes(want, 1)?;
            b.ensure(want);
            self.buf = Some(b);
        }
        if self.size == 0 {
            self.size = want;
            self.next = 0;
            self.have = 0;
        }
        let size = self.size;
        let buf = &mut self.buf.as_mut().expect("allocated above")[..size];
        let n = recent.len();
        if n >= size {
            buf.copy_from_slice(&recent[n - size..]);
            self.next = 0;
            self.have = size;
        } else {
            let first = (size - self.next).min(n);
            // Usually a call's few bytes: copied inline rather than as a library call (copy_short).
            super::decode::copy_short(&mut buf[self.next..self.next + first], &recent[..first]);
            let rest = n - first;
            if rest > 0 {
                super::decode::copy_short(&mut buf[..rest], &recent[first..]);
                self.next = rest;
                self.have = size;
            } else {
                self.next += first;
                if self.next == size {
                    self.next = 0;
                }
                self.have = (self.have + first).min(size);
            }
        }
        Some(())
    }

    /// A copy with its own buffer from `alloc`, if it has one. `None` if the allocator refuses.
    pub fn try_clone<A: Alloc<Bytes = B>>(&self, alloc: &mut A) -> Option<Self> {
        let buf = match &self.buf {
            Some(b) => {
                let mut copy = alloc.bytes(b.len(), 1)?;
                copy.full().copy_from_slice(b);
                Some(copy)
            }
            None => None,
        };
        Some(Window {
            buf,
            size: self.size,
            have: self.have,
            next: self.next,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::Heap;

    fn contents(w: &Window<crate::alloc::Lazy<u8>>) -> Vec<u8> {
        let mut v = vec![0; w.have];
        w.history(&mut v);
        v
    }

    #[test]
    fn keeps_the_last_size_bytes() {
        let mut w = Window::new();
        let mut a = Heap;
        w.update(&mut a, 3, b"abc").unwrap();
        assert_eq!(contents(&w), b"abc");
        w.update(&mut a, 3, b"defgh").unwrap();
        assert_eq!(contents(&w), b"abcdefgh");
        assert_eq!(w.next, 0);
        w.update(&mut a, 3, b"ij").unwrap();
        assert_eq!(contents(&w), b"cdefghij");
        w.update(&mut a, 3, b"0123456789").unwrap();
        assert_eq!(contents(&w), b"23456789");
        let mut d = [0; 3];
        w.ring().copy_back(3, &mut d);
        assert_eq!(&d, b"789");
    }

    #[test]
    fn copy_back_wraps() {
        let mut w = Window::new();
        let mut a = Heap;
        w.update(&mut a, 2, b"abcdef").unwrap();
        w.update(&mut a, 2, b"gh").unwrap(); // history "efgh", stored as "ghef" with next = 2
        let mut d = [0; 4];
        w.ring().copy_back(4, &mut d);
        assert_eq!(&d, b"efgh");
    }
}
