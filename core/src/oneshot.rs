//! One-call compression and decompression of a buffer (zlib's compress.c and uncompr.c).

use crate::alloc::Heap;
use crate::deflate::{Config, Deflate};
use crate::inflate::Inflate;
use crate::stream::{Fields, Flush, Io, Ret};

/// Compress `src` into `dest` as a zlib stream at `level`: the result and the bytes written.
pub fn compress(dest: &mut [u8], src: &[u8], level: i32) -> (Ret, usize) {
    compress_in_windows(dest, src, level, u32::MAX as usize)
}

/// As [`compress`], handing deflate at most `window` bytes of input and of output space per call,
/// with `Flush::None` until the last of the input, as compress2 does with a window of (uInt)-1. At
/// level 0 the windows decide where stored blocks end, so they matter past 4 GiB.
fn compress_in_windows(dest: &mut [u8], src: &[u8], level: i32, window: usize) -> (Ret, usize) {
    let mut f = Fields::default();
    let Ok(config) = Config::new(level, 8, 15, 8, 0) else {
        return (Ret::StreamError, 0);
    };
    let Some(mut d) = Deflate::new(Heap, config, &mut f) else {
        return (Ret::MemError, 0);
    };
    let (mut in_at, mut in_end, mut out_at, mut out_end) = (0, 0, 0, 0);
    // Out of room, deflate says Ok, then BufError once nothing more fits.
    let ret = loop {
        if out_at == out_end {
            out_end += window.min(dest.len() - out_end);
        }
        if in_at == in_end {
            in_end += window.min(src.len() - in_end);
        }
        let flush = if in_end < src.len() {
            Flush::None
        } else {
            Flush::Finish
        };
        let mut io = Io::new(&src[in_at..in_end], &mut dest[out_at..out_end]);
        let r = d.deflate(&mut io, &mut f, flush, None);
        in_at += io.consumed;
        out_at += io.produced;
        if r != Ret::Ok {
            break r;
        }
    };
    (
        if ret == Ret::StreamEnd { Ret::Ok } else { ret },
        f.total_out as usize,
    )
}

/// zlib's compressBound.
pub fn compress_bound(len: u64) -> u64 {
    crate::deflate::bound_terms(len).saturating_add(13)
}

/// What uncompress2 reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uncompressed {
    pub ret: Ret,
    /// Bytes written to `dest`.
    pub written: usize,
    /// Bytes of the source used.
    pub used: usize,
}

/// Decompress the zlib stream in `src` into `dest`. A stream that stops with all of `src` used is
/// incomplete; one that stops with input left needs more room in `dest`.
pub fn uncompress(dest: &mut [u8], src: &[u8]) -> Uncompressed {
    let mut f = Fields::default();
    // Inflate::new only refuses a bad windowBits; the window is allocated, and a failure reported, by inflate.
    let mut inf = Inflate::new(Heap, 15, &mut f).expect("zlib with a 32 KiB window");
    let mut io = Io::new(src, dest);
    let ret = loop {
        match inf.inflate(&mut io, &mut f, Flush::None, None) {
            Ret::Ok => continue,
            r => break r,
        }
    };
    let used = io.consumed;
    let ret = match ret {
        Ret::StreamEnd => Ret::Ok,
        Ret::NeedDict => Ret::DataError,
        Ret::BufError if used == src.len() => Ret::DataError,
        r => r,
    };
    Uncompressed {
        ret,
        written: f.total_out as usize,
        used,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// uncompress2's 4 GiB windows, which the C coverage gate excludes as impractical (uncompr.c 59, 63):
    /// the expected results come from zlib 1.3.1 built with the window at 700 bytes, and match zlib 1.4's
    /// except for an empty dest, where 1.4 reports a valid stream that has output as Z_BUF_ERROR. The
    /// port inflates in one pass, and must give the same result, length and input used as zlib in windows.
    #[test]
    fn uncompress_gives_what_zlib_gives_in_windows() {
        let mut x: u64 = 7;
        let data: Vec<u8> = (0..50_000)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                b"abcdefgh\n"[((x >> 16) % 9) as usize]
            })
            .collect();
        let mut z = vec![0u8; compress_bound(data.len() as u64) as usize];
        let (r, zl) = compress(&mut z, &data, 6);
        assert_eq!((r, zl), (Ret::Ok, 23_710));
        let mut back = vec![0u8; data.len()];
        // (dest length, source length) -> zlib's result, *destLen and *sourceLen.
        let cases: [(usize, usize, Ret, usize, usize); 7] = [
            (50_000, zl, Ret::Ok, 50_000, 23_710),
            (49_999, zl, Ret::BufError, 49_999, 23_705),
            (700, zl, Ret::BufError, 700, 498),
            (50_000, zl - 10, Ret::DataError, 49_987, 23_700),
            (50_000, 1400, Ret::DataError, 2261, 1400),
            (0, zl, Ret::BufError, 0, 35),
            (0, 5, Ret::DataError, 0, 5),
        ];
        for (dest, src, ret, written, used) in cases {
            assert_eq!(
                uncompress(&mut back[..dest], &z[..src]),
                Uncompressed { ret, written, used },
                "dest {dest}, source {src}"
            );
        }
    }

    #[test]
    fn round_trip_and_short_buffers() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i * i % 251) as u8).collect();
        let mut z = vec![0u8; compress_bound(data.len() as u64) as usize];
        let (r, n) = compress(&mut z, &data, 6);
        assert_eq!(r, Ret::Ok);
        let z = &z[..n];
        let mut back = vec![0u8; data.len()];
        assert_eq!(
            uncompress(&mut back, z),
            Uncompressed {
                ret: Ret::Ok,
                written: data.len(),
                used: n
            }
        );
        assert_eq!(back, data);
        // Too small an output, a cut stream, a probe of an empty dest.
        assert_eq!(uncompress(&mut back[..10], z).ret, Ret::BufError);
        // Output complete, trailer cut: the input ran out, so the stream is incomplete (zlib 1.4).
        assert_eq!(
            uncompress(&mut back, &z[..n - 1]),
            Uncompressed {
                ret: Ret::DataError,
                written: data.len(),
                used: n - 1
            }
        );
        assert_eq!(uncompress(&mut back, &z[..n / 2]).ret, Ret::DataError);
        // An empty dest: inflate stops at the first byte of output, before the end of the input, so the
        // stream needs more room (zlib 1.4 gives these for the same calls).
        for src in [z, &z[..5]] {
            assert_eq!(
                uncompress(&mut [], src),
                Uncompressed {
                    ret: Ret::BufError,
                    written: 0,
                    used: 4
                }
            );
        }
        assert_eq!(compress(&mut [0u8; 4], &data, 6).0, Ret::BufError);
        assert_eq!(compress(&mut [0u8; 4], &data, 10).0, Ret::StreamError);
        let (_, n) = compress(&mut z.to_vec(), &[], 6);
        let mut empty = vec![0u8; 16];
        let (_, n2) = compress(&mut empty, &[], 6);
        assert_eq!(n, n2);
        assert_eq!(uncompress(&mut [], &empty[..n2]).ret, Ret::Ok);
    }

    #[test]
    fn compress_hands_deflate_windows_as_compress2_does() {
        // zlib 1.3.1's compress2 loop with `max` = the window in place of (uInt)-1: the length and
        // CRC-32 of its output. Level 0's stored blocks depend on the windows; the other levels don't.
        let expected: [(usize, usize, i32, usize, u64); 16] = [
            (1000, 150_000, 0, 150_031, 0x7540ede0),
            (1000, 150_000, 1, 1462, 0x7c196586),
            (1000, 150_000, 6, 903, 0x27dc2184),
            (1000, 150_000, 9, 903, 0xd7f6c214),
            (70_000, 300_000, 0, 300_036, 0xd9ef1934),
            (70_000, 300_000, 1, 2571, 0xe539eb54),
            (70_000, 300_000, 6, 1483, 0x6bfb0385),
            (70_000, 300_000, 9, 1483, 0x490e35bf),
            (200_000, 1_000_000, 0, 1_000_086, 0x5e8028ea),
            (200_000, 1_000_000, 1, 7758, 0x442e0037),
            (200_000, 1_000_000, 6, 4196, 0x04019236),
            (200_000, 1_000_000, 9, 4196, 0x3a8fde24),
            (u32::MAX as usize, 300_000, 0, 300_031, 0x6816f6f2),
            (u32::MAX as usize, 300_000, 1, 2571, 0xe539eb54),
            (u32::MAX as usize, 300_000, 6, 1483, 0x6bfb0385),
            (u32::MAX as usize, 300_000, 9, 1483, 0x490e35bf),
        ];
        for (window, n, level, len, crc) in expected {
            let data: Vec<u8> = (0..n as u64).map(|i| (i * i % 251) as u8).collect();
            let mut z = vec![0u8; compress_bound(n as u64) as usize];
            let (r, got) = compress_in_windows(&mut z, &data, level, window);
            assert_eq!(
                (r, got, crate::crc32::crc32(0, &z[..got])),
                (Ret::Ok, len, crc),
                "window {window}, {n} bytes, level {level}"
            );
        }
    }
}
