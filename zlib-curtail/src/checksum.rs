//! The CRC-32 (as in gzip, PNG and zip) and Adler-32 (as in zlib streams) checksums.

/// The largest prime below 2^16, which Adler-32 sums are reduced by.
const ADLER_BASE: u64 = 65521;

/// The CRC-32 of `data`.
///
/// ```
/// assert_eq!(zlib_curtail::crc32(b"123456789"), 0xcbf4_3926);
/// ```
pub fn crc32(data: &[u8]) -> u32 {
    Crc32::new().update(data).value()
}

/// The Adler-32 of `data`.
///
/// ```
/// assert_eq!(zlib_curtail::adler32(b"Wikipedia"), 0x11e6_0398);
/// ```
pub fn adler32(data: &[u8]) -> u32 {
    Adler32::new().update(data).value()
}

/// A CRC-32 computed over data that arrives in pieces.
///
/// ```
/// use zlib_curtail::Crc32;
/// let mut crc = Crc32::new();
/// crc.update(b"1234").update(b"56789");
/// assert_eq!(crc.value(), zlib_curtail::crc32(b"123456789"));
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Crc32 {
    value: u32,
    len: u64,
}

impl Crc32 {
    /// The CRC-32 of no data (0).
    pub fn new() -> Self {
        Crc32 { value: 0, len: 0 }
    }

    /// Continue from a CRC-32 already computed over `len` bytes. Lengths count modulo 2^64, as zlib's
    /// `z_off64_t` arithmetic does.
    pub fn from_value(value: u32, len: u64) -> Self {
        Crc32 { value, len }
    }

    /// Add `data` to the checksum.
    pub fn update(&mut self, data: &[u8]) -> &mut Self {
        self.value = zcore::crc32::crc32(u64::from(self.value), data) as u32;
        self.len = self.len.wrapping_add(data.len() as u64);
        self
    }

    /// The checksum of the data so far.
    pub fn value(&self) -> u32 {
        self.value
    }

    /// The number of bytes added so far.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether no data has been added.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Append another checksum's data: the result is the CRC-32 of this data followed by `other`'s,
    /// computed without the data.
    pub fn combine(&mut self, other: &Crc32) -> &mut Self {
        // The core takes a signed length, so a longer one is appended as several pieces: x^(8n) is the
        // product of x^(8·piece) over the pieces.
        let mut value = u64::from(self.value);
        let mut rest = other.len;
        while rest > i64::MAX as u64 {
            value = zcore::crc32::combine(value, 0, i64::MAX);
            rest -= i64::MAX as u64;
        }
        self.value = zcore::crc32::combine(value, u64::from(other.value), rest as i64) as u32;
        self.len = self.len.wrapping_add(other.len);
        self
    }
}

/// An Adler-32 computed over data that arrives in pieces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Adler32 {
    value: u32,
    len: u64,
}

impl Default for Adler32 {
    fn default() -> Self {
        Adler32::new()
    }
}

impl Adler32 {
    /// The Adler-32 of no data (1).
    pub fn new() -> Self {
        Adler32 { value: 1, len: 0 }
    }

    /// Continue from an Adler-32 already computed over `len` bytes. Lengths count modulo 2^64, as zlib's
    /// `z_off64_t` arithmetic does.
    pub fn from_value(value: u32, len: u64) -> Self {
        Adler32 { value, len }
    }

    /// Add `data` to the checksum.
    pub fn update(&mut self, data: &[u8]) -> &mut Self {
        self.value = zcore::adler32::adler32(u64::from(self.value), data) as u32;
        self.len = self.len.wrapping_add(data.len() as u64);
        self
    }

    /// The checksum of the data so far.
    pub fn value(&self) -> u32 {
        self.value
    }

    /// The number of bytes added so far.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether no data has been added.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Append another checksum's data, computed without the data.
    pub fn combine(&mut self, other: &Adler32) -> &mut Self {
        // The result depends on the length only modulo the Adler-32 base, which keeps it in i64 range.
        self.value = zcore::adler32::combine(
            u64::from(self.value),
            u64::from(other.value),
            (other.len % ADLER_BASE) as i64,
        ) as u32;
        self.len = self.len.wrapping_add(other.len);
        self
    }
}
