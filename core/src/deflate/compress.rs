//! The ways deflate compresses: stored (level 0), greedy matching (levels 1..3), lazy matching (4..9),
//! run-length (Z_RLE) and literals only (Z_HUFFMAN_ONLY). Each takes input until the block is full,
//! the input runs out or a flush is due, and says where it left off.

use super::lz::{MAX_MATCH, MIN_LOOKAHEAD, MIN_MATCH, take_input};
use super::{Block, Deflate, Strategy, Wrap, trees};
use crate::alloc::Alloc;
use crate::stream::{Fields, Flush, Io};

/// The longest stored block.
const MAX_STORED: usize = 65535;
/// Matches of length 3 farther back than this aren't worth it (lazy matching).
const TOO_FAR: usize = 4096;

/// Whether a strategy can go on after filling the lookahead.
enum Ahead {
    /// Too little input, and no flush asked: wait for more.
    NeedMore,
    /// Nothing left to compress.
    End,
    Go,
}

impl<A: Alloc> Deflate<A> {
    /// End the block at `strstart` and give the caller what fits; true if the output is full.
    fn flush_block(&mut self, io: &mut Io, f: &mut Fields, last: bool) -> bool {
        let lz = &self.lz;
        let stored = usize::try_from(lz.block_start)
            .ok()
            .map(|start| &lz.window[start..lz.strstart]);
        let stored_len = (lz.strstart as isize - lz.block_start) as u64;
        self.trees.flush(
            &mut self.pending,
            stored,
            stored_len,
            last,
            self.strategy == Strategy::Fixed,
            &mut f.data_type,
        );
        self.matches = 0;
        self.lz.block_start = self.lz.strstart as isize;
        self.pending.drain(io, f);
        io.avail_out() == 0
    }

    /// The result of a strategy that has used its input: the last block if finishing, else the block
    /// so far if it has symbols.
    fn finish(&mut self, io: &mut Io, f: &mut Fields, flush: Flush) -> Block {
        if flush == Flush::Finish {
            // Out of room, the stream is still unfinished if output or a trailer remains to be written.
            let full = self.flush_block(io, f, true);
            return if full && (!self.pending.is_empty() || self.wrap != Wrap::Raw) {
                Block::FinishStarted
            } else {
                Block::FinishDone
            };
        }
        if self.pending.symbols() != 0 && self.flush_block(io, f, false) {
            return Block::NeedMore;
        }
        Block::Done
    }

    /// Have at least `want` bytes ahead, reading input; `None` to stop for more input, `Some(false)`
    /// at the end of the input.
    fn lookahead(&mut self, io: &mut Io, f: &mut Fields, flush: Flush, want: usize) -> Ahead {
        if self.lz.lookahead < want {
            let sum = self.sum();
            self.lz.fill(io, f, sum);
            if self.lz.lookahead < want && flush == Flush::None {
                return Ahead::NeedMore;
            }
            if self.lz.lookahead == 0 {
                return Ahead::End;
            }
        }
        Ahead::Go
    }

    /// Level 0: stored blocks, copied straight from the input to the output when both have room,
    /// through the window and the pending buffer when not. The window keeps the last input for a
    /// later level change.
    pub(super) fn stored(&mut self, io: &mut Io, f: &mut Fields, flush: Flush) -> Block {
        let w = self.lz.w_size;
        let window_size = 2 * w;
        let min_block = (self.pending.capacity() - 5).min(w);
        let mut last = false;
        let used = io.avail_in();
        loop {
            // The largest block that fits in the output, from the window and then the input.
            let header = ((self.pending.bit_count() + super::STORED_HEADER_BITS) >> 3) as usize;
            if io.avail_out() < header {
                break;
            }
            let room = io.avail_out() - header;
            let left = (self.lz.strstart as isize - self.lz.block_start) as usize;
            let len = MAX_STORED.min(left + io.avail_in()).min(room);
            let all = len == left + io.avail_in();
            if len < min_block
                && ((len == 0 && flush != Flush::Finish) || flush == Flush::None || !all)
            {
                break;
            }
            last = flush == Flush::Finish && all;
            trees::stored_block(&mut self.pending, &[], last);
            self.pending.patch_stored_len(len as u16);
            self.pending.drain(io, f);
            let mut len = len;
            if left != 0 {
                let n = left.min(len);
                let start = self.lz.block_start as usize;
                io.output[io.produced..io.produced + n]
                    .copy_from_slice(&self.lz.window[start..start + n]);
                io.produced += n;
                f.total_out += n as u64;
                self.lz.block_start += n as isize;
                len -= n;
            }
            if len != 0 {
                let data = take_input(io, f, self.sum(), len);
                io.output[io.produced..io.produced + len].copy_from_slice(data);
                io.produced += len;
                f.total_out += len as u64;
            }
            if last {
                break;
            }
        }

        // Keep what was copied straight through as history: the last window of it, or all of it after
        // what the window holds (sliding the window down if needed).
        let used = used - io.avail_in();
        if used != 0 {
            let copied = &io.input[io.consumed - used..io.consumed];
            if used >= w {
                self.matches = 2;
                self.lz.put(0, &copied[used - w..]);
                self.lz.strstart = w;
                self.lz.insert = w;
            } else {
                if window_size - self.lz.strstart <= used {
                    self.slide_stored();
                }
                let at = self.lz.strstart;
                self.lz.put(at, copied);
                self.lz.strstart += used;
                self.lz.insert += used.min(w - self.lz.insert);
            }
            self.lz.block_start = self.lz.strstart as isize;
        }
        if last {
            return Block::FinishDone;
        }
        if flush != Flush::None
            && flush != Flush::Finish
            && io.avail_in() == 0
            && self.lz.strstart as isize == self.lz.block_start
        {
            return Block::Done;
        }

        // Take the rest of the input into the window.
        let mut have = window_size - self.lz.strstart;
        if io.avail_in() > have && self.lz.block_start >= w as isize {
            self.lz.block_start -= w as isize;
            self.slide_stored();
            have += w;
        }
        let have = have.min(io.avail_in());
        if have != 0 {
            let at = self.lz.strstart;
            let data = take_input(io, f, self.sum(), have);
            self.lz.put(at, data);
            self.lz.strstart += have;
            self.lz.insert += have.min(w - self.lz.insert);
        }

        // Out of output space for a direct copy: write a stored block to the pending output instead,
        // if there is a worthwhile amount, or if flushing and the rest fits.
        let header = ((self.pending.bit_count() + super::STORED_HEADER_BITS) >> 3) as usize;
        let have = (self.pending.capacity() - header).min(MAX_STORED);
        let min_block = have.min(w);
        let left = (self.lz.strstart as isize - self.lz.block_start) as usize;
        if left >= min_block
            || ((left != 0 || flush == Flush::Finish)
                && flush != Flush::None
                && io.avail_in() == 0
                && left <= have)
        {
            let len = left.min(have);
            last = flush == Flush::Finish && io.avail_in() == 0 && len == left;
            let start = self.lz.block_start as usize;
            trees::stored_block(&mut self.pending, &self.lz.window[start..start + len], last);
            self.lz.block_start += len as isize;
            self.pending.drain(io, f);
        }
        if last {
            Block::FinishStarted
        } else {
            Block::NeedMore
        }
    }

    /// Slide the window down at level 0; the chains are slid later, if a level change needs them.
    fn slide_stored(&mut self) {
        let w = self.lz.w_size;
        self.lz.strstart -= w;
        self.lz.slide_window(self.lz.strstart);
        if self.matches < 2 {
            self.matches += 1;
        }
        self.lz.insert = self.lz.insert.min(self.lz.strstart);
    }

    /// The head of the hash chain for the string at `strstart`, inserting it; 0 when fewer than three
    /// bytes are ahead.
    fn insert_here(&mut self) -> usize {
        if self.lz.lookahead >= MIN_MATCH {
            self.lz.insert(self.lz.strstart)
        } else {
            0
        }
    }

    /// Whether a chain head is close enough to search.
    fn in_reach(&self, head: usize) -> bool {
        head != 0 && self.lz.strstart.wrapping_sub(head) <= self.lz.max_dist()
    }

    fn literal_here(&mut self, at: usize) -> bool {
        self.trees.literal(&mut self.pending, self.lz.window[at])
    }

    /// The byte at `strstart` as a literal, and move past it; true if the block is full.
    fn emit_literal(&mut self) -> bool {
        let full = self.literal_here(self.lz.strstart);
        self.lz.lookahead -= 1;
        self.lz.strstart += 1;
        full
    }

    /// Levels 1..3: take the longest match at each position; short matches' strings are inserted
    /// into the chains, longer ones are skipped.
    pub(super) fn fast(&mut self, io: &mut Io, f: &mut Fields, flush: Flush) -> Block {
        loop {
            match self.lookahead(io, f, flush, MIN_LOOKAHEAD) {
                Ahead::NeedMore => return Block::NeedMore,
                Ahead::End => break,
                Ahead::Go => {}
            }
            let head = self.insert_here();
            if self.in_reach(head) {
                self.match_length = self.lz.longest_match(head, self.prev_length, &self.search);
            }
            let full = if self.match_length >= MIN_MATCH {
                let full = self.trees.matched(
                    &mut self.pending,
                    self.lz.strstart - self.lz.match_start,
                    self.match_length,
                );
                self.lz.lookahead -= self.match_length;
                if self.match_length as u32 <= self.search.lazy && self.lz.lookahead >= MIN_MATCH {
                    // The string at strstart is in the chains already.
                    for _ in 1..self.match_length {
                        self.lz.strstart += 1;
                        self.lz.insert(self.lz.strstart);
                    }
                    self.lz.strstart += 1;
                } else {
                    self.lz.strstart += self.match_length;
                    self.lz.rehash(self.lz.strstart);
                }
                self.match_length = 0;
                full
            } else {
                self.emit_literal()
            };
            if full && self.flush_block(io, f, false) {
                return Block::NeedMore;
            }
        }
        self.lz.insert = self.lz.strstart.min(MIN_MATCH - 1);
        self.finish(io, f, flush)
    }

    /// Levels 4..9: lazy matching. A match is held for a position, and taken only if the next
    /// position has no longer one; otherwise its first byte goes as a literal.
    pub(super) fn slow(&mut self, io: &mut Io, f: &mut Fields, flush: Flush) -> Block {
        loop {
            match self.lookahead(io, f, flush, MIN_LOOKAHEAD) {
                Ahead::NeedMore => return Block::NeedMore,
                Ahead::End => break,
                Ahead::Go => {}
            }
            let head = self.insert_here();
            self.prev_length = self.match_length;
            self.prev_match = self.lz.match_start;
            self.match_length = MIN_MATCH - 1;
            if self.in_reach(head) && (self.prev_length as u32) < self.search.lazy {
                self.match_length = self.lz.longest_match(head, self.prev_length, &self.search);
                let short = self.match_length == MIN_MATCH
                    && self.lz.strstart.wrapping_sub(self.lz.match_start) > TOO_FAR;
                if self.match_length <= 5 && (self.strategy == Strategy::Filtered || short) {
                    self.match_length = MIN_MATCH - 1;
                }
            }
            if self.prev_length >= MIN_MATCH && self.match_length <= self.prev_length {
                // Take the held match; insert its strings, except the last two when near the end.
                let max_insert = self.lz.strstart + self.lz.lookahead - MIN_MATCH;
                // A window slide between finding this match and taking it can leave prev_match below
                // zero (the slide wraps match_start, lz.rs). The distance still comes out right, modulo
                // the word size, as it must: the match is at most MAX_DIST back.
                let dist = (self.lz.strstart - 1).wrapping_sub(self.prev_match);
                let full = self
                    .trees
                    .matched(&mut self.pending, dist, self.prev_length);
                self.lz.lookahead -= self.prev_length - 1;
                for _ in 0..self.prev_length - 2 {
                    self.lz.strstart += 1;
                    if self.lz.strstart <= max_insert {
                        self.lz.insert(self.lz.strstart);
                    }
                }
                self.prev_length = 0;
                self.match_available = false;
                self.match_length = MIN_MATCH - 1;
                self.lz.strstart += 1;
                if full && self.flush_block(io, f, false) {
                    return Block::NeedMore;
                }
            } else if self.match_available {
                // The match at this position is longer: the previous byte goes as a literal.
                if self.literal_here(self.lz.strstart - 1) {
                    self.flush_block(io, f, false);
                }
                self.lz.strstart += 1;
                self.lz.lookahead -= 1;
                if io.avail_out() == 0 {
                    return Block::NeedMore;
                }
            } else {
                // Nothing held yet: decide at the next position.
                self.match_available = true;
                self.lz.strstart += 1;
                self.lz.lookahead -= 1;
            }
        }
        if self.match_available {
            self.literal_here(self.lz.strstart - 1);
            self.match_available = false;
        }
        self.lz.insert = self.lz.strstart.min(MIN_MATCH - 1);
        self.finish(io, f, flush)
    }

    /// Z_RLE: matches only at distance 1 (runs of a byte).
    pub(super) fn rle(&mut self, io: &mut Io, f: &mut Fields, flush: Flush) -> Block {
        loop {
            match self.lookahead(io, f, flush, MAX_MATCH + 1) {
                Ahead::NeedMore => return Block::NeedMore,
                Ahead::End => break,
                Ahead::Go => {}
            }
            self.match_length = if self.lz.lookahead >= MIN_MATCH && self.lz.strstart > 0 {
                self.lz.run_length()
            } else {
                0
            };
            let full = if self.match_length >= MIN_MATCH {
                let full = self.trees.matched(&mut self.pending, 1, self.match_length);
                self.lz.lookahead -= self.match_length;
                self.lz.strstart += self.match_length;
                self.match_length = 0;
                full
            } else {
                self.emit_literal()
            };
            if full && self.flush_block(io, f, false) {
                return Block::NeedMore;
            }
        }
        self.lz.insert = 0;
        self.finish(io, f, flush)
    }

    /// Z_HUFFMAN_ONLY: literals only.
    pub(super) fn huff(&mut self, io: &mut Io, f: &mut Fields, flush: Flush) -> Block {
        loop {
            match self.lookahead(io, f, flush, 1) {
                Ahead::NeedMore => return Block::NeedMore,
                Ahead::End => break,
                Ahead::Go => {}
            }
            self.match_length = 0;
            if self.emit_literal() && self.flush_block(io, f, false) {
                return Block::NeedMore;
            }
        }
        self.lz.insert = 0;
        self.finish(io, f, flush)
    }
}
