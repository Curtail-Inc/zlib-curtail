//! The pending output: compressed bytes not yet given to the caller, the bit buffer in front of them,
//! and the block's symbols, all in one buffer as zlib keeps them.
//!
//! zlib's layout shows through its interface, so it is kept: the buffer is `4 * lit_bufsize` bytes;
//! symbols (three bytes each) are kept from `lit_bufsize` on, and `deflatePrime` refuses bits once the
//! drained output reaches them; new bytes go at `buf[len]` while the caller is given `buf[out..]`
//! (the two meet again once all is drained); and the bit buffer holds up to 16 bits, as zlib's does,
//! so the pending count and the leftover bits are zlib's at every point a caller can see them.

use crate::alloc::{Alloc, Buffer};
use crate::stream::{Fields, Io};

/// Pending output and the block's symbols.
#[derive(Debug)]
pub struct Pending<B> {
    buf: B,
    /// Where the symbols start (zlib's `lit_bufsize`).
    sym_base: usize,
    /// Next byte to give the caller (zlib's `pending_out`, as an offset).
    out: usize,
    /// Bytes pending (zlib's `pending`); new bytes go at `buf[len]`.
    len: usize,
    /// Bits not yet in whole bytes, low bit first, and how many.
    bits: u32,
    count: u32,
    /// Bytes of symbols in the current block (three per symbol).
    sym_next: usize,
}

impl<B: Buffer<u8>> Pending<B> {
    /// Have the buffer freed as `alloc` frees ([`Alloc::renew_bytes`]).
    pub fn renew<A: Alloc<Bytes = B>>(&mut self, alloc: &A) {
        alloc.renew_bytes(&mut self.buf);
    }

    /// Over a buffer of `4 * lit_bufsize` bytes.
    /// The buffer comes into memory with [`Pending::ready`].
    pub fn new(buf: B, lit_bufsize: usize) -> Self {
        debug_assert_eq!(buf.capacity(), 4 * lit_bufsize);
        Pending {
            buf,
            sym_base: lit_bufsize,
            out: 0,
            len: 0,
            bits: 0,
            count: 0,
            sym_next: 0,
        }
    }

    /// What the buffer holds (for a copy).
    pub fn buffer(&self) -> &[u8] {
        &self.buf
    }

    /// Bring the whole buffer into memory, before the first call that can write to it. (Writing is the
    /// hot path of compression; doing this once keeps a check out of every write.)
    #[inline]
    pub fn ready(&mut self) {
        if self.buf.len() < self.buf.capacity() {
            self.buf.full();
        }
    }

    /// The same state over another buffer holding a copy of this one's.
    pub fn with_buffer(&self, buf: B) -> Self {
        Pending { buf, ..*self }
    }

    /// zlib's `pending_buf_size`.
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// Bytes pending.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bits in the bit buffer.
    pub fn bit_count(&self) -> u32 {
        self.count
    }

    /// Forget all pending output and bits (deflateResetKeep and _tr_init).
    pub fn reset(&mut self) {
        self.out = 0;
        self.len = 0;
        self.bits = 0;
        self.count = 0;
    }

    /// Whether `deflatePrime` has room: zlib's test, that the bytes it may add stay clear of the
    /// symbols.
    pub fn prime_room(&self) -> bool {
        self.sym_base >= self.out + 2
    }

    /// Whether `n` more bits fit: zlib writes their bytes at `buf[len]` and later gives the caller
    /// `buf[out..out + len]`, both of which must stay in the buffer (zlib doesn't check this). While
    /// the block holds symbols, the bytes must also stay clear of them, which start at `sym_base`
    /// (zlib doesn't check this either, and the symbols are overwritten).
    pub fn bits_fit(&self, n: u32) -> bool {
        let end = self.len + ((self.count + n) / 8) as usize;
        self.out + end <= self.buf.capacity() && (self.sym_next == 0 || end <= self.sym_base)
    }

    pub fn put(&mut self, b: u8) {
        self.buf[self.len] = b;
        self.len += 1;
    }

    pub fn put_slice(&mut self, data: &[u8]) {
        self.buf[self.len..self.len + data.len()].copy_from_slice(data);
        self.len += data.len();
    }

    /// Two bytes, high first (the zlib header and trailer).
    pub fn put_msb(&mut self, v: u16) {
        self.put_slice(&v.to_be_bytes());
    }

    fn put_lsb(&mut self, v: u16) {
        self.put_slice(&v.to_le_bytes());
    }

    /// The bytes written from `from` on (for the gzip header CRC).
    pub fn written_since(&self, from: usize) -> &[u8] {
        &self.buf[from..self.len]
    }

    /// Overwrite four bytes just written (a stored block header's lengths).
    pub fn patch_stored_len(&mut self, len: u16) {
        let at = self.len - 4;
        self.buf[at..at + 2].copy_from_slice(&len.to_le_bytes());
        self.buf[at + 2..at + 4].copy_from_slice(&(!len).to_le_bytes());
    }

    /// Send the low `n` bits of `v` (n <= 16).
    pub fn send(&mut self, v: u32, n: u32) {
        debug_assert!(n <= 16 && (n == 16 || v >> n == 0));
        self.bits |= v << self.count;
        self.count += n;
        if self.count >= 16 {
            self.put_lsb(self.bits as u16);
            self.bits >>= 16;
            self.count -= 16;
        }
    }

    /// Move whole bytes of the bit buffer to the pending bytes, keeping at most 7 bits.
    pub fn flush_bits(&mut self) {
        if self.count >= 8 {
            self.put(self.bits as u8);
            self.bits >>= 8;
            self.count -= 8;
        }
    }

    /// Flush the bit buffer to a byte boundary.
    pub fn align(&mut self) {
        if self.count > 8 {
            self.put_lsb(self.bits as u16);
        } else if self.count > 0 {
            self.put(self.bits as u8);
        }
        self.bits = 0;
        self.count = 0;
    }

    /// Give the caller as much pending output as fits (zlib's `flush_pending`).
    pub fn drain(&mut self, io: &mut Io, f: &mut Fields) {
        self.flush_bits();
        let n = self.len.min(io.avail_out());
        if n == 0 {
            return;
        }
        io.output[io.produced..io.produced + n].copy_from_slice(&self.buf[self.out..self.out + n]);
        io.produced += n;
        f.total_out += n as u64;
        self.out += n;
        self.len -= n;
        if self.len == 0 {
            self.out = 0;
        }
    }

    // Symbols.

    /// The number of symbols the block holds when full (zlib's `sym_end`, in symbols).
    pub fn symbol_limit(&self) -> usize {
        self.sym_base - 1
    }

    pub fn symbols(&self) -> usize {
        self.sym_next / 3
    }

    pub fn clear_symbols(&mut self) {
        self.sym_next = 0;
    }

    /// Add a symbol: a literal (`dist` 0) or a match (`dist`, `len - 3`). True when the block is full.
    pub fn tally(&mut self, dist: u16, lc: u8) -> bool {
        let at = self.sym_base + self.sym_next;
        self.buf[at..at + 2].copy_from_slice(&dist.to_le_bytes());
        self.buf[at + 2] = lc;
        self.sym_next += 3;
        self.sym_next == 3 * self.symbol_limit()
    }

    /// Symbol `i` of the block: (dist, lc).
    pub fn symbol(&self, i: usize) -> (u16, u8) {
        let at = self.sym_base + 3 * i;
        (
            u16::from_le_bytes([self.buf[at], self.buf[at + 1]]),
            self.buf[at + 2],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_land_low_first_in_16_bit_units() {
        let mut p = Pending::new(crate::alloc::Lazy::try_new(16).unwrap(), 4);
        p.ready();
        p.send(0b101, 3);
        assert_eq!((p.len(), p.bit_count()), (0, 3));
        p.send(0x1fff, 13);
        assert_eq!((p.len(), p.bit_count()), (2, 0));
        p.send(1, 1);
        p.align();
        assert_eq!(p.written_since(0), &[0xfd, 0xff, 0x01]);
        // Symbols live at lit_bufsize; the third fills a block of lit_bufsize - 1.
        assert!(!p.tally(0, b'a'));
        assert!(!p.tally(3, 5));
        assert!(p.tally(0, b'b'));
        assert_eq!(p.symbol(1), (3, 5));
    }
}
