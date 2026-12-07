//! Huffman trees for a block: symbol counts, zlib's tree construction (whose tie-breaking decides the
//! code lengths, and so the output), the choice among stored, fixed and dynamic blocks, and their
//! emission.

use super::bits::Pending;

pub const LITERALS: usize = 256;
pub const END_BLOCK: usize = 256;
pub const LENGTH_CODES: usize = 29;
pub const L_CODES: usize = LITERALS + 1 + LENGTH_CODES;
pub const D_CODES: usize = 30;
pub const BL_CODES: usize = 19;
const HEAP_SIZE: usize = 2 * L_CODES + 1;
const MAX_BITS: usize = 15;
const MAX_BL_BITS: usize = 7;
const REP_3_6: usize = 16;
const REPZ_3_10: usize = 17;
const REPZ_11_138: usize = 18;

const EXTRA_LBITS: [u8; LENGTH_CODES] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const EXTRA_DBITS: [u8; D_CODES] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const EXTRA_BLBITS: [u8; BL_CODES] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 7];
const BL_ORDER: [u8; BL_CODES] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

pub const Z_BINARY: i32 = 0;
pub const Z_TEXT: i32 = 1;
pub const Z_UNKNOWN: i32 = 2;

const fn reverse(code: u32, len: u32) -> u16 {
    (code.reverse_bits() >> (32 - len)) as u16
}

/// Canonical codes for the lengths `len[..=max_code]`, given how many codes have each length.
const fn canonical(len: &[u16], max_code: usize, count: &[u16; MAX_BITS + 1], code: &mut [u16]) {
    let mut next = [0u32; MAX_BITS + 1];
    let mut c = 0u32;
    let mut bits = 1;
    while bits <= MAX_BITS {
        c = (c + count[bits - 1] as u32) << 1;
        next[bits] = c;
        bits += 1;
    }
    let mut n = 0;
    while n <= max_code {
        let l = len[n] as usize;
        if l != 0 {
            code[n] = reverse(next[l], l as u32);
            next[l] += 1;
        }
        n += 1;
    }
}

/// The fixed codes and the length and distance code mappings.
struct Static {
    lit_len: [u16; L_CODES + 2],
    lit_code: [u16; L_CODES + 2],
    dist_len: [u16; D_CODES],
    dist_code: [u16; D_CODES],
    /// Match length - 3 to its length code (0..29).
    length_code: [u8; 256],
    /// Distance - 1 to its code: `[d]` below 256, `[256 + (d >> 7)]` from 256 on.
    dist_index: [u8; 512],
    base_length: [u8; LENGTH_CODES],
    base_dist: [u16; D_CODES],
}

const fn make_static() -> Static {
    let mut s = Static {
        lit_len: [0; L_CODES + 2],
        lit_code: [0; L_CODES + 2],
        dist_len: [5; D_CODES],
        dist_code: [0; D_CODES],
        length_code: [0; 256],
        dist_index: [0; 512],
        base_length: [0; LENGTH_CODES],
        base_dist: [0; D_CODES],
    };
    let mut length = 0;
    let mut code = 0;
    while code < LENGTH_CODES - 1 {
        s.base_length[code] = length as u8;
        let mut n = 0;
        while n < 1 << EXTRA_LBITS[code] {
            s.length_code[length] = code as u8;
            length += 1;
            n += 1;
        }
        code += 1;
    }
    // Length 258 has two encodings (code 284 with 5 extra bits, or 285); 285 is shorter.
    s.length_code[255] = code as u8;
    let mut dist = 0;
    code = 0;
    while code < 16 {
        s.base_dist[code] = dist as u16;
        let mut n = 0;
        while n < 1 << EXTRA_DBITS[code] {
            s.dist_index[dist] = code as u8;
            dist += 1;
            n += 1;
        }
        code += 1;
    }
    dist >>= 7;
    while code < D_CODES {
        s.base_dist[code] = (dist << 7) as u16;
        let mut n = 0;
        while n < 1 << (EXTRA_DBITS[code] - 7) {
            s.dist_index[256 + dist] = code as u8;
            dist += 1;
            n += 1;
        }
        code += 1;
    }
    let mut count = [0u16; MAX_BITS + 1];
    let mut n = 0;
    while n < L_CODES + 2 {
        let l = match n {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
        s.lit_len[n] = l;
        count[l as usize] += 1;
        n += 1;
    }
    // Codes 286 and 287 don't occur, but complete the fixed code.
    canonical(&s.lit_len, L_CODES + 1, &count, &mut s.lit_code);
    n = 0;
    while n < D_CODES {
        s.dist_code[n] = reverse(n as u32, 5);
        n += 1;
    }
    s
}

static STATIC: Static = make_static();

/// The distance code of `dist - 1`.
fn d_code(d: usize) -> usize {
    usize::from(if d < 256 {
        STATIC.dist_index[d]
    } else {
        STATIC.dist_index[256 + (d >> 7)]
    })
}

/// What a tree is for: its leaves, extra bits, fixed counterpart and longest code.
struct Kind {
    elems: usize,
    extra: &'static [u8],
    extra_base: usize,
    fixed_len: Option<&'static [u16]>,
    max_length: u16,
}

const LIT: Kind = Kind {
    elems: L_CODES,
    extra: &EXTRA_LBITS,
    extra_base: LITERALS + 1,
    fixed_len: Some(&STATIC.lit_len),
    max_length: MAX_BITS as u16,
};
const DIST: Kind = Kind {
    elems: D_CODES,
    extra: &EXTRA_DBITS,
    extra_base: 0,
    fixed_len: Some(&STATIC.dist_len),
    max_length: MAX_BITS as u16,
};
const BL: Kind = Kind {
    elems: BL_CODES,
    extra: &EXTRA_BLBITS,
    extra_base: 0,
    fixed_len: None,
    max_length: MAX_BL_BITS as u16,
};

/// A dynamic tree over `N` nodes (leaves, then the inner nodes the construction adds).
///
/// Each node has two numbers whose meaning changes as the block is ended, as in zlib (which keeps
/// the state, trees included, in one allocation of a fixed size this one has to fit in): `fc` is the
/// frequency until the codes are made, then the code; `dl` is the parent while the tree is built, then
/// the code length (a node's length is set after its parent's, from it).
#[derive(Clone, Debug)]
struct Tree<const N: usize> {
    fc: [u16; N],
    dl: [u16; N],
    /// The largest leaf with a code.
    max_code: usize,
}

impl<const N: usize> Tree<N> {
    const fn new() -> Self {
        Tree {
            fc: [0; N],
            dl: [0; N],
            max_code: 0,
        }
    }
}

/// The construction's work space, shared by the trees, and the block's sizes so far.
#[derive(Clone, Debug)]
struct Work {
    heap: [u16; HEAP_SIZE],
    heap_len: usize,
    heap_max: usize,
    depth: [u8; HEAP_SIZE],
    bl_count: [u16; MAX_BITS + 1],
    /// Bits of the block with its dynamic and its fixed codes (wrapping, as zlib's unsigned sums).
    opt_len: u64,
    static_len: u64,
}

/// One run of equal code lengths, as a dynamic block header sends it.
enum Run {
    /// `count` lengths `len`, each sent as itself.
    Each { len: usize, count: usize },
    /// `len` (unless it repeats the previous run's), then "repeat previous" for the rest.
    Repeat {
        len: usize,
        first: bool,
        count: usize,
    },
    /// 3..10 zeros.
    Zeros { count: usize },
    /// 11..138 zeros.
    ManyZeros { count: usize },
}

/// The runs of `len[..=max_code]`, with zlib's run limits.
fn runs(len: &[u16], max_code: usize, mut f: impl FnMut(Run)) {
    let mut prev = usize::MAX;
    let mut next = usize::from(len[0]);
    let mut count = 0;
    let (mut max_count, mut min_count) = if next == 0 { (138, 3) } else { (7, 4) };
    for n in 0..=max_code {
        let cur = next;
        next = if n < max_code {
            usize::from(len[n + 1])
        } else {
            usize::MAX
        };
        count += 1;
        if count < max_count && cur == next {
            continue;
        }
        f(if count < min_count {
            Run::Each { len: cur, count }
        } else if cur != 0 {
            Run::Repeat {
                len: cur,
                first: cur != prev,
                count,
            }
        } else if count <= 10 {
            Run::Zeros { count }
        } else {
            Run::ManyZeros { count }
        });
        count = 0;
        prev = cur;
        (max_count, min_count) = if next == 0 {
            (138, 3)
        } else if cur == next {
            (6, 3)
        } else {
            (7, 4)
        };
    }
}

/// A block's counts and trees.
#[derive(Clone, Debug)]
pub struct Trees {
    lit: Tree<HEAP_SIZE>,
    dist: Tree<{ 2 * D_CODES + 1 }>,
    bl: Tree<{ 2 * BL_CODES + 1 }>,
    w: Work,
}

impl Default for Trees {
    fn default() -> Self {
        let mut t = Trees {
            lit: Tree::new(),
            dist: Tree::new(),
            bl: Tree::new(),
            w: Work {
                heap: [0; HEAP_SIZE],
                heap_len: 0,
                heap_max: 0,
                depth: [0; HEAP_SIZE],
                bl_count: [0; MAX_BITS + 1],
                opt_len: 0,
                static_len: 0,
            },
        };
        t.new_block();
        t
    }
}

/// `tree[n]` sorts before `tree[m]`: less frequent, or as frequent and no deeper.
fn smaller(fc: &[u16], depth: &[u8], n: usize, m: usize) -> bool {
    fc[n] < fc[m] || (fc[n] == fc[m] && depth[n] <= depth[m])
}

/// Restore the heap property from `k` down.
fn sift_down(w: &mut Work, fc: &[u16], mut k: usize) {
    let v = usize::from(w.heap[k]);
    let mut j = k << 1;
    while j <= w.heap_len {
        if j < w.heap_len
            && smaller(
                fc,
                &w.depth,
                usize::from(w.heap[j + 1]),
                usize::from(w.heap[j]),
            )
        {
            j += 1;
        }
        if smaller(fc, &w.depth, v, usize::from(w.heap[j])) {
            break;
        }
        w.heap[k] = w.heap[j];
        k = j;
        j <<= 1;
    }
    w.heap[k] = v as u16;
}

/// Build the Huffman tree for the counts in `t.fc`, with zlib's ordering of equal weights and its
/// way of limiting code lengths; set the lengths and codes, and add the block's sizes to `w`.
fn build<const N: usize>(t: &mut Tree<N>, w: &mut Work, kind: &Kind) {
    w.heap_len = 0;
    w.heap_max = HEAP_SIZE;
    let mut max_code: isize = -1;
    for n in 0..kind.elems {
        if t.fc[n] != 0 {
            w.heap_len += 1;
            w.heap[w.heap_len] = n as u16;
            max_code = n as isize;
            w.depth[n] = 0;
        } else {
            t.dl[n] = 0;
        }
    }
    // A code needs two symbols at least: force one or two (they have no extra bits).
    while w.heap_len < 2 {
        let node = if max_code < 2 {
            max_code += 1;
            max_code as usize
        } else {
            0
        };
        w.heap_len += 1;
        w.heap[w.heap_len] = node as u16;
        t.fc[node] = 1;
        w.depth[node] = 0;
        w.opt_len = w.opt_len.wrapping_sub(1);
        if let Some(fixed) = kind.fixed_len {
            w.static_len = w.static_len.wrapping_sub(u64::from(fixed[node]));
        }
    }
    let max_code = max_code as usize;
    t.max_code = max_code;
    for n in (1..=w.heap_len / 2).rev() {
        sift_down(w, &t.fc, n);
    }
    // Combine the two least frequent nodes until one is left, keeping the removed ones in order of
    // frequency at the top of the heap array.
    let mut node = kind.elems;
    loop {
        let n = usize::from(w.heap[1]);
        w.heap[1] = w.heap[w.heap_len];
        w.heap_len -= 1;
        sift_down(w, &t.fc, 1);
        let m = usize::from(w.heap[1]);
        w.heap_max -= 1;
        w.heap[w.heap_max] = n as u16;
        w.heap_max -= 1;
        w.heap[w.heap_max] = m as u16;
        t.fc[node] = t.fc[n] + t.fc[m];
        w.depth[node] = w.depth[n].max(w.depth[m]).wrapping_add(1);
        t.dl[n] = node as u16;
        t.dl[m] = node as u16;
        w.heap[1] = node as u16;
        node += 1;
        sift_down(w, &t.fc, 1);
        if w.heap_len < 2 {
            break;
        }
    }
    w.heap_max -= 1;
    w.heap[w.heap_max] = w.heap[1];
    lengths(t, w, kind, max_code);
    canonical(&t.dl, max_code, &w.bl_count, &mut t.fc);
}

/// Code lengths from the tree's depths, limited to `kind.max_length`: zlib moves overlong leaves up
/// and then hands the lengths out again in order of frequency.
fn lengths<const N: usize>(t: &mut Tree<N>, w: &mut Work, kind: &Kind, max_code: usize) {
    let max = kind.max_length;
    w.bl_count = [0; MAX_BITS + 1];
    t.dl[usize::from(w.heap[w.heap_max])] = 0;
    let mut overflow = 0;
    for h in w.heap_max + 1..HEAP_SIZE {
        let n = usize::from(w.heap[h]);
        let mut bits = t.dl[usize::from(t.dl[n])] + 1;
        if bits > max {
            bits = max;
            overflow += 1;
        }
        t.dl[n] = bits;
        if n > max_code {
            continue;
        }
        w.bl_count[usize::from(bits)] += 1;
        let xbits = if n >= kind.extra_base {
            u64::from(kind.extra[n - kind.extra_base])
        } else {
            0
        };
        let f = u64::from(t.fc[n]);
        w.opt_len = w.opt_len.wrapping_add(f * (u64::from(bits) + xbits));
        if let Some(fixed) = kind.fixed_len {
            w.static_len = w.static_len.wrapping_add(f * (u64::from(fixed[n]) + xbits));
        }
    }
    if overflow == 0 {
        return;
    }
    let max = usize::from(max);
    while overflow > 0 {
        let mut bits = max - 1;
        while w.bl_count[bits] == 0 {
            bits -= 1;
        }
        w.bl_count[bits] -= 1;
        w.bl_count[bits + 1] += 2;
        w.bl_count[max] -= 1;
        overflow -= 2;
    }
    let mut h = HEAP_SIZE;
    for bits in (1..=max).rev() {
        let mut n = w.bl_count[bits];
        while n != 0 {
            h -= 1;
            let m = usize::from(w.heap[h]);
            if m > max_code {
                continue;
            }
            if usize::from(t.dl[m]) != bits {
                w.opt_len = w.opt_len.wrapping_add(
                    (bits as u64)
                        .wrapping_sub(u64::from(t.dl[m]))
                        .wrapping_mul(u64::from(t.fc[m])),
                );
                t.dl[m] = bits as u16;
            }
            n -= 1;
        }
    }
}

impl Trees {
    /// Start a block: no symbols yet but the end-of-block code.
    pub fn new_block(&mut self) {
        self.lit.fc[..L_CODES].fill(0);
        self.dist.fc[..D_CODES].fill(0);
        self.bl.fc[..BL_CODES].fill(0);
        self.lit.fc[END_BLOCK] = 1;
        self.w.opt_len = 0;
        self.w.static_len = 0;
    }

    /// Count a literal and add it to the block; true when the block is full.
    pub fn literal(&mut self, p: &mut Pending<impl crate::alloc::Buffer<u8>>, c: u8) -> bool {
        self.lit.fc[usize::from(c)] += 1;
        p.tally(0, c)
    }

    /// Count a match (`dist` 1..=32768, `len` 3..=258) and add it; true when the block is full.
    pub fn matched(
        &mut self,
        p: &mut Pending<impl crate::alloc::Buffer<u8>>,
        dist: usize,
        len: usize,
    ) -> bool {
        let lc = (len - 3) as u8;
        self.lit.fc[usize::from(STATIC.length_code[usize::from(lc)]) + LITERALS + 1] += 1;
        self.dist.fc[d_code(dist - 1)] += 1;
        p.tally(dist as u16, lc)
    }

    /// Binary or text, from the literals counted (zlib's `detect_data_type`).
    fn data_type(&self) -> i32 {
        // Bytes 0..6, 14..25, 28..31 mark binary data.
        const BLOCK: u32 = 0xf3ff_c07f;
        let f = &self.lit.fc;
        if (0..32).any(|n| BLOCK >> n & 1 == 1 && f[n] != 0) {
            return Z_BINARY;
        }
        if f[9] != 0 || f[10] != 0 || f[13] != 0 || f[32..LITERALS].iter().any(|&c| c != 0) {
            return Z_TEXT;
        }
        Z_BINARY
    }

    /// Count the code lengths' runs for the code-length code, build it, and return how many of its
    /// lengths are sent (at least 4).
    fn build_bl(&mut self) -> usize {
        let bl = &mut self.bl.fc;
        let mut count = |r: Run| match r {
            Run::Each { len, count } => bl[len] += count as u16,
            Run::Repeat { len, first, .. } => {
                if first {
                    bl[len] += 1;
                }
                bl[REP_3_6] += 1;
            }
            Run::Zeros { .. } => bl[REPZ_3_10] += 1,
            Run::ManyZeros { .. } => bl[REPZ_11_138] += 1,
        };
        runs(&self.lit.dl, self.lit.max_code, &mut count);
        runs(&self.dist.dl, self.dist.max_code, &mut count);
        build(&mut self.bl, &mut self.w, &BL);
        let mut last = BL_CODES - 1;
        while last >= 3 && self.bl.dl[usize::from(BL_ORDER[last])] == 0 {
            last -= 1;
        }
        self.w.opt_len = self
            .w
            .opt_len
            .wrapping_add(3 * (last as u64 + 1) + 5 + 5 + 4);
        last + 1
    }

    fn send_lengths<B: crate::alloc::Buffer<u8>>(
        &self,
        p: &mut Pending<B>,
        len: &[u16],
        max_code: usize,
    ) {
        let bl = &self.bl;
        let mut send = |c: usize, extra: Option<(usize, u32)>| {
            p.send(u32::from(bl.fc[c]), u32::from(bl.dl[c]));
            if let Some((v, n)) = extra {
                p.send(v as u32, n);
            }
        };
        runs(len, max_code, |r| match r {
            Run::Each { len, count } => (0..count).for_each(|_| send(len, None)),
            Run::Repeat { len, first, count } => {
                let mut count = count;
                if first {
                    send(len, None);
                    count -= 1;
                }
                send(REP_3_6, Some((count - 3, 2)));
            }
            Run::Zeros { count } => send(REPZ_3_10, Some((count - 3, 3))),
            Run::ManyZeros { count } => send(REPZ_11_138, Some((count - 11, 7))),
        });
    }

    /// The block's symbols with the given codes, then end-of-block.
    fn send_symbols<B: crate::alloc::Buffer<u8>>(
        p: &mut Pending<B>,
        lit: (&[u16], &[u16]),
        dist: (&[u16], &[u16]),
    ) {
        let (lcode, llen) = lit;
        let (dcode, dlen) = dist;
        for i in 0..p.symbols() {
            let (d, lc) = p.symbol(i);
            let lc = usize::from(lc);
            if d == 0 {
                p.send(u32::from(lcode[lc]), u32::from(llen[lc]));
                continue;
            }
            let code = usize::from(STATIC.length_code[lc]);
            p.send(
                u32::from(lcode[code + LITERALS + 1]),
                u32::from(llen[code + LITERALS + 1]),
            );
            let extra = u32::from(EXTRA_LBITS[code]);
            if extra != 0 {
                p.send((lc - usize::from(STATIC.base_length[code])) as u32, extra);
            }
            let d = usize::from(d) - 1;
            let code = d_code(d);
            p.send(u32::from(dcode[code]), u32::from(dlen[code]));
            let extra = u32::from(EXTRA_DBITS[code]);
            if extra != 0 {
                p.send((d - usize::from(STATIC.base_dist[code])) as u32, extra);
            }
        }
        p.send(u32::from(lcode[END_BLOCK]), u32::from(llen[END_BLOCK]));
    }

    /// End the block: as stored (`stored` is its data, when still in the window), with fixed codes,
    /// or with dynamic codes, whichever is smallest as zlib reckons it. Only the compressing levels
    /// (1 to 9) end blocks here: level 0 writes stored blocks itself (`Deflate::stored`).
    pub fn flush<B: crate::alloc::Buffer<u8>>(
        &mut self,
        p: &mut Pending<B>,
        stored: Option<&[u8]>,
        stored_len: u64,
        last: bool,
        fixed_only: bool,
        data_type: &mut i32,
    ) {
        if *data_type == Z_UNKNOWN {
            *data_type = self.data_type();
        }
        build(&mut self.lit, &mut self.w, &LIT);
        build(&mut self.dist, &mut self.w, &DIST);
        let bl_codes = self.build_bl();
        let static_lenb = self.w.static_len.wrapping_add(3 + 7) >> 3;
        let opt_lenb = match self.w.opt_len.wrapping_add(3 + 7) >> 3 {
            opt if static_lenb <= opt || fixed_only => static_lenb,
            opt => opt,
        };
        match stored {
            Some(data) if stored_len.wrapping_add(4) <= opt_lenb => stored_block(p, data, last),
            _ if static_lenb == opt_lenb => {
                p.send(2 + u32::from(last), 3);
                Self::send_symbols(
                    p,
                    (&STATIC.lit_code, &STATIC.lit_len),
                    (&STATIC.dist_code, &STATIC.dist_len),
                );
            }
            _ => {
                p.send(4 + u32::from(last), 3);
                let (lcodes, dcodes) = (self.lit.max_code + 1, self.dist.max_code + 1);
                p.send((lcodes - 257) as u32, 5);
                p.send((dcodes - 1) as u32, 5);
                p.send((bl_codes - 4) as u32, 4);
                for &i in &BL_ORDER[..bl_codes] {
                    p.send(u32::from(self.bl.dl[usize::from(i)]), 3);
                }
                self.send_lengths(p, &self.lit.dl, lcodes - 1);
                self.send_lengths(p, &self.dist.dl, dcodes - 1);
                Self::send_symbols(
                    p,
                    (&self.lit.fc, &self.lit.dl),
                    (&self.dist.fc, &self.dist.dl),
                );
            }
        }
        self.new_block();
        p.clear_symbols();
        if last {
            p.align();
        }
    }
}

/// A stored block of `data` (its header, then the bytes).
pub fn stored_block<B: crate::alloc::Buffer<u8>>(p: &mut Pending<B>, data: &[u8], last: bool) {
    p.send(u32::from(last), 3);
    p.align();
    let len = data.len() as u16;
    p.put_slice(&len.to_le_bytes());
    p.put_slice(&(!len).to_le_bytes());
    p.put_slice(data);
}

/// An empty fixed block, to let the decoder reach the data so far (Z_PARTIAL_FLUSH).
pub fn align_block<B: crate::alloc::Buffer<u8>>(p: &mut Pending<B>) {
    p.send(2, 3);
    p.send(
        u32::from(STATIC.lit_code[END_BLOCK]),
        u32::from(STATIC.lit_len[END_BLOCK]),
    );
    p.flush_bits();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_trees_built_at_run_time_equal_the_compiled_ones() {
        let s = make_static();
        assert_eq!(
            (s.lit_len, s.lit_code, s.dist_len, s.dist_code),
            (
                STATIC.lit_len,
                STATIC.lit_code,
                STATIC.dist_len,
                STATIC.dist_code
            )
        );
        assert_eq!(
            (s.length_code, s.dist_index, s.base_length, s.base_dist),
            (
                STATIC.length_code,
                STATIC.dist_index,
                STATIC.base_length,
                STATIC.base_dist
            )
        );
    }

    #[test]
    fn fixed_codes() {
        // RFC 1951 3.2.6: literal 0 is 00110000, 144 is 110010000, 256 is 0000000, 280 is 11000000.
        assert_eq!(
            (STATIC.lit_len[0], STATIC.lit_code[0]),
            (8, reverse(0b0011_0000, 8))
        );
        assert_eq!(
            (STATIC.lit_len[144], STATIC.lit_code[144]),
            (9, reverse(0b1_1001_0000, 9))
        );
        assert_eq!((STATIC.lit_len[256], STATIC.lit_code[256]), (7, 0));
        assert_eq!(
            (STATIC.lit_len[280], STATIC.lit_code[280]),
            (8, reverse(0b1100_0000, 8))
        );
        assert_eq!(STATIC.length_code[255], 28);
        assert_eq!(STATIC.length_code[254], 27);
        assert_eq!(d_code(0), 0);
        assert_eq!(d_code(32767), 29);
        assert_eq!(STATIC.base_dist[29], 24576);
    }

    #[test]
    fn lengths_are_limited() {
        // Fibonacci counts make a deep tree; the code-length code is limited to 7 bits.
        let mut t = Trees::default();
        let mut a: u16 = 1;
        let mut b: u16 = 1;
        for n in 0..BL_CODES {
            t.bl.fc[n] = a;
            (a, b) = (b, a + b);
        }
        build(&mut t.bl, &mut t.w, &BL);
        assert!(t.bl.dl[..BL_CODES].iter().all(|&l| (1..=7).contains(&l)));
        // Kraft: the code is complete.
        let kraft: u32 = t.bl.dl[..BL_CODES].iter().map(|&l| 1 << (7 - l)).sum();
        assert_eq!(kraft, 128);
    }
}
