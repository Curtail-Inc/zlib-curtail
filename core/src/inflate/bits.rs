//! The bit buffer inflate and inflateBack read through: input bits not yet used, low bit next.

/// `bits` bits of input not yet used in `hold`, low bit next; the bits above them are zero.
#[derive(Clone, Copy, Default)]
pub(super) struct BitBuf {
    pub hold: u64,
    pub bits: u32,
}

impl BitBuf {
    /// Add a byte above the bits held.
    #[inline(always)]
    pub fn push(&mut self, byte: u8) {
        self.hold += u64::from(byte) << self.bits;
        self.bits += 8;
    }

    /// Have at least `n` bits, pushing bytes from `next` until then; false if it runs out first.
    #[inline(always)]
    pub fn need(&mut self, n: u32, mut next: impl FnMut() -> Option<u8>) -> bool {
        while self.bits < n {
            match next() {
                Some(byte) => self.push(byte),
                None => return false,
            }
        }
        true
    }

    /// The low `n` bits (`n` < 32).
    #[inline(always)]
    pub fn peek(&self, n: u32) -> u32 {
        (self.hold as u32) & ((1 << n) - 1)
    }

    #[inline(always)]
    pub fn drop(&mut self, n: u32) {
        self.hold >>= n;
        self.bits -= n;
    }

    /// The low `n` bits, dropped.
    #[inline(always)]
    pub fn take(&mut self, n: u32) -> u32 {
        let v = self.peek(n);
        self.drop(n);
        v
    }

    pub fn clear(&mut self) {
        *self = BitBuf::default();
    }
}
