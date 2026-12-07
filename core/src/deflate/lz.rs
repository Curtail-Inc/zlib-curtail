//! The sliding window and its hash chains: where deflate keeps the input it has seen, and how it finds
//! earlier occurrences of the bytes ahead.
//!
//! Which match is taken decides the output, so zlib's search is kept exactly: its hash, its chain
//! order and limits, which bytes it compares (it skips the third, which the hash fixes), and that it
//! compares past the end of the input before cutting the length back. The last point makes the
//! window's bytes beyond the data matter. zlib zeroes those once, before they are first read; this
//! window reads as zero until written, and is moved and filled exactly as zlib's, so it holds the same
//! bytes. It is brought into memory as zlib does it: the data, and `MAX_MATCH` zeros beyond it.

use crate::adler32::adler32;
use crate::alloc::{Alloc, Buffer};
use crate::crc32::crc32;
use crate::stream::{Fields, Io};

pub const MIN_MATCH: usize = 3;
pub const MAX_MATCH: usize = 258;
/// The lookahead kept, where possible: a longest match and the next string to insert.
pub const MIN_LOOKAHEAD: usize = MAX_MATCH + MIN_MATCH + 1;
/// Chain entries with this value end the chain (position 0 is never matched).
const NIL: u16 = 0;

/// The check value input updates as it is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sum {
    None,
    Adler,
    Crc,
}

/// Take up to `n` bytes of input, updating the check value and `total_in`.
pub fn take_input<'a>(io: &mut Io<'a>, f: &mut Fields, sum: Sum, n: usize) -> &'a [u8] {
    let input: &'a [u8] = io.input;
    let n = n.min(io.avail_in());
    let data = &input[io.consumed..io.consumed + n];
    io.consumed += n;
    f.total_in += n as u64;
    match sum {
        Sum::Adler => f.adler = adler32(f.adler, data),
        Sum::Crc => f.adler = crc32(f.adler, data),
        Sum::None => {}
    }
    data
}

/// The match search's parameters (zlib's configuration table and deflateTune). They keep zlib's
/// types: a negative `nice` or a zero `chain` act as they do there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Search {
    pub good: u32,
    pub lazy: u32,
    pub nice: i32,
    pub chain: u32,
}

/// The window, hash chains and positions. Fields are in the order zlib frees the buffers.
#[derive(Debug)]
pub struct Lz<B, W> {
    head: W,
    prev: W,
    pub window: B,
    pub w_bits: u32,
    pub w_size: usize,
    hash_bits: u32,
    hash_shift: u32,
    ins_h: usize,
    /// The next position to compress.
    pub strstart: usize,
    /// Where the current block starts; negative once the window has slid past it.
    pub block_start: isize,
    /// Bytes ahead of `strstart` in the window.
    pub lookahead: usize,
    /// Bytes before `strstart` not yet in the hash chains.
    pub insert: usize,
    pub match_start: usize,
}

impl<B: Buffer<u8>, W: Buffer<u16>> Lz<B, W> {
    /// Have the buffers freed as `alloc` frees ([`Alloc::renew_bytes`]).
    pub fn renew<A: Alloc<Bytes = B, Words = W>>(&mut self, alloc: &A) {
        alloc.renew_words(&mut self.head);
        alloc.renew_words(&mut self.prev);
        alloc.renew_bytes(&mut self.window);
    }

    /// Over a window of `2 << w_bits` bytes, `1 << w_bits` chain links and `1 << hash_bits` heads.
    /// [`Lz::reset`] clears the heads before use.
    pub fn new(window: B, prev: W, head: W, w_bits: u32, hash_bits: u32) -> Self {
        Lz {
            head,
            prev,
            window,
            w_bits,
            w_size: 1 << w_bits,
            hash_bits,
            hash_shift: hash_bits.div_ceil(MIN_MATCH as u32),
            ins_h: 0,
            strstart: 0,
            block_start: 0,
            lookahead: 0,
            insert: 0,
            match_start: 0,
        }
    }

    /// A copy into the given buffers (of this one's sizes).
    pub fn copy_into(&self, mut window: B, mut prev: W, mut head: W) -> Self {
        copy(&mut window, &self.window);
        copy(&mut prev, &self.prev);
        copy(&mut head, &self.head);
        Lz {
            head,
            prev,
            window,
            ..*self
        }
    }

    /// Write `data` into the window at `at` (no further than the data already there), and bring the
    /// `MAX_MATCH` bytes after it into memory: a match is compared that far past the data before it is
    /// cut back to the lookahead.
    pub fn put(&mut self, at: usize, data: &[u8]) {
        let end = at + data.len();
        let tail = (end + MAX_MATCH).min(self.window.capacity());
        if self.window.len() < tail {
            self.window.ensure(tail);
        }
        self.window[at..end].copy_from_slice(data);
    }

    pub fn hash_bits(&self) -> u32 {
        self.hash_bits
    }

    /// The farthest a match may reach back.
    pub fn max_dist(&self) -> usize {
        self.w_size - MIN_LOOKAHEAD
    }

    fn window_size(&self) -> usize {
        2 * self.w_size
    }

    fn mask(&self) -> usize {
        (1 << self.hash_bits) - 1
    }

    fn hash(&self, h: usize, c: u8) -> usize {
        ((h << self.hash_shift) ^ usize::from(c)) & self.mask()
    }

    /// Start the hash at `at` from its first two bytes.
    pub fn rehash(&mut self, at: usize) {
        self.ins_h = self.hash(usize::from(self.window[at]), self.window[at + 1]);
    }

    /// Put the string at `at` in the chains; the previous head of its chain.
    pub fn insert(&mut self, at: usize) -> usize {
        self.ins_h = self.hash(self.ins_h, self.window[at + MIN_MATCH - 1]);
        let head = self.head[self.ins_h];
        let i = at & (self.w_size - 1);
        match self.prev.get_mut(i) {
            Some(link) => *link = head,
            None => self.grow_prev(i, head),
        }
        self.head[self.ins_h] = at as u16;
        usize::from(head)
    }

    /// For when the lookahead is dropped: take the strings at `strstart - 2` and `strstart - 1`, which
    /// hold bytes of it, out of the chains, and have `fill` put them back with the bytes that replace
    /// them. A match found through one would be checked on every byte but the third, which is taken
    /// from the hash.
    pub fn forget_strings_over_lookahead(&mut self) {
        if self.lookahead == 0 {
            return;
        }
        let n = self.strstart.min(MIN_MATCH - 1);
        // Newest first: a string that is a chain's head is removed by making its predecessor the head.
        for back in 1..=n {
            let at = self.strstart - back;
            let w = &self.window;
            let h = self.hash(self.hash(usize::from(w[at]), w[at + 1]), w[at + 2]);
            if at != 0 && usize::from(self.head[h]) == at {
                let link = self
                    .prev
                    .get(at & (self.w_size - 1))
                    .copied()
                    .unwrap_or(NIL);
                self.head[h] = link;
            }
        }
        self.insert = self.insert.max(n);
    }

    /// Chain links come into memory as positions are inserted, a growing piece at a time.
    #[cold]
    #[inline(never)]
    fn grow_prev(&mut self, i: usize, head: u16) {
        let n = (i + 1)
            .max(2 * self.prev.len())
            .max(1024)
            .min(self.prev.capacity());
        self.prev.ensure(n);
        self.prev[i] = head;
    }

    /// Forget every string (the chains are reached only through the heads).
    pub fn clear_hash(&mut self) {
        self.head.fill(NIL);
        let n = self.head.capacity();
        self.head.ensure(n);
    }

    /// Positions move down by the window size; those that fall off end their chains.
    pub fn slide_hash(&mut self) {
        let w = self.w_size as u16;
        let slide = |p: &mut u16| *p = p.saturating_sub(w);
        self.head.iter_mut().for_each(slide);
        self.prev.iter_mut().for_each(slide);
    }

    /// Move the upper half of the window down (keeping `keep` bytes).
    pub fn slide_window(&mut self, keep: usize) {
        let w = self.w_size;
        self.window.copy_within(w..w + keep, 0);
    }

    /// Read input until `MIN_LOOKAHEAD` bytes are ahead or the input is used up, sliding the window
    /// when `strstart` nears its end, and insert the strings left to insert (zlib's `fill_window`).
    /// zlib loops until then, but one pass always gets there: after sliding, `strstart` is below
    /// `w_size + max_dist`, so reading `more` bytes leaves more than `MIN_LOOKAHEAD` ahead, unless the
    /// input runs out first.
    pub fn fill(&mut self, io: &mut Io, f: &mut Fields, sum: Sum) {
        let w = self.w_size;
        let mut more = self.window_size() - self.lookahead - self.strstart;
        if self.strstart >= w + self.max_dist() {
            self.slide_window(w - more);
            self.match_start = self.match_start.wrapping_sub(w);
            self.strstart -= w;
            self.block_start -= w as isize;
            self.insert = self.insert.min(self.strstart);
            self.slide_hash();
            more += w;
        }
        if io.avail_in() == 0 {
            return;
        }
        let at = self.strstart + self.lookahead;
        let data = take_input(io, f, sum, more);
        self.put(at, data);
        self.lookahead += data.len();
        if self.lookahead + self.insert >= MIN_MATCH {
            let mut at = self.strstart - self.insert;
            self.rehash(at);
            while self.insert > 0 {
                self.insert(at);
                at += 1;
                self.insert -= 1;
                if self.lookahead + self.insert < MIN_MATCH {
                    break;
                }
            }
        }
        debug_assert!(
            self.lookahead >= MIN_LOOKAHEAD || io.avail_in() == 0,
            "one pass of fill_window suffices"
        );
    }

    /// The longest match for the string at `strstart` along the chain from `cur`, longer than
    /// `prev_length`: its length (at most the lookahead), with `match_start` set when one is found.
    pub fn longest_match(&mut self, mut cur: usize, prev_length: usize, s: &Search) -> usize {
        let w = &self.window[..];
        let scan = self.strstart;
        let mut chain = s.chain;
        let mut best = prev_length;
        let mut nice = s.nice;
        let limit = scan.saturating_sub(self.max_dist());
        if prev_length as u32 >= s.good {
            chain >>= 2;
        }
        if nice as u32 > self.lookahead as u32 {
            nice = self.lookahead as i32;
        }
        let wmask = self.w_size - 1;
        let prev: &[u16] = &self.prev;
        // Fixed-size views of the window from one byte before a position to MAX_MATCH after it. zlib
        // compares the bytes at best_len - 1 and best_len: best_len may be 0 (prev_length after a level
        // change), which reads the byte before, and may reach MAX_MATCH when deflateTune sets nice_length
        // above it. Every candidate is past `limit` and not NIL, and before `scan`, so both are at least
        // 1; `put` keeps MAX_MATCH bytes after the lookahead, so the window holds them from `scan`.
        let view = |at: usize| -> &[u8; MAX_MATCH + 2] {
            w[at - 1..]
                .first_chunk()
                .expect("MAX_MATCH bytes after strstart")
        };
        // The bytes at `i - 1` and `i` from the view's position.
        let pair = |v: &[u8; MAX_MATCH + 2], i: usize| u16::from_le_bytes([v[i], v[i + 1]]);
        let here = view(scan);
        let start = pair(here, 1);
        let mut end = pair(here, best);
        let mut match_start = self.match_start;
        loop {
            let there = view(cur);
            // Cheap rejections first: the bytes that would lengthen the match, then the first two
            // (the third is fixed by the hash).
            if pair(there, best) == end && pair(there, 1) == start {
                let len = MIN_MATCH + common(rest(here), rest(there));
                if len > best {
                    match_start = cur;
                    best = len;
                    if len as i64 >= i64::from(nice) {
                        break;
                    }
                    end = pair(here, best);
                }
            }
            // A link not yet in memory was never written: NIL, as in a zeroed table.
            cur = usize::from(prev.get(cur & wmask).copied().unwrap_or(NIL));
            chain = chain.wrapping_sub(1);
            if cur <= limit || chain == 0 {
                break;
            }
        }
        self.match_start = match_start;
        best.min(self.lookahead)
    }

    /// How many times the byte before `strstart` repeats from there, up to `MAX_MATCH` (0 if under 3);
    /// at most the lookahead.
    pub fn run_length(&self) -> usize {
        let w = &self.window[..];
        let at = self.strstart;
        let prev = w[at - 1];
        if w[at..at + MIN_MATCH].iter().any(|&b| b != prev) {
            return 0;
        }
        let n = MIN_MATCH
            + w[at + MIN_MATCH..at + MAX_MATCH]
                .iter()
                .take_while(|&&b| b == prev)
                .count();
        n.min(self.lookahead)
    }

    /// The last `min(have, w_size)` bytes before `strstart + lookahead` (deflateGetDictionary).
    pub fn dictionary(&self) -> &[u8] {
        let end = self.strstart + self.lookahead;
        &self.window[end - end.min(self.w_size)..end]
    }

    /// Reset the positions and the chains (lm_init, less the parameters).
    pub fn reset(&mut self) {
        self.clear_hash();
        self.strstart = 0;
        self.block_start = 0;
        self.lookahead = 0;
        self.insert = 0;
        self.ins_h = 0;
    }
}

/// Copy what `src` holds into the fresh buffer `dst` (of the same capacity).
fn copy<T: Copy, D: Buffer<T>>(dst: &mut D, src: &[T]) {
    dst.ensure(src.len());
    dst[..src.len()].copy_from_slice(src);
}

/// The length of the common prefix of `a` and `b` (equal lengths), eight bytes at a time.
/// The bytes from a candidate's MIN_MATCH-th to its MAX_MATCH-th (its view starts a byte before it),
/// which `common` compares.
fn rest(v: &[u8; MAX_MATCH + 2]) -> &[u8; MAX_MATCH - MIN_MATCH] {
    v[MIN_MATCH + 1..]
        .first_chunk()
        .expect("MAX_MATCH - MIN_MATCH bytes")
}

/// How many leading bytes `a` and `b` share, eight at a time.
fn common(a: &[u8; MAX_MATCH - MIN_MATCH], b: &[u8; MAX_MATCH - MIN_MATCH]) -> usize {
    let (ca, ra) = a.as_chunks::<8>();
    let (cb, rb) = b.as_chunks::<8>();
    for (i, (x, y)) in ca.iter().zip(cb).enumerate() {
        let d = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
        if d != 0 {
            return 8 * i + (d.trailing_zeros() / 8) as usize;
        }
    }
    8 * ca.len() + ra.iter().zip(rb).take_while(|(x, y)| x == y).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::{Alloc, Heap};

    #[test]
    fn common_prefix() {
        let a: Vec<u8> = (0..255).map(|i| i as u8).collect();
        for k in [0, 1, 7, 8, 9, 63, 247, 248, 254] {
            let mut b = a.clone();
            b[k] ^= 1;
            assert_eq!(
                common(a[..].try_into().unwrap(), b[..].try_into().unwrap()),
                k
            );
        }
        assert_eq!(
            common(a[..].try_into().unwrap(), a[..].try_into().unwrap()),
            255
        );
    }

    #[test]
    fn finds_a_repeat() {
        let mut lz = Lz::new(
            Heap.bytes(512, 2).unwrap(),
            Heap.words(512).unwrap(),
            Heap.words(256).unwrap(),
            9,
            8,
        );
        lz.reset();
        // Position 0 is NIL in the chains, so the repeat starts at 1.
        let data = b"_abcdefabcdefabcdefXYZ";
        let mut f = Fields::default();
        let mut out = [];
        let mut io = Io::new(data, &mut out);
        lz.fill(&mut io, &mut f, Sum::Adler);
        assert_eq!((lz.lookahead, f.adler), (data.len(), adler32(0, data)));
        lz.rehash(0);
        for at in 0..7 {
            lz.insert(at);
        }
        lz.strstart = 7;
        let head = lz.insert(7);
        assert_eq!(head, 1);
        let s = Search {
            good: 32,
            lazy: 258,
            nice: 258,
            chain: 4096,
        };
        assert_eq!(lz.longest_match(head, 2, &s), 12);
        assert_eq!(lz.match_start, 1);
    }
}
