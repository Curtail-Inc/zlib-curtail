//! CRC-32 (ISO 3309, as gzip uses it) and combining two CRCs.
//!
//! The CRC is the reflected polynomial 0xedb88320, with the register inverted before and after.
//! Values are zlib's `uLong` (`u64`); only the low 32 bits of a starting value take part, as in zlib.
//! Long input runs as five independent CRCs over interleaved 8-byte words (a braid), combined at the
//! end; shorter runs take eight bytes per step with slicing-by-8 tables. All tables are built at
//! compile time.

/// The reflected CRC-32 polynomial.
const POLY: u32 = 0xedb8_8320;

/// The CRC of each byte value: `get_crc_table()` exposes this table.
pub static TABLE: [u32; 256] = SLICES[0];

/// `SLICES[k][b]`: the CRC of byte `b` followed by `k` zero bytes. Eight table lookups then advance the
/// register over eight bytes.
static SLICES: [[u32; 256]; 8] = make_slices();

const fn make_slices() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut b = 0;
    while b < 256 {
        let mut c = b as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            bit += 1;
        }
        t[0][b] = c;
        b += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut b = 0;
        while b < 256 {
            let prev = t[k - 1][b];
            t[k][b] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            b += 1;
        }
        k += 1;
    }
    t
}

/// Lanes of the braid, and bytes per lane word.
const LANES: usize = 5;
const WORD: usize = 8;

/// `BRAID[k][b]`: byte `b` at offset `k` of a lane word, carried forward over the other lanes' words
/// of the block (`b`·x^((LANES·WORD + 3 − k)·8) mod the polynomial, reflected). A lane's register then
/// advances a whole block in eight lookups, independently of the other lanes.
static BRAID: [[u32; 256]; WORD] = make_braid();

const fn make_braid() -> [[u32; 256]; WORD] {
    let mut t = [[0u32; 256]; WORD];
    let mut k = 0;
    while k < WORD {
        let shift = x8nmodp((LANES * WORD + 3 - k) as u64);
        let mut b = 1;
        while b < 256 {
            t[k][b] = multmodp((b as u32) << 24, shift);
            b += 1;
        }
        k += 1;
    }
    t
}

/// x^(8n) modulo the polynomial, at compile time.
const fn x8nmodp(mut n: u64) -> u32 {
    let mut sq = 1u32 << 30; // x^1, squared up to x^8, x^16, ...
    let mut i = 0;
    while i < 3 {
        sq = multmodp(sq, sq);
        i += 1;
    }
    let mut p = 1u32 << 31; // x^0
    while n != 0 {
        if n & 1 != 0 {
            p = multmodp(sq, p);
        }
        sq = multmodp(sq, sq);
        n >>= 1;
    }
    p
}

/// The register after eight bytes `w` (little-endian), from register `c`.
fn word(c: u32, w: u64) -> u32 {
    let x = w ^ u64::from(c);
    let mut r = 0;
    for (k, slice) in SLICES.iter().rev().enumerate() {
        r ^= slice[((x >> (8 * k)) & 0xff) as usize];
    }
    r
}

/// Update `crc` with `data`.
pub fn crc32(crc: u64, data: &[u8]) -> u64 {
    let mut c = !(crc as u32);
    let (blocks, rest) = data.as_chunks::<{ LANES * WORD }>();
    if let Some((last, body)) = blocks.split_last() {
        // Each lane is a CRC of its own words; the first lane starts from the caller's register.
        let mut lane = [c, 0, 0, 0, 0];
        for block in body {
            for (j, l) in lane.iter_mut().enumerate() {
                let w = u64::from_le_bytes(
                    block[j * WORD..(j + 1) * WORD].try_into().expect("8 bytes"),
                ) ^ u64::from(*l);
                *l = (0..WORD).fold(0, |r, k| r ^ BRAID[k][((w >> (8 * k)) & 0xff) as usize]);
            }
        }
        // The last block brings the lanes together, a word at a time.
        c = 0;
        for (j, l) in lane.iter().enumerate() {
            let w = u64::from_le_bytes(last[j * WORD..(j + 1) * WORD].try_into().expect("8 bytes"));
            c = word(c, w ^ u64::from(*l));
        }
    }
    let (words, bytes) = rest.as_chunks::<WORD>();
    for w in words {
        c = word(c, u64::from_le_bytes(*w));
    }
    for &b in bytes {
        c = (c >> 8) ^ TABLE[((c ^ u32::from(b)) & 0xff) as usize];
    }
    u64::from(!c)
}

/// a·b modulo the CRC polynomial, in the reflected bit order (x^0 is the top bit).
const fn multmodp(a: u32, mut b: u32) -> u32 {
    let mut m = 1u32 << 31;
    let mut p = 0u32;
    loop {
        if a & m != 0 {
            p ^= b;
            if a & (m - 1) == 0 {
                return p;
            }
        }
        m >>= 1;
        b = if b & 1 != 0 { (b >> 1) ^ POLY } else { b >> 1 };
    }
}

/// `X2N[k]`: x^(2^k) modulo the polynomial.
static X2N: [u32; 32] = {
    let mut t = [0u32; 32];
    let mut p = 1u32 << 30; // x^1
    t[0] = p;
    let mut k = 1;
    while k < 32 {
        p = multmodp(p, p);
        t[k] = p;
        k += 1;
    }
    t
};

/// x^(n·2^k) modulo the polynomial, for `n >= 0`.
fn x2nmodp(mut n: i64, mut k: u32) -> u32 {
    debug_assert!(n >= 0);
    let mut p = 1u32 << 31; // x^0
    while n != 0 {
        if n & 1 != 0 {
            p = multmodp(X2N[(k & 31) as usize], p);
        }
        n >>= 1;
        k += 1;
    }
    p
}

/// The operator that `combine_op` applies for a second input of `len2` bytes. A negative length gives
/// 0, as in zlib 1.4 (1.3.1 never returns).
pub fn combine_gen(len2: i64) -> u64 {
    if len2 < 0 {
        return 0;
    }
    u64::from(x2nmodp(len2, 3))
}

/// The CRC of the concatenation, given an operator from [`combine_gen`]. Only the low 32 bits of `op`
/// and `crc1` take part; `crc2` is passed through in its low 32 bits.
/// An `op` of 0 (from a negative length, or no operator) gives 0, as in zlib 1.4 (1.3.1 never
/// returns).
pub fn combine_op(crc1: u64, crc2: u64, op: u64) -> u64 {
    if op as u32 == 0 {
        return 0;
    }
    u64::from(multmodp(op as u32, crc1 as u32)) ^ (crc2 & 0xffff_ffff)
}

/// The CRC of the concatenation of two inputs, from their CRCs and the second's length.
pub fn combine(crc1: u64, crc2: u64, len2: i64) -> u64 {
    combine_op(crc1, crc2, combine_gen(len2))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// zlib 1.4: a negative length or an operator of 0 gives 0 (1.3.1 never returns).
    #[test]
    fn combine_of_a_negative_length_is_zero() {
        assert_eq!(combine_gen(-1), 0);
        assert_eq!(combine_op(1, 2, 0), 0);
        assert_eq!(combine(1, 2, -1), 0);
        assert_eq!(combine(1, 2, 0), 1 ^ 2);
    }

    #[test]
    fn braid_equals_bitwise_at_every_length_and_offset() {
        let data: Vec<u8> = (0..400u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 7) as u8)
            .collect();
        for off in 0..9 {
            for n in 0..=300 {
                let d = &data[off..off + n];
                assert_eq!(
                    crc32(0x1234_5678, d),
                    bitwise(0x1234_5678, d),
                    "offset {off} length {n}"
                );
            }
        }
    }

    #[test]
    fn tables_built_at_run_time_equal_the_compiled_ones() {
        assert_eq!(make_slices(), SLICES);
        assert_eq!(make_braid(), BRAID);
    }

    fn bitwise(crc: u64, data: &[u8]) -> u64 {
        let mut c = !(crc as u32);
        for &b in data {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            }
        }
        u64::from(!c)
    }

    #[test]
    fn known_values() {
        assert_eq!(crc32(0, b""), 0);
        assert_eq!(crc32(0, b"123456789"), 0xcbf4_3926);
        assert_eq!(TABLE[1], 0x7707_3096);
        assert_eq!(TABLE[255], 0x2d02_ef8d);
    }

    #[test]
    fn slicing_matches_bitwise() {
        let data: Vec<u8> = (0..1000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        for n in [0, 1, 7, 8, 9, 15, 16, 17, 999, 1000] {
            for start in [0u64, 0xffff_ffff, 0x1234_5678_9abc_def0] {
                assert_eq!(
                    crc32(start, &data[..n]),
                    bitwise(start, &data[..n]),
                    "n={n} start={start:x}"
                );
            }
        }
    }

    #[test]
    fn combine_matches_concatenation() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 31 + 7) as u8).collect();
        for split in [0, 1, 8, 1234, 5000] {
            let (x, y) = data.split_at(split);
            assert_eq!(
                combine(crc32(0, x), crc32(0, y), y.len() as i64),
                crc32(0, &data)
            );
            assert_eq!(
                combine_op(crc32(0, x), crc32(0, y), combine_gen(y.len() as i64)),
                crc32(0, &data)
            );
        }
    }
}
