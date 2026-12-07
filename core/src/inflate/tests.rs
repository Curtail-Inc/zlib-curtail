//! Unit tests of the inflate core on hand-built streams: the paths random streams rarely reach
//! (allocation failure, unusual headers and code-length codes, trailer errors).

use super::*;
use crate::alloc::{Heap, Limited};

/// Deflate bits, low bit first.
#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    n: usize,
}

impl Bits {
    fn put(&mut self, value: u32, count: usize) -> &mut Self {
        for i in 0..count {
            if self.n.is_multiple_of(8) {
                self.out.push(0);
            }
            *self.out.last_mut().unwrap() |=
                ((value.checked_shr(i as u32).unwrap_or(0) & 1) as u8) << (self.n % 8);
            self.n += 1;
        }
        self
    }
}

fn run<A: Alloc>(
    s: &mut Inflate<A>,
    input: &[u8],
    out: &mut [u8],
    flush: Flush,
) -> (Ret, usize, usize, Fields) {
    let mut f = Fields::default();
    let mut io = Io::new(input, out);
    let r = s.inflate(&mut io, &mut f, flush, None);
    (r, io.consumed, io.produced, f)
}

fn raw() -> Inflate<Heap> {
    Inflate::new(Heap, -15, &mut Fields::default()).unwrap()
}

#[test]
fn stored_block() {
    let mut s = raw();
    let mut out = [0u8; 16];
    let (r, used, made, f) = run(&mut s, b"\x01\x05\x00\xfa\xffhello", &mut out, Flush::None);
    assert_eq!((r, used, made), (Ret::StreamEnd, 10, 5));
    assert_eq!(&out[..5], b"hello");
    assert_eq!(f.total_out, 5);
}

#[test]
fn bad_parameters() {
    let mut f = Fields::default();
    assert!(Inflate::new(Heap, -16, &mut f).is_err());
    assert!(Inflate::new(Heap, 7, &mut f).is_err());
    assert!(Inflate::new(Heap, 48, &mut f).is_err());
    assert!(Inflate::new(Heap, 0, &mut f).is_ok());
    let mut s = raw();
    assert_eq!(s.reset2(-16, &mut f), Err(BadParams));
    assert_eq!(s.prime(17, 0), Err(BadParams));
    assert_eq!(s.prime(16, 0), Ok(()));
    assert_eq!(s.prime(16, 0), Ok(()));
    assert_eq!(s.prime(1, 0), Err(BadParams));
    // A zlib stream takes a dictionary only when it asks for one.
    let mut z = Inflate::new(Heap, 15, &mut f).unwrap();
    assert_eq!(z.set_dictionary(b"abc"), Ret::StreamError);
    assert_eq!(z.want_header(), Err(BadParams));
}

#[test]
fn out_of_memory() {
    // A stored block split over two calls needs a window; the allocator refuses it.
    let mut s = Inflate::new(Limited { left: 0 }, -15, &mut Fields::default()).unwrap();
    let mut out = [0u8; 16];
    let (r, _, made, _) = run(&mut s, b"\x01\x05\x00\xfa\xffhel", &mut out, Flush::None);
    assert_eq!((r, made), (Ret::MemError, 3));
    // From then on, every call fails at once.
    let (r, used, made, _) = run(&mut s, b"lo", &mut out, Flush::None);
    assert_eq!((r, used, made), (Ret::MemError, 0, 0));
    // A dictionary needs the window too.
    let mut s = Inflate::new(Limited { left: 0 }, -15, &mut Fields::default()).unwrap();
    assert_eq!(s.set_dictionary(b"dict"), Ret::MemError);
    // With one allocation allowed, the dictionary goes in and is used.
    let mut s = Inflate::new(Limited { left: 1 }, -15, &mut Fields::default()).unwrap();
    assert_eq!(s.set_dictionary(b"dict"), Ret::Ok);
    assert_eq!(s.dictionary_len(), 4);
    let mut d = [0u8; 4];
    s.copy_dictionary(&mut d);
    assert_eq!(&d, b"dict");
    // A copy needs its own window.
    assert!(s.try_clone(Limited { left: 0 }).is_none());
    assert!(s.try_clone(Limited { left: 1 }).is_some());
}

#[test]
fn gzip_with_automatic_window_and_trailer_errors() {
    // An empty gzip member: header, empty fixed block, CRC 0, length 0.
    let empty = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x03\x03\x00\x00\x00\x00\x00\x00\x00\x00\x00";
    let mut f = Fields::default();
    let mut s = Inflate::new(Heap, 32, &mut f).unwrap(); // automatic header, window size from it
    let mut out = [0u8; 4];
    assert_eq!(run(&mut s, empty, &mut out, Flush::None).0, Ret::StreamEnd);
    assert_eq!(s.wbits, 15);
    // The same with a length of 1.
    let mut bad = *empty;
    bad[16] = 1;
    let mut s = Inflate::new(Heap, 31, &mut f).unwrap();
    let (r, _, _, f) = run(&mut s, &bad, &mut out, Flush::None);
    assert_eq!(
        (r, f.msg),
        (Ret::DataError, Msg::Set(c"incorrect length check"))
    );
    // Without verification the length isn't checked.
    let mut s = Inflate::new(Heap, 31, &mut Fields::default()).unwrap();
    s.validate(false);
    assert_eq!(run(&mut s, &bad, &mut out, Flush::None).0, Ret::StreamEnd);
}

/// A dynamic block header with the given code-length code lengths (in the sent order) and no more.
fn dynamic_header(code_lengths: &[u32]) -> Bits {
    let mut b = Bits::default();
    b.put(1, 1)
        .put(2, 2)
        .put(0, 5)
        .put(0, 5)
        .put(code_lengths.len() as u32 - 4, 4);
    for &l in code_lengths {
        b.put(l, 3);
    }
    b
}

#[test]
fn code_length_code_with_no_codes() {
    // Every code length decodes as 0 (one bit each), so there is no end-of-block code.
    let mut b = dynamic_header(&[0, 0, 0, 0]);
    b.put(0, 258);
    let mut s = raw();
    let mut out = [0u8; 4];
    let (r, _, _, f) = run(&mut s, &b.out, &mut out, Flush::None);
    assert_eq!(
        (r, f.msg),
        (
            Ret::DataError,
            Msg::Set(c"invalid code -- missing end-of-block")
        )
    );
    assert_eq!(s.codes_used(), 2);
}

#[test]
fn repeat_before_any_length() {
    // Symbols 16 and 17 have 1-bit codes (16 is 0); the first code length is "repeat previous".
    let mut b = dynamic_header(&[1, 1, 0, 0]);
    b.put(0, 1).put(0, 2);
    let mut s = raw();
    let mut out = [0u8; 4];
    let (r, _, _, f) = run(&mut s, &b.out, &mut out, Flush::None);
    assert_eq!(
        (r, f.msg),
        (Ret::DataError, Msg::Set(c"invalid bit length repeat"))
    );
    // Stopping just before the repeat's extra bits keeps the code in the bit buffer: with ten
    // code-length codes, the header and the repeat's code end exactly at a byte boundary.
    let mut b = dynamic_header(&[1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    b.put(0, 1);
    assert_eq!(b.n, 48);
    let mut s = raw();
    let (r, used, _, _) = run(&mut s, &b.out, &mut out, Flush::None);
    assert_eq!((r, used), (Ret::Ok, b.out.len()));
    assert!(s.bb.bits >= 1);
}

#[test]
fn mark_and_sync_point() {
    let mut s = raw();
    assert_eq!(s.mark(), -(1 << 16));
    // Stop inside a stored block's data: the mark counts the bytes left.
    let mut out = [0u8; 2];
    let (r, _, made, _) = run(&mut s, b"\x00\x05\x00\xfa\xffhello", &mut out, Flush::None);
    assert_eq!((r, made), (Ret::Ok, 2));
    assert_eq!(s.mark(), (-1i64 << 16) + 3);
    // An empty stored block's header is a sync point once its type bits are read.
    let mut s = raw();
    let (r, _, _, _) = run(&mut s, b"\x00", &mut out, Flush::None);
    assert_eq!(r, Ret::Ok);
    assert!(s.sync_point());
}

/// Huffman codes are sent high bit first.
fn huff(b: &mut Bits, code: u32, len: usize) {
    for i in (0..len).rev() {
        b.put((code >> i) & 1, 1);
    }
}

/// A fixed block of literals, then distance code 30 (not a valid distance), then padding so the fast
/// loop is the one that meets it.
fn fixed_block_with_bad_distance() -> Vec<u8> {
    let mut b = Bits::default();
    b.put(1, 1).put(1, 2);
    for _ in 0..20 {
        huff(&mut b, 0x30 + u32::from(b'a'), 8);
    }
    huff(&mut b, 0b000_0001, 7); // length 3
    huff(&mut b, 30, 5);
    b.put(0, 64);
    b.out
}

struct Once<'a>(Option<&'a [u8]>, Vec<u8>);

impl<'a> back::Callbacks<'a> for Once<'a> {
    fn input(&mut self) -> &'a [u8] {
        self.0.take().unwrap_or(&[])
    }
    fn output(&mut self, data: &[u8]) -> bool {
        self.1.extend_from_slice(data);
        true
    }
}

#[test]
fn bad_distance_in_the_fast_loops() {
    let data = fixed_block_with_bad_distance();
    let mut s = raw();
    let mut out = vec![0u8; 1000];
    let (r, _, made, f) = run(&mut s, &data, &mut out, Flush::None);
    assert_eq!(
        (r, made, f.msg),
        (Ret::DataError, 20, Msg::Set(c"invalid distance code"))
    );
    let mut back = back::Back::new(15).unwrap();
    let mut window = vec![0u8; back.window_size()];
    let mut cb = Once(None, Vec::new());
    let mut f = Fields::default();
    let end = back.run(&data, &mut window, &mut cb, &mut f);
    assert_eq!(
        (end.ret, f.msg),
        (Ret::DataError, Msg::Set(c"invalid distance code"))
    );
}

#[test]
fn debug_output_names_the_state() {
    assert!(format!("{:?}", raw()).starts_with("Inflate { mode: "));
    assert_eq!(
        format!("{:?}", back::Back::new(9).unwrap()),
        "Back { wbits: 9, .. }"
    );
}

#[test]
fn match_copies_equal_a_byte_at_a_time() {
    // Every distance and length a match can have in a 600-byte buffer, against the definition.
    for dist in 1..=300usize {
        for len in [1, 2, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 100, 257, 258] {
            let pos = 300;
            let mut a: Vec<u8> = (0..600u32).map(|i| (i * 7 + 3) as u8).collect();
            let mut b = a.clone();
            decode::copy_match(
                &mut a,
                pos,
                &decode::History::Wrapped { have: 0, entry: 0 },
                dist,
                len,
            );
            for i in pos..pos + len {
                b[i] = b[i - dist];
            }
            assert_eq!(a, b, "dist {dist} len {len}");
        }
    }
}

#[test]
fn the_fast_loop_gives_back_every_whole_byte_it_holds() {
    // A case found by mutation testing, where an earlier port differed from zlib: a raw stream paused in a stored
    // block's copy, then 32 primed bits (a final fixed block holding only end-of-block). The next call copies
    // the 10 stored bytes, and the fast loop decodes end-of-block from the primed bits with 22 bits left. zlib
    // gives back their 2 whole bytes (inffast.c, `in -= bits >> 3`), though this call's loop read none of
    // them: 8 of 16 bytes used, 0 bits held. zlib 1.3.1 gives these results for the same calls.
    let mut s = raw();
    let mut out = [0u8; 1000];
    let (r, used, made, _) = run(
        &mut s,
        &[0x00, 0x0a, 0x00, 0xf5, 0xff],
        &mut out,
        Flush::None,
    );
    assert_eq!((r, used, made), (Ret::Ok, 5, 0));
    assert_eq!((s.prime(16, 3), s.prime(16, 0)), (Ok(()), Ok(())));
    let mut input = *b"0123456789\xaa\xaa\xaa\xaa\xaa\xaa";
    input[10..].fill(0xaa);
    let (r, used, made, f) = run(&mut s, &input, &mut out, Flush::None);
    assert_eq!((r, used, made), (Ret::StreamEnd, 8, 10));
    assert_eq!(&out[..10], b"0123456789");
    assert_eq!(f.data_type, 64, "end of the last block, no bits held");
}

#[test]
fn short_copies_equal_a_plain_copy() {
    // Every length copy_short sees from the window (up to 258 is split there; the chunked cases are 8..=32).
    let src: Vec<u8> = (0..64u32).map(|i| (i * 13 + 5) as u8).collect();
    for n in 0..=40 {
        let mut dst = vec![0xeeu8; n + 8];
        decode::copy_short(&mut dst[..n], &src[3..]);
        assert_eq!(&dst[..n], &src[3..3 + n], "n {n}");
        assert!(
            dst[n..].iter().all(|&b| b == 0xee),
            "n {n}: wrote past the end"
        );
    }
}

#[test]
fn small_outputs_decode_the_same_as_one_big_one() {
    // decode::small runs when less than 258 bytes of room are left. Inflate the same zlib stream with every
    // output size from 1 to 300 bytes a call, all input at once: the same output, the same end of stream,
    // and every input byte used (the trailer included), as with one big buffer.
    // Under Miri, a shorter stream and every 23rd size (each size runs the whole stream).
    let (len, step) = if cfg!(miri) { (3_000, 23) } else { (20_000, 1) };
    let data: Vec<u8> = (0..len)
        .map(|i| {
            if i % 7 < 4 {
                b"abcdefgh"[(i % 8) as usize]
            } else {
                (i * i % 251) as u8
            }
        })
        .collect();
    let mut z = vec![0u8; 30_000];
    let (r, zlen) = crate::oneshot::compress(&mut z, &data, 6);
    assert_eq!(r, Ret::Ok);
    let z = &z[..zlen];
    for size in (1..=300).step_by(step) {
        let mut s = Inflate::new(Heap, 15, &mut Fields::default()).unwrap();
        let mut got = Vec::new();
        let mut at = 0;
        let mut buf = vec![0u8; size];
        loop {
            let (r, used, made, _) = run(&mut s, &z[at..], &mut buf, Flush::None);
            at += used;
            got.extend_from_slice(&buf[..made]);
            if r == Ret::StreamEnd {
                break;
            }
            assert_eq!(r, Ret::Ok, "size {size}");
        }
        assert_eq!(at, z.len(), "size {size}");
        assert!(got == data, "size {size}");
    }
}

#[test]
fn the_small_loop_gives_back_only_what_it_read() {
    // A case found by mutation testing: decode::small must not give back bytes it didn't read. As in
    // the_fast_loop_gives_back_every_whole_byte_it_holds: a raw stream paused in a stored block's copy, then
    // 32 primed bits starting a final fixed block. With 11 bytes of output room the call copies the 10 stored
    // bytes from the input, then decodes the header and one literal from the primed bits alone, so it reads
    // nothing more (zlib's code-at-a-time path pulls a byte only when the held bits run out): 10 bytes used.
    let text = b"abcdefghijklmnopqrstuvwxyz";
    let mut b = Bits::default();
    b.put(1, 1).put(1, 2);
    for &c in text {
        let code = 0x30 + u32::from(c); // 8-bit fixed code for literals 0..=143, sent most significant bit first
        b.put(code.reverse_bits() >> 24, 8);
    }
    b.put(0, 7); // end of block
    let z = b.out;
    let mut s = raw();
    let mut out = [0u8; 64];
    let (r, used, made, _) = run(
        &mut s,
        &[0x00, 0x0a, 0x00, 0xf5, 0xff],
        &mut out,
        Flush::None,
    );
    assert_eq!((r, used, made), (Ret::Ok, 5, 0));
    assert_eq!(
        s.prime(16, i32::from(u16::from_le_bytes([z[0], z[1]]))),
        Ok(())
    );
    assert_eq!(
        s.prime(16, i32::from(u16::from_le_bytes([z[2], z[3]]))),
        Ok(())
    );
    let mut input = b"0123456789".to_vec();
    input.extend_from_slice(&z[4..]);
    let (r, used, made, _) = run(&mut s, &input, &mut out[..11], Flush::None);
    assert_eq!((r, used, made), (Ret::Ok, 10, 11));
    assert_eq!(&out[..11], b"0123456789a");
    let (r, used, made, _) = run(&mut s, &input[10..], &mut out, Flush::None);
    assert_eq!(
        (r, used, made),
        (Ret::StreamEnd, z.len() - 4, text.len() - 1)
    );
    assert_eq!(&out[..made], &text[1..]);
}

#[test]
fn an_invalid_window_size_is_not_kept() {
    // windowBits 0 takes the size from the header. A header's 23-bit size (0xf8) is refused, and must
    // not be kept: zlib 1.3.1 kept it, so after inflateReset the next stream got an 8 MiB window and
    // inflateGetDictionary a length past the 32 KiB zlib.h promises (zlib 1.4 checks first).
    let mut f = Fields::default();
    let mut s = Inflate::new(Heap, 0, &mut f).unwrap();
    let mut out = vec![0u8; 300_000];
    let (r, ..) = run(&mut s, &[0xf8, 0x00], &mut out, Flush::None);
    assert_eq!(r, Ret::DataError);
    s.reset(&mut f);
    let data: Vec<u8> = (0..200_000u32)
        .map(|i| b"abcdefgh "[(i.wrapping_mul(2654435761) >> 28) as usize % 9])
        .collect();
    let mut z = vec![0u8; 300_000];
    let (ret, n) = crate::oneshot::compress(&mut z, &data, 6);
    assert_eq!(ret, Ret::Ok);
    // In 4 KiB pieces of output, so the window holds history between calls.
    let (mut at, mut made, mut r) = (0, 0, Ret::Ok);
    while r == Ret::Ok {
        let (ret, used, m, _) = run(&mut s, &z[at..n], &mut out[made..made + 4096], Flush::None);
        (r, at, made) = (ret, at + used, made + m);
    }
    assert_eq!((r, made), (Ret::StreamEnd, data.len()));
    assert_eq!(s.dictionary_len(), 32768);
}

#[test]
fn inflate_back_never_copies_the_unwritten_window() {
    // Raw deflate made with a preset dictionary ("QRSTUVWX"), in two blocks: after 12 bytes the second
    // refers to the dictionary, which inflateBack doesn't have. zlib 1.3.1's fast path counted the
    // unwritten end of the caller's window as history and copied it out (zlib 1.4 refuses the distance).
    const DATA: &[u8] = b"\x4a\x4c\x4a\x4e\x49\x4d\x4b\xcf\xc8\xcc\xca\xce\x01\x00\x00\x00\xff\xff\x0b\x84\x8a\x19\x18\x1a\x19\x9b\x98\x9a\x99\x5b\x58\x2a\x3a\x28\xab\xa8\xc6\xa9\x69\x69\x68\xea\xc6\xdb\x6a\x47\xc7\x56\xd7\x5a\x5b\xe9\xe8\xd9\xd8\xe9\xdb\xd7\xd4\x25\x38\x3a\x39\xbb\xb8\xba\xb9\x7b\x78\x7a\x79\xfb\xf8\xfa\xf9\x07\x44\x46\xe5\xe6\xe5\x17\x14\x16\x15\x97\x94\x96\x95\x57\x54\x56\xe1\x33\x06\x00";
    let mut back = back::Back::new(15).unwrap();
    let mut window = vec![0xaau8; back.window_size()];
    let mut cb = Once(Some(DATA), Vec::new());
    let mut f = Fields::default();
    let end = back.run(&[], &mut window, &mut cb, &mut f);
    assert_eq!(
        (end.ret, f.msg),
        (Ret::DataError, Msg::Set(c"invalid distance too far back"))
    );
    assert!(
        !cb.1.contains(&0xaa),
        "copied unwritten window bytes: {:02x?}",
        cb.1
    );
}

#[test]
fn inflate_back_takes_a_distance_past_the_window_as_zlib_1_3_1_does() {
    // Found by fuzz target inflate_diff (2026-11-10). With an 8 KiB window, at output 6,396 the fast path
    // meets distance 8,193. zlib 1.3.1 counts the 6,396 bytes written as history, and finds the match at
    // the window's end: 8,192 - (8,193 - 6,396) = 6,395, one byte back, which is written. Its result
    // doesn't depend on the window's unwritten bytes: 6,422 bytes, ending in 27 copies of one byte, and
    // Z_STREAM_END (CRC-32 0x4613800d, from C on the same input). Taken, as 1.3.1 does.
    const DATA: &str = "f2afadada53f00314a00c2414aada5009595d59595959595959595959595959595959595959595959595959595954f4f4f4f78787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878784f4f4f959521959595713f7fefdfefef01c3bd000000ffff007f959595959595959595953a95950000ffff0afbff27ff";
    let data: Vec<u8> = (0..DATA.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&DATA[i..i + 2], 16).unwrap())
        .collect();
    for fill in [0x00, 0xa5] {
        let mut back = back::Back::new(13).unwrap();
        let mut window = vec![fill; back.window_size()];
        let mut cb = Once(None, Vec::new());
        let mut f = Fields::default();
        let end = back.run(&data, &mut window, &mut cb, &mut f);
        assert_eq!(end.ret, Ret::StreamEnd, "{:?}", f.msg);
        assert_eq!(
            (cb.1.len(), crate::crc32::crc32(0, &cb.1)),
            (6422, 0x4613800d)
        );
        assert!(cb.1[6395..].iter().all(|&b| b == cb.1[6395]));
    }
}

#[test]
fn inflate_back_history_bounds() {
    // History::reaches at each edge, for an 8 KiB window. In the first pass zlib 1.3.1's fast path counts
    // the bytes written when it began (`entry`) as history and finds a match before the output's start at
    // the window's end: within the window's size that is its unwritten end (refused, as zlib 1.4 does),
    // past it the output itself (taken). After the window wraps, the whole window is history.
    let size = 8192;
    let first = |entry| decode::History::Wrapped { have: 0, entry };
    let cases = [
        // (history, out, dist, taken)
        (first(6396), 6396, 6396, true),   // the output's first byte
        (first(6396), 6396, 6397, false),  // the window's unwritten last byte
        (first(6396), 6396, 8192, false),  // the window's size: the byte being written, unwritten
        (first(6396), 6396, 8193, true),   // one past it: the byte before the output (6,395)
        (first(6396), 6396, 12792, true),  // out + entry: the output's first byte
        (first(6396), 6396, 12793, false), // past what 1.3.1 counts
        (first(6396), 6500, 12896, true),  // out moves on, entry stays: out + entry
        (first(6396), 6500, 12897, false),
        (first(3000), 5000, 8000, false), // out + entry exactly, but not past the window's size
        (first(0), 300, 301, false), // nothing written before this run: nothing before the output
        (
            decode::History::Wrapped {
                have: size,
                entry: 6396,
            },
            6396,
            14588,
            true,
        ), // wrapped: out + size
        (
            decode::History::Wrapped {
                have: size,
                entry: 6396,
            },
            6396,
            14589,
            false,
        ),
    ];
    for (i, (h, out, dist, taken)) in cases.into_iter().enumerate() {
        assert_eq!(
            h.reaches(dist, out, size),
            taken,
            "case {i}: out {out} dist {dist}"
        );
    }
}

/// "hello" in a stored block, zlib-wrapped with the 2-byte header given, and its Adler-32.
fn zlib_hello(header: [u8; 2]) -> Vec<u8> {
    let mut v = header.to_vec();
    v.extend_from_slice(b"\x01\x05\x00\xfa\xffhello\x06\x2c\x02\x15");
    v
}

/// zlib 1.4: inflateReset returns to the wrapper asked for, after inflateSync dropped the check
/// (1.3.1 kept skipping it).
#[test]
fn reset_after_sync_verifies_the_check_again() {
    let mut f = Fields::default();
    let mut s = Inflate::new(Heap, 15, &mut f).unwrap();
    let mut out = [0u8; 16];
    let mut io = Io::new(b"\x01\x02\x00\x00\xff\xff", &mut out);
    assert_eq!(s.sync(&mut io, &mut f), Ret::Ok);
    s.reset(&mut f);
    let mut bad = zlib_hello([0x78, 0x01]);
    *bad.last_mut().unwrap() ^= 1;
    let (r, _, made, f) = run(&mut s, &bad, &mut out, Flush::None);
    assert_eq!((r, made), (Ret::DataError, 5));
    assert_eq!(f.msg, Msg::Set(c"incorrect data check"));
}

/// zlib 1.4: with windowBits 0, inflateReset forgets the size the last header gave (1.3.1 kept it,
/// refusing a larger window as "invalid window size").
#[test]
fn reset_asks_the_next_header_for_the_window_size() {
    let mut f = Fields::default();
    let mut s = Inflate::new(Heap, 0, &mut f).unwrap();
    let mut out = [0u8; 16];
    assert_eq!(
        run(&mut s, &zlib_hello([0x18, 0x19]), &mut out, Flush::None).0,
        Ret::StreamEnd
    );
    s.reset(&mut f);
    assert_eq!(f.data_type, 0);
    assert_eq!(
        run(&mut s, &zlib_hello([0x78, 0x01]), &mut out, Flush::None).0,
        Ret::StreamEnd
    );
}

/// zlib 1.4: inflateSync before any header, with windowBits 0, takes the largest window (1.3.1 left a
/// 1-byte window).
#[test]
fn sync_before_a_header_takes_the_largest_window() {
    let mut f = Fields::default();
    let mut s = Inflate::new(Heap, 0, &mut f).unwrap();
    let mut out = [0u8; 16];
    let mut io = Io::new(b"\x00\x00\xff\xff", &mut out);
    assert_eq!(s.sync(&mut io, &mut f), Ret::Ok);
    assert_eq!(s.wbits, 15);
}

#[test]
fn a_new_allocator_mid_stream_keeps_the_window() {
    // The boundary gives the state the stream's allocator at every call (renew_alloc): the window moves
    // to it and keeps the history that later matches copy from.
    let text = b"the window holds what was written; later matches copy from it. ".repeat(60);
    let mut z = vec![0u8; text.len() + 100];
    let (r, n) = crate::oneshot::compress(&mut z, &text, 6);
    assert_eq!(r, Ret::Ok);
    let mut s = Inflate::new(Heap, 15, &mut Fields::default()).unwrap();
    let mut out = vec![0u8; text.len()];
    let (r, used, made, _) = run(&mut s, &z[..n], &mut out[..1000], Flush::None);
    assert_eq!((r, made), (Ret::Ok, 1000));
    s.renew_alloc(Heap);
    let (r, _, rest, _) = run(&mut s, &z[used..n], &mut out[1000..], Flush::None);
    assert_eq!((r, 1000 + rest), (Ret::StreamEnd, text.len()));
    assert_eq!(out, text);
}
