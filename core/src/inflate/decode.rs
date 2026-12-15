//! Decoding literals and matches: the fast loop both decoders use, and match copies.

use core::ffi::CStr;

use super::tables::{Entry, Kind};
use super::window::Ring;

/// Where a match reaching before the current output finds its bytes.
pub enum History<'w> {
    /// `inflate`: in the sliding window, kept apart from the caller's output.
    Window(Ring<'w>),
    /// `inflateBack`: the output buffer is the caller's window, and what comes before the current
    /// position wraps to its end. `have` bytes of it count as history: none in the first pass over the
    /// window, all of it after. `entry` is where the output stood when this fast run began.
    Wrapped { have: usize, entry: usize },
}

impl History<'_> {
    /// Whether a match `dist` back from `out`, in an output buffer of `size` bytes, is taken.
    pub(super) fn reaches(&self, dist: usize, out: usize, size: usize) -> bool {
        match *self {
            History::Window(ref w) => dist <= out + w.have,
            // zlib 1.3.1's fast path counts the `entry` bytes written so far as history, even in the
            // first pass, and finds a match that reaches before the output's start at the window's end.
            // A distance within the window's size then reads the window's unwritten end: zlib 1.4 refuses
            // it, and so does this. A longer one wraps back into this pass's output, so it is a match
            // `dist - size` back (copy_match copies it so). Its bytes are written, and it's taken as
            // in 1.3.1. (Once the window has wrapped, `have` is its size and the first test takes all of these.)
            History::Wrapped { have, entry } => {
                dist <= out + have || (size < dist && dist <= out + entry)
            }
        }
    }
}

/// Copy `src` to `dst` (same length). A match is at most 258 bytes and usually a few: short ones are
/// copied inline, rather than as a library call per match; longer runs go to `copy_from_slice`.
/// Copied in fixed-size moves: the two are different buffers, so a last move aligned to the end (and
/// overlapping the one before) writes the same bytes again and nothing past `dst`.
#[inline]
pub fn copy_short(dst: &mut [u8], src: &[u8]) {
    let n = dst.len();
    let src = &src[..n];
    if n > 32 {
        dst.copy_from_slice(src);
    } else if n >= 16 {
        *dst.first_chunk_mut::<16>().expect("n >= 16") = *src.first_chunk::<16>().expect("n >= 16");
        *dst.last_chunk_mut::<16>().expect("n >= 16") = *src.last_chunk::<16>().expect("n >= 16");
    } else if n >= 8 {
        *dst.first_chunk_mut::<8>().expect("n >= 8") = *src.first_chunk::<8>().expect("n >= 8");
        *dst.last_chunk_mut::<8>().expect("n >= 8") = *src.last_chunk::<8>().expect("n >= 8");
    } else {
        for (d, s) in dst.iter_mut().zip(src) {
            *d = *s;
        }
    }
}

/// `N` bytes of `w` from `from` to `to`, as one move.
#[inline(always)]
fn chunk<const N: usize>(w: &mut [u8], from: usize, to: usize) {
    let c: [u8; N] = *w[from..].first_chunk::<N>().expect("in the buffer");
    *w[to..].first_chunk_mut::<N>().expect("in the buffer") = c;
}

/// `len` bytes at `at` from `dist` bytes back in the same buffer. With `dist` at least the chunk size,
/// each chunk's source is complete before it is read; the last chunk is aligned to the end of the
/// match, so nothing past it is written (re-copied bytes get the same values). All the moves are
/// within `w`, the match and its source, which is taken once so the moves inside it need no checks.
#[inline(always)]
fn copy_from_output(out: &mut [u8], at: usize, dist: usize, len: usize) {
    let w = &mut out[at - dist..at + len];
    if dist >= 16 && len >= 16 {
        let mut i = 0;
        while i + 16 < len {
            chunk::<16>(w, i, dist + i);
            i += 16;
        }
        chunk::<16>(w, len - 16, dist + len - 16);
    } else if dist >= 8 && len >= 8 {
        let mut i = 0;
        while i + 8 < len {
            chunk::<8>(w, i, dist + i);
            i += 8;
        }
        chunk::<8>(w, len - 8, dist + len - 8);
    } else if dist >= 4 && len >= 4 {
        let mut i = 0;
        while i + 4 < len {
            chunk::<4>(w, i, dist + i);
            i += 4;
        }
        chunk::<4>(w, len - 4, dist + len - 4);
    } else {
        // A short period or a short match: byte by byte, each byte from one already written.
        for i in dist..w.len() {
            w[i] = w[i - dist];
        }
    }
}

/// Copy a match of `n` bytes from `dist` back to `out[pos..]`: first the part before this output (from
/// the history), then from the output itself, repeating when `dist < n`.
#[inline(always)]
pub fn copy_match(out: &mut [u8], pos: usize, history: &History, dist: usize, n: usize) {
    if dist <= pos {
        copy_from_output(out, pos, dist, n);
        return;
    }
    let back = dist - pos;
    let m = back.min(n);
    match history {
        History::Window(w) => w.copy_back(back, &mut out[pos..pos + m]),
        History::Wrapped { .. } => {
            // From the end of the same buffer, a byte at a time (the ranges may overlap).
            let src = out.len() - back;
            for i in 0..m {
                out[pos + i] = out[src + i];
            }
        }
    }
    if n > m {
        copy_from_output(out, pos + m, dist, n - m);
    }
}

/// The fast loop's buffers and bit buffer.
pub struct Fast<'x> {
    pub input: &'x [u8],
    pub pos: usize,
    pub output: &'x mut [u8],
    pub out: usize,
    pub hold: u64,
    pub bits: u32,
}

/// How the fast loop stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// Near the end of the input or output.
    Space,
    EndOfBlock,
    Error(&'static CStr),
}

/// Decode whole codes while at least 6 input bytes (enough for the longest length/distance pair)
/// and 258 output bytes (the longest match) remain. It reads ahead two bytes at a time, as zlib does,
/// and gives back the whole bytes it didn't use when it stops. Where it stops is visible (it decides
/// `inflateMark` after an error and, for `inflateBack`, which distance check applies), so its
/// read-ahead and stopping rule are zlib's.
pub fn fast(
    x: &mut Fast,
    lit: &[Entry],
    lenbits: u32,
    dist_table: &[Entry],
    distbits: u32,
    history: &History,
) -> Stop {
    let input = x.input;
    let mut pos = x.pos;
    let in_limit = input.len() - 5;
    let out_limit = x.output.len() - 257;
    let mut out = x.out;
    let mut hold = x.hold;
    let mut bits = x.bits;
    let lmask = (1u64 << lenbits) - 1;
    let dmask = (1u64 << distbits) - 1;
    // A root table holds an entry for every value of its bits, so a masked lookup is always within it.
    // Checked once here, which lets the loop's root lookups go unchecked.
    assert!(
        lmask < lit.len() as u64 && dmask < dist_table.len() as u64,
        "a root table covers its bits"
    );

    macro_rules! pull {
        () => {{
            hold += u64::from(input[pos]) << bits;
            pos += 1;
            bits += 8;
        }};
    }
    // Two bytes into the bit buffer at once (zlib's refill when fewer than 15 bits are held). The
    // loop's input limit leaves at least 5 bytes past `pos`.
    macro_rules! pull2 {
        () => {{
            let two = u16::from_le_bytes(
                *input[pos..]
                    .first_chunk::<2>()
                    .expect("within the input limit"),
            );
            hold += u64::from(two) << bits;
            pos += 2;
            bits += 16;
        }};
    }
    macro_rules! take {
        ($n:expr) => {{
            let n = $n;
            let v = (hold & ((1u64 << n) - 1)) as usize;
            hold >>= n;
            bits -= n;
            v
        }};
    }

    let stop = 'codes: loop {
        if bits < 15 {
            pull2!();
        }
        let mut here = lit[(hold & lmask) as usize];
        loop {
            hold >>= here.bits;
            bits -= u32::from(here.bits);
            match here.kind() {
                Kind::Literal(v) => {
                    x.output[out] = v as u8;
                    out += 1;
                    break;
                }
                Kind::Base { base, extra } => {
                    let extra = u32::from(extra);
                    let mut len = usize::from(base);
                    if extra != 0 {
                        if bits < extra {
                            pull!();
                        }
                        len += take!(extra);
                    }
                    if bits < 15 {
                        pull2!();
                    }
                    let mut d = dist_table[(hold & dmask) as usize];
                    let dist = loop {
                        hold >>= d.bits;
                        bits -= u32::from(d.bits);
                        match d.kind() {
                            Kind::Base { base, extra } => {
                                let extra = u32::from(extra);
                                if bits < extra {
                                    pull!();
                                    if bits < extra {
                                        pull!();
                                    }
                                }
                                break usize::from(base) + take!(extra);
                            }
                            Kind::Link {
                                bits: width,
                                offset,
                            } => {
                                d = dist_table
                                    [usize::from(offset) + (hold & ((1 << width) - 1)) as usize];
                            }
                            _ => break 'codes Stop::Error(c"invalid distance code"),
                        }
                    };
                    if !history.reaches(dist, out, x.output.len()) {
                        break 'codes Stop::Error(c"invalid distance too far back");
                    }
                    copy_match(x.output, out, history, dist, len);
                    out += len;
                    break;
                }
                Kind::Link {
                    bits: width,
                    offset,
                } => {
                    here = lit[usize::from(offset) + (hold & ((1 << width) - 1)) as usize];
                }
                Kind::EndOfBlock => break 'codes Stop::EndOfBlock,
                Kind::Invalid => break 'codes Stop::Error(c"invalid literal/length code"),
            }
        }
        if !(pos < in_limit && out < out_limit) {
            break Stop::Space;
        }
    };

    // Give back every whole byte the bit buffer holds, as zlib does (`in -= bits >> 3`), even bytes that
    // came from inflatePrime or an earlier call rather than this loop's read-ahead. Never before the start
    // of the caller's input, which in zlib would be a pointer before next_in.
    let unused = ((bits >> 3) as usize).min(pos);
    pos -= unused;
    bits -= (unused as u32) << 3;
    hold &= (1u64 << bits) - 1;
    x.pos = pos;
    x.out = out;
    x.hold = hold;
    x.bits = bits;
    stop
}

/// `inflate` with less than 258 bytes of output room, where zlib decodes one code at a time (its slow
/// path), but faster: whole literals and matches only, each while at least 8 input bytes remain and its
/// output fits. (A length/distance pair takes at most 48 bits, and the 15-bit look-ahead before each
/// code can hold up to 22 bits, so a symbol never reads more than 8 bytes.)
///
/// It leaves exactly what the slow path would leave after the same symbols, so that where it stops is
/// not visible: it stops *before* any symbol it can't finish (no room for the whole match, too little
/// input, an end of block, an invalid code, a distance too far back), restoring the state from before
/// that symbol for the slow path to take from there; and it gives back only its own read-ahead, so the
/// input it consumed is what the slow path's byte-at-a-time reading would have consumed. Unlike
/// [`fast`], it never gives back bytes it didn't read (from `inflatePrime` or an earlier call). The slow
/// path always takes the next step after it (it stops only before something it can't finish), so the
/// mark (`back`) is set there, as zlib sets it. Returns the literals and matches written.
pub fn small(
    x: &mut Fast,
    lit: &[Entry],
    lenbits: u32,
    dist_table: &[Entry],
    distbits: u32,
    history: &History,
) -> usize {
    let input = x.input;
    let start = x.pos;
    let (mut pos, mut out, mut hold, mut bits) = (x.pos, x.out, x.hold, x.bits);
    let room = x.output.len();
    let lmask = (1u64 << lenbits) - 1;
    let dmask = (1u64 << distbits) - 1;
    let mut done = 0;

    // At least 56 bits in the bit buffer, in one 8-byte load: the loop's condition keeps 8 bytes past
    // `pos`, and a whole symbol (both codes of a match with their extra bits) takes at most 48 bits, so
    // one refill before each symbol is enough. The bits above `bits` are the next input's, as each
    // refill writes them again (the same values); they are cleared before the state is handed back.
    macro_rules! refill {
        () => {{
            let word = u64::from_le_bytes(*input[pos..].first_chunk::<8>().expect("8 bytes left"));
            hold |= word << bits;
            pos += ((63 - bits) >> 3) as usize;
            bits |= 56;
        }};
    }
    macro_rules! take {
        ($n:expr) => {{
            let n = $n;
            let v = (hold & ((1u64 << n) - 1)) as usize;
            hold >>= n;
            bits -= n;
            v
        }};
    }

    while input.len() - pos >= 8 && out < room {
        // The state before this symbol, restored if it can't be finished here.
        let (pos0, hold0, bits0) = (pos, hold, bits);
        refill!();
        let mut here = lit[(hold & lmask) as usize];
        if let Kind::Link {
            bits: width,
            offset,
        } = here.kind()
        {
            take!(u32::from(here.bits));
            here = lit[usize::from(offset) + (hold & ((1 << width) - 1)) as usize];
        }
        take!(u32::from(here.bits));
        if let Some(v) = here.literal() {
            x.output[out] = v;
            out += 1;
            done += 1;
            continue;
        }
        match here.kind() {
            Kind::Base { base, extra } => {
                let len = usize::from(base) + take!(u32::from(extra));
                let mut d = dist_table[(hold & dmask) as usize];
                if let Kind::Link {
                    bits: width,
                    offset,
                } = d.kind()
                {
                    take!(u32::from(d.bits));
                    d = dist_table[usize::from(offset) + (hold & ((1 << width) - 1)) as usize];
                }
                take!(u32::from(d.bits));
                let Kind::Base { base, extra } = d.kind() else {
                    (pos, hold, bits) = (pos0, hold0, bits0);
                    break;
                };
                let dist = usize::from(base) + take!(u32::from(extra));
                if !history.reaches(dist, out, room) || len > room - out {
                    (pos, hold, bits) = (pos0, hold0, bits0);
                    break;
                }
                copy_match(x.output, out, history, dist, len);
                out += len;
            }
            _ => {
                (pos, hold, bits) = (pos0, hold0, bits0);
                break;
            }
        }
        done += 1;
    }

    // Give back the whole bytes this loop read and didn't use.
    let unused = ((bits >> 3) as usize).min(pos - start);
    pos -= unused;
    bits -= (unused as u32) << 3;
    hold &= (1u64 << bits) - 1;
    x.pos = pos;
    x.out = out;
    x.hold = hold;
    x.bits = bits;
    done
}
