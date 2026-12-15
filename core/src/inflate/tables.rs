//! Huffman decoding tables for inflate.
//!
//! A code set is decoded with a root table indexed by the next `root` input bits (low bit first, as
//! deflate stores codes), and sub-tables for codes longer than `root`. Entry counts are part of the
//! interface (`inflateCodesUsed` reports how many a dynamic block's tables take), so the sizes follow
//! zlib's rules: the root width is clamped to the longest code (and raised to the shortest), and each
//! sub-table is as wide as the longer codes that share its prefix need.

/// The most bits in a deflate code.
pub const MAXBITS: usize = 15;
/// The largest lit/len and distance tables (zlib's `enough` for 286 symbols with root 9, 30 with
/// root 6, 15-bit codes).
pub const ENOUGH_LENS: usize = 852;
pub const ENOUGH_DISTS: usize = 592;
pub const ENOUGH: usize = ENOUGH_LENS + ENOUGH_DISTS;

/// What a table entry decodes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A literal byte, or a code-length symbol (0..18).
    Literal(u16),
    /// A length or distance base and its count of extra bits.
    Base {
        base: u16,
        extra: u8,
    },
    EndOfBlock,
    /// A symbol the format doesn't allow, or the part of an incomplete code no symbol uses.
    Invalid,
    /// Look the next `bits` bits up in the sub-table at `offset` (from the table's start).
    Link {
        bits: u8,
        offset: u16,
    },
}

/// A table entry: the bits it takes from the input, and what they mean. Packed into 4 bytes (the
/// tables are most of an inflate state, which has to fit the size of zlib's).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub bits: u8,
    tag: u8,
    val: u16,
}

const LINK_MAX: u8 = 0x0f;
const BASE: u8 = 0x10;
const END: u8 = 0x20;
const INVALID: u8 = 0x40;

impl Entry {
    pub const INVALID: Entry = Entry {
        bits: 1,
        tag: INVALID,
        val: 0,
    };
    /// All bits zero: what a table holds before it is built (every table is built before it is read).
    /// Filling a table with it is a plain memset.
    pub const ZERO: Entry = Entry {
        bits: 0,
        tag: 0,
        val: 0,
    };

    pub const fn new(bits: u8, kind: Kind) -> Entry {
        let (tag, val) = match kind {
            Kind::Literal(v) => (0, v),
            Kind::Link { bits, offset } => (bits, offset),
            Kind::Base { base, extra } => (BASE | extra, base),
            Kind::EndOfBlock => (END, 0),
            Kind::Invalid => (INVALID, 0),
        };
        Entry { bits, tag, val }
    }

    /// Tested in zlib's order (inflate_fast's `op` tests): literals, then bases, the two kinds the
    /// fast loop meets most, so each takes one test.
    #[inline(always)]
    pub const fn kind(self) -> Kind {
        let t = self.tag;
        if t == 0 {
            Kind::Literal(self.val)
        } else if t & BASE != 0 {
            Kind::Base {
                base: self.val,
                extra: t & 0x0f,
            }
        } else if t <= LINK_MAX {
            Kind::Link {
                bits: t,
                offset: self.val,
            }
        } else if t == END {
            Kind::EndOfBlock
        } else {
            Kind::Invalid
        }
    }

    /// The symbol of a code-length code (0..18). A table with no codes decodes every code as length 0,
    /// which the code lengths then fail on.
    pub const fn code_length(self) -> u16 {
        match self.kind() {
            Kind::Literal(s) => s,
            _ => 0,
        }
    }
}

impl Entry {
    /// The literal byte this entry decodes to, if it is one (the decoders' most common case, tested
    /// before the full [`Entry::kind`]).
    #[inline(always)]
    pub const fn literal(self) -> Option<u8> {
        if self.tag == 0 {
            Some(self.val as u8)
        } else {
            None
        }
    }
}

impl core::fmt::Debug for Entry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}:{:?}", self.bits, self.kind())
    }
}

/// The code sets a deflate stream defines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeSet {
    /// The code-length code of a dynamic block header (symbols 0..18).
    CodeLengths,
    /// Literals, end of block and lengths (symbols 0..287).
    Lengths,
    /// Distances (symbols 0..31).
    Distances,
}

/// Length symbols 257..287: base length and extra bits. 286 and 287 are not valid.
const LENGTH: [(u16, u8); 31] = [
    (3, 0),
    (4, 0),
    (5, 0),
    (6, 0),
    (7, 0),
    (8, 0),
    (9, 0),
    (10, 0),
    (11, 1),
    (13, 1),
    (15, 1),
    (17, 1),
    (19, 2),
    (23, 2),
    (27, 2),
    (31, 2),
    (35, 3),
    (43, 3),
    (51, 3),
    (59, 3),
    (67, 4),
    (83, 4),
    (99, 4),
    (115, 4),
    (131, 5),
    (163, 5),
    (195, 5),
    (227, 5),
    (258, 0),
    (0, 0),
    (0, 0),
];

/// Distance symbols 0..31: base distance and extra bits. 30 and 31 are not valid.
const DISTANCE: [(u16, u8); 32] = [
    (1, 0),
    (2, 0),
    (3, 0),
    (4, 0),
    (5, 1),
    (7, 1),
    (9, 2),
    (13, 2),
    (17, 3),
    (25, 3),
    (33, 4),
    (49, 4),
    (65, 5),
    (97, 5),
    (129, 6),
    (193, 6),
    (257, 7),
    (385, 7),
    (513, 8),
    (769, 8),
    (1025, 9),
    (1537, 9),
    (2049, 10),
    (3073, 10),
    (4097, 11),
    (6145, 11),
    (8193, 12),
    (12289, 12),
    (16385, 13),
    (24577, 13),
    (0, 0),
    (0, 0),
];

impl CodeSet {
    fn kind(self, symbol: u16) -> Kind {
        let s = usize::from(symbol);
        match self {
            CodeSet::CodeLengths => Kind::Literal(symbol),
            CodeSet::Lengths => match s {
                0..=255 => Kind::Literal(symbol),
                256 => Kind::EndOfBlock,
                257..=285 => {
                    let (base, extra) = LENGTH[s - 257];
                    Kind::Base { base, extra }
                }
                _ => Kind::Invalid,
            },
            CodeSet::Distances => match s {
                0..=29 => {
                    let (base, extra) = DISTANCE[s];
                    Kind::Base { base, extra }
                }
                _ => Kind::Invalid,
            },
        }
    }

    /// The most entries this set's tables may take.
    fn limit(self) -> usize {
        match self {
            CodeSet::CodeLengths => usize::MAX,
            CodeSet::Lengths => ENOUGH_LENS,
            CodeSet::Distances => ENOUGH_DISTS,
        }
    }
}

/// A built table: its root width and how many entries it took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Built {
    pub root: u32,
    pub used: usize,
}

/// Why lengths make no table: over-subscribed, incomplete (allowed only for a single 1-bit code,
/// and never for the code-length code), or too large for the set's space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadLengths;

/// Build the table for `lens` (one length per symbol, 0 = unused, each at most 15) into the front of
/// `table`, with a root of `root` bits (adjusted to the lengths, as the result says).
pub fn build(
    set: CodeSet,
    lens: &[u16],
    root: u32,
    table: &mut [Entry],
) -> Result<Built, BadLengths> {
    let mut count = [0usize; MAXBITS + 1];
    for &len in lens {
        count[usize::from(len)] += 1;
    }
    let Some(max) = (1..=MAXBITS).rev().find(|&l| count[l] != 0) else {
        // No codes at all: a table that makes any decoding fail.
        table[..2].fill(Entry::INVALID);
        return Ok(Built { root: 1, used: 2 });
    };
    let min = (1..=max).find(|&l| count[l] != 0).unwrap_or(max);
    let root = (root as usize).min(max).max(min);

    // The code space left after each length: over-subscribed if it goes negative; incomplete if any
    // is left, which is allowed only for a lone 1-bit code of a lit/len or distance set.
    let mut space: i64 = 1;
    for &n in &count[1..] {
        space = 2 * space - n as i64;
        if space < 0 {
            return Err(BadLengths);
        }
    }
    if space > 0 && (set == CodeSet::CodeLengths || max != 1) {
        return Err(BadLengths);
    }

    // Symbols in canonical order (by length, then by symbol), by a counting sort.
    let mut start = [0usize; MAXBITS + 2];
    for l in 1..=MAXBITS {
        start[l + 1] = start[l] + count[l];
    }
    let mut sorted = [0u16; 320];
    for (symbol, &len) in lens.iter().enumerate() {
        if len != 0 {
            sorted[start[usize::from(len)]] = symbol as u16;
            start[usize::from(len)] += 1;
        }
    }
    let symbols = sorted[..start[MAXBITS]]
        .iter()
        .map(|&s| (usize::from(lens[usize::from(s)]), s));

    let root_size = 1usize << root;
    let mut used = root_size;
    if used > set.limit() {
        return Err(BadLengths);
    }
    // Codes not yet placed, per length: they decide each new sub-table's width.
    let mut remaining = count;
    let mut code = 0usize; // canonical code of the current symbol, most significant bit first
    let mut prev_len = min;
    let mut sub: Option<(usize, usize, usize)> = None; // (prefix, offset, width) of the open sub-table

    for (len, symbol) in symbols {
        code <<= len - prev_len;
        prev_len = len;
        let rev = reverse(code, len); // as the bits arrive
        let kind = set.kind(symbol);
        if len <= root {
            let entry = Entry::new(len as u8, kind);
            for i in (rev..root_size).step_by(1 << len) {
                table[i] = entry;
            }
        } else {
            let prefix = rev & (root_size - 1);
            if sub.is_none_or(|(p, _, _)| p != prefix) {
                // A new sub-table for this root prefix: wide enough for the codes that follow it.
                let mut width = len - root;
                let mut left = 1i64 << width;
                while width + root < max {
                    left -= remaining[width + root] as i64;
                    if left <= 0 {
                        break;
                    }
                    width += 1;
                    left <<= 1;
                }
                let offset = used;
                used += 1 << width;
                if used > set.limit() {
                    return Err(BadLengths);
                }
                table[prefix] = Entry::new(
                    root as u8,
                    Kind::Link {
                        bits: width as u8,
                        offset: offset as u16,
                    },
                );
                sub = Some((prefix, offset, width));
            }
            let (_, offset, width) = sub.expect("opened above");
            let entry = Entry::new((len - root) as u8, kind);
            for i in ((rev >> root)..1 << width).step_by(1 << (len - root)) {
                table[offset + i] = entry;
            }
        }
        remaining[len] -= 1;
        code += 1;
    }
    if space > 0 {
        // A lone 1-bit code: the other half of the root table decodes to an error.
        table[1] = Entry::INVALID;
    }
    Ok(Built {
        root: root as u32,
        used,
    })
}

/// The low `len` bits of `code` in reverse order.
fn reverse(code: usize, len: usize) -> usize {
    code.reverse_bits() >> (usize::BITS as usize - len)
}

/// The fixed lit/len and distance tables of block type 1 (RFC 1951 §3.2.6), built once.
pub fn fixed() -> &'static ([Entry; 512], [Entry; 32]) {
    static FIXED: std::sync::OnceLock<([Entry; 512], [Entry; 32])> = std::sync::OnceLock::new();
    FIXED.get_or_init(|| {
        let mut lens = [0u16; 288];
        lens[..144].fill(8);
        lens[144..256].fill(9);
        lens[256..280].fill(7);
        lens[280..].fill(8);
        let mut lit = [Entry::INVALID; 512];
        let built =
            build(CodeSet::Lengths, &lens, 9, &mut lit).expect("the fixed lengths are complete");
        assert_eq!(built, Built { root: 9, used: 512 });
        let mut dist = [Entry::INVALID; 32];
        let built = build(CodeSet::Distances, &[5u16; 32], 5, &mut dist)
            .expect("the fixed distances are complete");
        assert_eq!(built, Built { root: 5, used: 32 });
        (lit, dist)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Vec<Entry> {
        vec![Entry::INVALID; ENOUGH]
    }

    #[test]
    fn entries_print_bits_and_kind() {
        assert_eq!(
            format!("{:?}", Entry::new(7, Kind::Literal(97))),
            "7:Literal(97)"
        );
    }

    #[test]
    fn entries_are_four_bytes_and_round_trip() {
        assert_eq!(core::mem::size_of::<Entry>(), 4);
        for kind in [
            Kind::Literal(255),
            Kind::Link {
                bits: 15,
                offset: 851,
            },
            Kind::Base {
                base: 24577,
                extra: 13,
            },
            Kind::Base { base: 3, extra: 0 },
            Kind::EndOfBlock,
            Kind::Invalid,
        ] {
            assert_eq!(Entry::new(7, kind).kind(), kind);
        }
    }

    #[test]
    fn fixed_tables() {
        let (lit, dist) = fixed();
        // 'a' (0x61) is the 8-bit code 0x30 + 0x61 = 0x91, sent low bit first.
        assert_eq!(lit[reverse(0x91, 8)], Entry::new(8, Kind::Literal(0x61)));
        assert_eq!(lit[0], Entry::new(7, Kind::EndOfBlock));
        assert_eq!(dist[reverse(30, 5)], Entry::new(5, Kind::Invalid));
        assert_eq!(dist[0], Entry::new(5, Kind::Base { base: 1, extra: 0 }));
    }

    #[test]
    fn root_follows_the_lengths() {
        let mut t = table();
        // Two 1-bit codes: root shrinks to 1, two entries.
        assert_eq!(
            build(CodeSet::Distances, &[1, 1], 6, &mut t),
            Ok(Built { root: 1, used: 2 })
        );
        // No codes: two invalid entries.
        assert_eq!(
            build(CodeSet::Distances, &[0; 30], 6, &mut t),
            Ok(Built { root: 1, used: 2 })
        );
        // A lone 1-bit distance code is allowed; its other half is invalid.
        assert_eq!(
            build(CodeSet::Distances, &[0, 1], 6, &mut t),
            Ok(Built { root: 1, used: 2 })
        );
        assert_eq!(t[1], Entry::INVALID);
        // ... but not for the code-length code, and nothing else incomplete is.
        assert_eq!(
            build(CodeSet::CodeLengths, &[1], 7, &mut t),
            Err(BadLengths)
        );
        assert_eq!(
            build(CodeSet::Distances, &[2, 2, 2], 6, &mut t),
            Err(BadLengths)
        );
        assert_eq!(
            build(CodeSet::Distances, &[1, 1, 1], 6, &mut t),
            Err(BadLengths)
        );
    }

    #[test]
    fn worst_case_sizes_reach_enough() {
        // The length sets zlib's examples/enough.c gives for the largest tables.
        let mut ll: Vec<u16> = vec![1, 2, 3];
        for (len, n) in [(10, 1), (11, 229), (12, 49), (13, 1), (14, 1), (15, 2)] {
            ll.extend(std::iter::repeat_n(len, n));
        }
        let mut t = table();
        assert_eq!(
            build(CodeSet::Lengths, &ll, 9, &mut t),
            Ok(Built {
                root: 9,
                used: ENOUGH_LENS
            })
        );
        let mut dl: Vec<u16> = vec![1, 2, 3, 4];
        for (len, n) in [
            (7, 1),
            (8, 9),
            (9, 9),
            (10, 1),
            (11, 1),
            (12, 1),
            (13, 1),
            (14, 1),
            (15, 2),
        ] {
            dl.extend(std::iter::repeat_n(len, n));
        }
        assert_eq!(
            build(CodeSet::Distances, &dl, 6, &mut t),
            Ok(Built {
                root: 6,
                used: ENOUGH_DISTS
            })
        );
    }

    /// Every entry the tables are built from reads back as the kind it was made with.
    #[test]
    fn entry_kinds_read_back() {
        let mut kinds = vec![Kind::EndOfBlock, Kind::Invalid];
        for v in [0, 1, 18, 127, 255] {
            kinds.push(Kind::Literal(v));
        }
        for bits in 1..=LINK_MAX {
            for offset in [0, 1, 511, ENOUGH as u16 - 1] {
                kinds.push(Kind::Link { bits, offset });
            }
        }
        for extra in 0..=13 {
            for base in [0, 1, 3, 258, 32769] {
                kinds.push(Kind::Base { base, extra });
            }
        }
        for kind in kinds {
            assert_eq!(Entry::new(7, kind).kind(), kind, "{kind:?}");
        }
        assert_eq!(Entry::INVALID.kind(), Kind::Invalid);
        assert_eq!(Entry::ZERO.kind(), Kind::Literal(0));
    }
}
