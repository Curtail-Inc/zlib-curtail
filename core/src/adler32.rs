//! Adler-32 (RFC 1950) and combining two checksums.
//!
//! Values are zlib's `uLong`, here `u64`. The two 16-bit sums of a caller's starting value need not be
//! reduced: zlib reduces them differently for one byte, for fewer than 16 bytes and for longer input,
//! and a caller sees the result, so each length class keeps zlib's reduction.

/// The largest prime below 2^16.
pub const BASE: u64 = 65521;

/// The most bytes that can be summed before a reduction without overflowing 32 bits:
/// the largest n with 255·n(n+1)/2 + (n+1)(BASE−1) ≤ 2^32−1. zlib reduces after every NMAX bytes, so
/// the intermediate sums (and so the result for unreduced starting values) depend on it.
const NMAX: usize = 5552;

/// The checksum of an empty input, and of a NULL buffer.
pub const INIT: u64 = 1;

/// Update `adler` with `data`.
pub fn adler32(adler: u64, data: &[u8]) -> u64 {
    let mut a = adler & 0xffff;
    let mut b = (adler >> 16) & 0xffff;
    match data.len() {
        // One byte at a time: one conditional subtraction each.
        1 => {
            a = reduce_once(a + u64::from(data[0]));
            b = reduce_once(b + a);
        }
        // Short input: one subtraction for a, a remainder for b.
        0..=15 => {
            for &byte in data {
                a += u64::from(byte);
                b += a;
            }
            a = reduce_once(a);
            b %= BASE;
        }
        // Long input: a full reduction after each NMAX bytes and after the rest.
        _ => {
            for chunk in data.chunks(NMAX) {
                (a, b) = sum(a, b, chunk);
                a %= BASE;
                b %= BASE;
            }
        }
    }
    a | (b << 16)
}

/// The two sums over `data`, unreduced (exact, so any order of adding gives zlib's result).
///
/// Whole 16-byte blocks go through sixteen lanes with no dependency from one byte to the next, so the
/// loop vectorises: lane `j` sums the `j`th byte of every block (`s1`), and `carried` sums, block by
/// block, what the lanes held before it. A byte's weight in `b` is the number of sums `a` it is part of:
/// 16 for each later block, plus `16 - j` within its own. `data` is at most NMAX bytes, so the lanes
/// stay within 32 bits.
///
/// Kept out of line: inlined into [`adler32`], the loop compiles to scalar code on baseline x86-64
/// (SSE2) and on 64-bit ARM, while on its own it vectorises on both.
#[inline(never)]
fn sum(mut a: u64, mut b: u64, data: &[u8]) -> (u64, u64) {
    debug_assert!(data.len() <= NMAX);
    let (blocks, rest) = data.as_chunks::<16>();
    let mut s1 = [0u32; 16];
    let mut carried = [0u32; 16];
    for block in blocks {
        for j in 0..16 {
            carried[j] += s1[j];
            s1[j] += u32::from(block[j]);
        }
    }
    let n = blocks.len() as u64 * 16;
    let total: u64 = s1.iter().map(|&x| u64::from(x)).sum();
    let before: u64 = carried.iter().map(|&x| u64::from(x)).sum();
    let within: u64 = s1
        .iter()
        .zip((1..=16u64).rev())
        .map(|(&x, w)| w * u64::from(x))
        .sum();
    b += n * a + 16 * before + within;
    a += total;
    for &x in rest {
        a += u64::from(x);
        b += a;
    }
    (a, b)
}

fn reduce_once(x: u64) -> u64 {
    if x >= BASE { x - BASE } else { x }
}

/// The Adler-32 of the concatenation of two inputs, from their checksums and the second's length.
/// A negative length gives `0xffffffff`.
pub fn combine(adler1: u64, adler2: u64, len2: i64) -> u64 {
    let Ok(len2) = u64::try_from(len2) else {
        return 0xffff_ffff;
    };
    let rem = len2 % BASE;
    let a1 = adler1 & 0xffff;
    let mut a = a1 + (adler2 & 0xffff) + BASE - 1;
    let mut b =
        (rem * a1) % BASE + ((adler1 >> 16) & 0xffff) + ((adler2 >> 16) & 0xffff) + BASE - rem;
    // The sums are below 3·BASE and 4·BASE here; zlib brings them into range with at most two
    // subtractions each (so out-of-range inputs can stay out of range, as in zlib).
    a = reduce_once(reduce_once(a));
    if b >= 2 * BASE {
        b -= 2 * BASE;
    }
    b = reduce_once(b);
    a | (b << 16)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytewise(adler: u64, data: &[u8]) -> u64 {
        let (mut a, mut b) = (adler & 0xffff, (adler >> 16) & 0xffff);
        for &x in data {
            a = (a + u64::from(x)) % BASE;
            b = (b + a) % BASE;
        }
        a | (b << 16)
    }

    #[test]
    fn blocked_sums_equal_bytewise() {
        let data: Vec<u8> = (0..(2 * NMAX + 200) as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 9) as u8)
            .collect();
        for n in (0..300).chain([NMAX - 1, NMAX, NMAX + 1, 2 * NMAX + 17]) {
            assert_eq!(
                adler32(0x0abc_1234, &data[..n]),
                bytewise(0x0abc_1234, &data[..n]),
                "length {n}"
            );
        }
    }

    /// Straight from the definition: a = 1 + Σ bytes, b = Σ a, both mod BASE.
    fn reference(data: &[u8]) -> u64 {
        let (mut a, mut b) = (1u64, 0u64);
        for &x in data {
            a = (a + u64::from(x)) % BASE;
            b = (b + a) % BASE;
        }
        a | (b << 16)
    }

    #[test]
    fn known_values() {
        assert_eq!(adler32(INIT, b""), 1);
        assert_eq!(adler32(INIT, b"a"), 0x0062_0062);
        assert_eq!(adler32(INIT, b"Wikipedia"), 0x11e6_0398);
    }

    #[test]
    fn every_length_class_matches_the_definition() {
        let data: Vec<u8> = (0..3 * NMAX + 17).map(|i| (i * 131 % 256) as u8).collect();
        for n in [0, 1, 2, 15, 16, 17, NMAX - 1, NMAX, NMAX + 1, data.len()] {
            assert_eq!(adler32(INIT, &data[..n]), reference(&data[..n]), "n={n}");
        }
        let ones = vec![0xffu8; 2 * NMAX];
        assert_eq!(adler32(INIT, &ones), reference(&ones));
    }

    #[test]
    fn unreduced_start_values_follow_each_length_class() {
        // 65520 + 1 reaches BASE: one subtraction gives 0.
        assert_eq!(adler32(65520, b"\x01"), 0);
        // Fewer than 16 bytes: a is reduced once, so a start of 0xffff stays above BASE.
        assert_eq!(adler32(0xffff, b""), 0xffff - BASE);
        // Long input reduces fully.
        assert_eq!(adler32(0xffff_ffff, &[0u8; 16]) & 0xffff, 0xffff % BASE);
    }

    #[test]
    fn combine_matches_concatenation() {
        let data: Vec<u8> = (0..2 * NMAX + 300).map(|i| (i * 7 + 3) as u8).collect();
        for split in [0, 1, 100, NMAX, data.len()] {
            let (x, y) = data.split_at(split);
            assert_eq!(
                combine(adler32(INIT, x), adler32(INIT, y), y.len() as i64),
                adler32(INIT, &data)
            );
        }
        assert_eq!(combine(1, 1, -1), 0xffff_ffff);
    }
}
