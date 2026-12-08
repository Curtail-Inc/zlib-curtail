//! Round-trip unit tests through the exported C API, sized for Miri: every level and strategy,
//! zlib/gzip/raw wrappers, small buffers, dictionaries, copies, flush modes, inflateBack and the
//! one-call functions. The byte-exact comparison with zlib is done by tests/c/run.sh and the fuzz targets;
//! these check the port against itself and give Miri the unsafe core to execute.

use crate::args::{CStrArg, HeaderArg, Strm};
use crate::compress::*;
use crate::deflate::*;
use crate::ffi::{alloc_func, free_func, gz_header, z_stream};
use crate::infback::*;
use crate::inflate::*;
use crate::zutil::*;
use core::ffi::{c_int, c_uint, c_ulong, c_void};
use core::ptr;

const SS: c_int = size_of::<z_stream>() as c_int;

/// A stream argument, as a C caller passes it.
fn st(s: &mut z_stream) -> Strm {
    // SAFETY: a valid stream; the tests set its buffers as zlib.h requires before each call.
    unsafe { Strm::new(s) }
}

fn ver() -> CStrArg {
    // SAFETY: a NUL-terminated string.
    unsafe { CStrArg::new(ZLIB_VERSION.as_ptr()) }
}

fn hd(h: &mut gz_header) -> HeaderArg {
    // SAFETY: a valid header that outlives the stream using it in each test.
    unsafe { HeaderArg::new(h) }
}

fn sample(n: usize) -> Vec<u8> {
    // text-like data with repeats and some binary, so every block type appears
    let words: [&[u8]; 6] = [
        b"deflate ",
        b"inflate ",
        b"zlib ",
        b"\x00\x01\x02",
        b"window ",
        b"huffman\n",
    ];
    let mut v = Vec::with_capacity(n);
    let mut x: u32 = 12345;
    while v.len() < n {
        x = x.wrapping_mul(1103515245).wrapping_add(12345);
        if x >> 28 == 0 {
            v.push((x >> 16) as u8);
        } else {
            v.extend_from_slice(words[(x >> 24) as usize % 6]);
        }
    }
    v.truncate(n);
    v
}

/// Deflate `data` with small output steps and the given flush schedule.
fn deflate_all(
    data: &[u8],
    level: c_int,
    wbits: c_int,
    mem: c_int,
    strategy: c_int,
    step: usize,
    flush: c_int,
) -> Vec<u8> {
    {
        let mut s = z_stream::default();
        assert_eq!(
            deflateInit2_(
                st(&mut s),
                level,
                Z_DEFLATED,
                wbits,
                mem,
                strategy,
                ver(),
                SS
            ),
            Z_OK
        );
        let mut out = Vec::new();
        let mut buf = vec![0u8; step];
        for chunk in data.chunks(97) {
            s.next_in = chunk.as_ptr().cast_mut();
            s.avail_in = chunk.len() as c_uint;
            loop {
                s.next_out = buf.as_mut_ptr();
                s.avail_out = step as c_uint;
                let r = deflate(st(&mut s), flush);
                assert!(r == Z_OK || r == Z_BUF_ERROR, "deflate {r}");
                out.extend_from_slice(&buf[..step - s.avail_out as usize]);
                if s.avail_out != 0 {
                    break;
                }
            }
        }
        loop {
            s.next_out = buf.as_mut_ptr();
            s.avail_out = step as c_uint;
            let r = deflate(st(&mut s), Z_FINISH);
            out.extend_from_slice(&buf[..step - s.avail_out as usize]);
            if r == Z_STREAM_END {
                break;
            }
            assert_eq!(r, Z_OK);
        }
        assert_eq!(s.total_in as usize, data.len());
        assert_eq!(deflateEnd(st(&mut s)), Z_OK);
        out
    }
}

fn inflate_all(comp: &[u8], wbits: c_int, step: usize) -> Vec<u8> {
    {
        let mut s = z_stream::default();
        assert_eq!(inflateInit2_(st(&mut s), wbits, ver(), SS), Z_OK);
        let mut out = Vec::new();
        let mut buf = vec![0u8; step];
        s.next_in = comp.as_ptr().cast_mut();
        s.avail_in = comp.len() as c_uint;
        loop {
            s.next_out = buf.as_mut_ptr();
            s.avail_out = step as c_uint;
            let r = inflate(st(&mut s), Z_NO_FLUSH);
            out.extend_from_slice(&buf[..step - s.avail_out as usize]);
            if r == Z_STREAM_END {
                break;
            }
            assert_eq!(r, Z_OK, "inflate {r}");
        }
        assert_eq!(inflateEnd(st(&mut s)), Z_OK);
        out
    }
}

/// Matches run to the end of the data and the match search reads past it, into the bytes fill_window
/// zeroes (WIN_INIT): a first read of a long run of zeros, then the end. Under Miri, too few bytes
/// zeroed there is a read of uninitialized memory.
#[test]
fn zero_runs_read_past_the_data() {
    for &n in &[300usize, 2000, 9000] {
        let data = vec![0u8; n];
        for level in 1..=9 {
            {
                let mut s = z_stream::default();
                assert_eq!(
                    deflateInit2_(st(&mut s), level, Z_DEFLATED, 15, 8, 0, ver(), SS),
                    Z_OK
                );
                let mut out = vec![0u8; n + 64];
                s.next_in = data.as_ptr().cast_mut();
                s.avail_in = n as c_uint;
                s.next_out = out.as_mut_ptr();
                s.avail_out = out.len() as c_uint;
                assert_eq!(deflate(st(&mut s), Z_FINISH), Z_STREAM_END);
                out.truncate(s.total_out as usize);
                assert_eq!(deflateEnd(st(&mut s)), Z_OK);
                assert_eq!(inflate_all(&out, 15, 64), data);
            }
            // the same run fed 97 bytes per call: the window is zeroed by the second (top-up) branch
            let out = deflate_all(&data, level, 15, 8, 0, 64, Z_NO_FLUSH);
            assert_eq!(inflate_all(&out, 15, 64), data);
        }
    }
}

#[test]
fn round_trip_levels_strategies_wrappers() {
    // Under Miri (which interprets every buffer zeroing byte by byte) a sample of the combinations:
    // each wrapper kind, and every level and strategy at least once.
    let data = sample(if cfg!(miri) { 1000 } else { 40000 });
    let wrappers: &[i32] = if cfg!(miri) {
        &[15, 31, -9]
    } else {
        &[15, -15, 31, 9, -9, 25]
    };
    for &wbits in wrappers {
        for level in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9] {
            for strategy in [0, 1, 2, 3, 4] {
                if cfg!(miri) && (level + strategy) % 5 != 0 {
                    continue;
                }
                let comp = deflate_all(&data, level, wbits, 8, strategy, 64, Z_NO_FLUSH);
                let infl_wbits = if wbits > 15 { 47 } else { wbits };
                assert_eq!(
                    inflate_all(&comp, infl_wbits, 33),
                    data,
                    "level {level} strategy {strategy} wbits {wbits}"
                );
            }
        }
    }
}

#[test]
fn flush_modes_and_mem_levels() {
    let data = sample(if cfg!(miri) { 1500 } else { 20000 });
    for flush in [Z_PARTIAL_FLUSH, Z_SYNC_FLUSH, Z_FULL_FLUSH, Z_BLOCK] {
        for mem in [1, 2, 9] {
            let comp = deflate_all(&data, 6, 15, mem, 0, 7, flush);
            assert_eq!(inflate_all(&comp, 15, 1), data, "flush {flush} mem {mem}");
        }
    }
}

#[test]
fn dictionary_copy_params_prime_header() {
    let data = sample(2000);
    let dict = &data[100..400];
    unsafe {
        // deflate with dictionary, params change and a copy part way
        let mut s = z_stream::default();
        assert_eq!(
            deflateInit2_(st(&mut s), 9, Z_DEFLATED, 15, 8, 0, ver(), SS),
            Z_OK
        );
        assert_eq!(
            deflateSetDictionary(st(&mut s), dict.as_ptr(), dict.len() as c_uint),
            Z_OK
        );
        let dictid = s.adler;
        let mut out = vec![0u8; 8000];
        s.next_in = data.as_ptr().cast_mut();
        s.avail_in = 1000;
        s.next_out = out.as_mut_ptr();
        s.avail_out = out.len() as c_uint;
        assert_eq!(deflate(st(&mut s), Z_NO_FLUSH), Z_OK);
        assert_eq!(deflateParams(st(&mut s), 1, 1 /* Z_FILTERED */), Z_OK);
        let mut c = z_stream::default();
        assert_eq!(deflateCopy(st(&mut c), st(&mut s)), Z_OK);
        s.avail_in = 1000;
        assert_eq!(deflate(st(&mut s), Z_FINISH), Z_STREAM_END);
        let n = s.total_out as usize;
        assert_eq!(deflateEnd(st(&mut s)), Z_OK);
        assert_eq!(deflateEnd(st(&mut c)), Z_DATA_ERROR); // copy was mid-stream (BUSY)
        assert!(deflateBound(Strm::new(core::ptr::null_mut()), 1000) > 1000);

        // inflate: needs the dictionary
        let mut i = z_stream::default();
        assert_eq!(inflateInit_(st(&mut i), ver(), SS), Z_OK);
        let mut back = vec![0u8; 2000];
        i.next_in = out.as_mut_ptr();
        i.avail_in = n as c_uint;
        i.next_out = back.as_mut_ptr();
        i.avail_out = 2000;
        assert_eq!(inflate(st(&mut i), Z_NO_FLUSH), Z_NEED_DICT);
        assert_eq!(i.adler, dictid);
        assert_eq!(
            inflateSetDictionary(st(&mut i), dict.as_ptr(), dict.len() as c_uint),
            Z_OK
        );
        let mut ic = z_stream::default();
        assert_eq!(inflateCopy(st(&mut ic), st(&mut i)), Z_OK);
        assert_eq!(inflate(st(&mut i), Z_FINISH), Z_STREAM_END);
        assert_eq!(back, data);
        assert_eq!(inflateEnd(st(&mut i)), Z_OK);
        assert_eq!(inflateEnd(st(&mut ic)), Z_OK);

        // gzip header both ways, with deflatePrime-free stream
        let mut s = z_stream::default();
        assert_eq!(
            deflateInit2_(st(&mut s), 6, Z_DEFLATED, 31, 8, 0, ver(), SS),
            Z_OK
        );
        let mut name = *b"file.txt\0";
        let mut extra = *b"EXTRA";
        let mut h = gz_header {
            text: 1,
            time: 77,
            os: 3,
            hcrc: 1,
            name: name.as_mut_ptr(),
            extra: extra.as_mut_ptr(),
            extra_len: 5,
            ..Default::default()
        };
        assert_eq!(deflateSetHeader(st(&mut s), hd(&mut h)), Z_OK);
        s.next_in = data.as_ptr().cast_mut();
        s.avail_in = 2000;
        let mut gz = vec![0u8; 4000];
        s.next_out = gz.as_mut_ptr();
        s.avail_out = 4000;
        assert_eq!(deflate(st(&mut s), Z_FINISH), Z_STREAM_END);
        let gzn = s.total_out as usize;
        deflateEnd(st(&mut s));
        let mut i = z_stream::default();
        assert_eq!(inflateInit2_(st(&mut i), 31, ver(), SS), Z_OK);
        let mut nbuf = [0u8; 16];
        let mut ebuf = [0u8; 3];
        let mut hh = gz_header {
            name: nbuf.as_mut_ptr(),
            name_max: 16,
            extra: ebuf.as_mut_ptr(),
            extra_max: 3,
            ..Default::default()
        };
        assert_eq!(inflateGetHeader(st(&mut i), hd(&mut hh)), Z_OK);
        i.next_in = gz.as_mut_ptr();
        i.avail_in = gzn as c_uint;
        i.next_out = back.as_mut_ptr();
        i.avail_out = 2000;
        assert_eq!(inflate(st(&mut i), Z_FINISH), Z_STREAM_END);
        assert_eq!(
            (hh.done, hh.text, hh.time, hh.hcrc, hh.extra_len),
            (1, 1, 77, 1, 5)
        );
        assert_eq!(&nbuf[..9], b"file.txt\0");
        assert_eq!(&ebuf, b"EXT");
        assert_eq!(back, data);
        inflateEnd(st(&mut i));
    }
}

#[test]
fn corrupt_streams_and_sync() {
    let data = sample(3000);
    let comp = deflate_all(&data, 6, 15, 8, 0, 4096, Z_FULL_FLUSH);
    {
        for at in [0usize, 1, 2, 5, 40, comp.len() / 2, comp.len() - 3] {
            let mut bad = comp.clone();
            bad[at] ^= 0x55;
            let mut i = z_stream::default();
            assert_eq!(inflateInit_(st(&mut i), ver(), SS), Z_OK);
            let mut out = vec![0u8; 4000];
            i.next_in = bad.as_mut_ptr();
            i.avail_in = bad.len() as c_uint;
            i.next_out = out.as_mut_ptr();
            i.avail_out = 4000;
            let r = inflate(st(&mut i), Z_NO_FLUSH);
            if r == Z_DATA_ERROR {
                assert!(!i.msg.is_null());
                let _ = inflateSync(st(&mut i));
            }
            let _ = inflateMark(st(&mut i));
            inflateEnd(st(&mut i));
        }
    }
}

struct Io<'a> {
    src: &'a [u8],
    out: Vec<u8>,
}
unsafe extern "C" fn io_in(d: *mut c_void, buf: *mut *mut u8) -> c_uint {
    unsafe {
        let io = &mut *(d as *mut Io);
        let n = io.src.len().min(50);
        *buf = io.src.as_ptr().cast_mut();
        io.src = &io.src[n..];
        n as c_uint
    }
}
unsafe extern "C" fn io_out(d: *mut c_void, buf: *mut u8, len: c_uint) -> c_int {
    unsafe {
        (*(d as *mut Io))
            .out
            .extend_from_slice(core::slice::from_raw_parts(buf, len as usize));
    }
    0
}

#[test]
fn infback_and_one_call() {
    let data = sample(5000);
    let raw = deflate_all(&data, 9, -15, 8, 0, 512, Z_NO_FLUSH);
    unsafe {
        let mut window = vec![0u8; 1 << 15];
        let mut s = z_stream::default();
        assert_eq!(
            inflateBackInit_(st(&mut s), 15, window.as_mut_ptr(), ver(), SS),
            Z_OK
        );
        let mut io = Io {
            src: &raw,
            out: vec![],
        };
        let p = (&mut io as *mut Io).cast();
        assert_eq!(
            inflateBack(st(&mut s), Some(io_in), p, Some(io_out), p),
            Z_STREAM_END
        );
        assert_eq!(inflateBackEnd(st(&mut s)), Z_OK);
        assert_eq!(io.out, data);

        let bound = compressBound(data.len() as c_ulong);
        let mut comp = vec![0u8; bound as usize];
        let mut clen = bound;
        assert_eq!(
            compress(
                comp.as_mut_ptr(),
                &mut clen,
                data.as_ptr(),
                data.len() as c_ulong
            ),
            Z_OK
        );
        let mut back = vec![0u8; data.len()];
        let mut blen = data.len() as c_ulong;
        assert_eq!(
            uncompress(back.as_mut_ptr(), &mut blen, comp.as_ptr(), clen),
            Z_OK
        );
        assert_eq!(back, data);
        let mut small = data.len() as c_ulong - 1;
        assert_eq!(
            uncompress(back.as_mut_ptr(), &mut small, comp.as_ptr(), clen),
            Z_BUF_ERROR
        );
        let mut tiny = 10;
        assert_eq!(
            compress2(
                comp.as_mut_ptr(),
                &mut tiny,
                data.as_ptr(),
                data.len() as c_ulong,
                9
            ),
            Z_BUF_ERROR
        );
    }
}

#[test]
fn one_call_functions_refuse_null_buffers_as_zlib_does() {
    // zlib's deflate()/inflate() refuse a NULL output, or a NULL input with a length, so the one-call
    // functions return Z_STREAM_ERROR there (zlib 1.3.1 gives these values for the same calls).
    // SAFETY: every non-NULL pointer is a live buffer of the length given with it.
    unsafe {
        let data = b"some data to compress, some data to compress";
        let mut comp = [0u8; 100];
        let mut clen = comp.len() as c_ulong;
        assert_eq!(
            compress(
                comp.as_mut_ptr(),
                &mut clen,
                data.as_ptr(),
                data.len() as c_ulong
            ),
            Z_OK
        );
        let mut n = 100;
        assert_eq!(
            (compress(comp.as_mut_ptr(), &mut n, ptr::null(), 10), n),
            (Z_STREAM_ERROR, 0)
        );
        let mut n = 100;
        assert_eq!(
            (compress2(ptr::null_mut(), &mut n, data.as_ptr(), 10, 6), n),
            (Z_STREAM_ERROR, 0)
        );
        let mut n = 0;
        assert_eq!(
            compress2(ptr::null_mut(), &mut n, ptr::null(), 0, 6),
            Z_STREAM_ERROR
        );
        let mut back = [0u8; 100];
        let (mut n, mut sl) = (100, 10);
        assert_eq!(
            (
                uncompress2(back.as_mut_ptr(), &mut n, ptr::null(), &mut sl),
                n,
                sl
            ),
            (Z_STREAM_ERROR, 0, 0)
        );
        let (mut n, mut sl) = (100, clen);
        assert_eq!(
            (
                uncompress2(ptr::null_mut(), &mut n, comp.as_ptr(), &mut sl),
                n,
                sl
            ),
            (Z_STREAM_ERROR, 0, 0)
        );
        let mut n = 100;
        assert_eq!(
            uncompress(back.as_mut_ptr(), &mut n, ptr::null(), 10),
            Z_STREAM_ERROR
        );
        // A NULL dest is fine with a zero destLen, and a NULL source with no input. A valid stream with
        // output needs more room, and stops at its first byte of output (zlib 1.4 gives these values).
        let (mut n, mut sl) = (0, clen);
        assert_eq!(
            (
                uncompress2(ptr::null_mut(), &mut n, comp.as_ptr(), &mut sl),
                n,
                sl
            ),
            (Z_BUF_ERROR, 0, 4)
        );
        let mut n = 100;
        assert_eq!(
            uncompress(back.as_mut_ptr(), &mut n, ptr::null(), 0),
            Z_DATA_ERROR
        );
    }
}

#[test]
fn one_call_functions_refuse_null_length_pointers() {
    // zlib 1.3.1 and 1.4 read through a NULL destLen or sourceLen and crash; these refuse the call.
    // SAFETY: every non-NULL pointer is a live buffer of the length given with it.
    unsafe {
        let data = b"some data to compress";
        let mut comp = [0u8; 100];
        let mut back = [0u8; 100];
        assert_eq!(
            compress(comp.as_mut_ptr(), ptr::null_mut(), data.as_ptr(), 21),
            Z_STREAM_ERROR
        );
        assert_eq!(
            compress2(comp.as_mut_ptr(), ptr::null_mut(), data.as_ptr(), 21, 6),
            Z_STREAM_ERROR
        );
        assert_eq!(
            uncompress(back.as_mut_ptr(), ptr::null_mut(), comp.as_ptr(), 10),
            Z_STREAM_ERROR
        );
        let mut sl = 10;
        assert_eq!(
            uncompress2(back.as_mut_ptr(), ptr::null_mut(), comp.as_ptr(), &mut sl),
            Z_STREAM_ERROR
        );
        assert_eq!(sl, 10);
        let mut n = 100;
        assert_eq!(
            uncompress2(back.as_mut_ptr(), &mut n, comp.as_ptr(), ptr::null_mut()),
            Z_STREAM_ERROR
        );
        assert_eq!(n, 100);
    }
}

/// A caller's allocator whose blocks are one byte off alignment.
unsafe extern "C" fn odd_alloc(_: *mut c_void, items: c_uint, size: c_uint) -> *mut c_void {
    // SAFETY: test allocator: malloc then step one byte in; odd_free steps back.
    unsafe {
        libc::malloc(items as usize * size as usize + 1)
            .cast::<u8>()
            .add(1)
            .cast()
    }
}

unsafe extern "C" fn odd_free(_: *mut c_void, p: *mut c_void) {
    // SAFETY: p came from odd_alloc.
    unsafe { libc::free(p.cast::<u8>().sub(1).cast()) }
}

/// Misaligns only 2-byte items (deflate's hash chains), so the state itself is accepted.
unsafe extern "C" fn odd_words(o: *mut c_void, items: c_uint, size: c_uint) -> *mut c_void {
    // SAFETY: test allocator; odd_words_free undoes the offset.
    unsafe {
        if size == 2 {
            odd_alloc(o, items, size)
        } else {
            libc::malloc(items as usize * size as usize)
        }
    }
}

unsafe extern "C" fn odd_words_free(o: *mut c_void, p: *mut c_void) {
    // SAFETY: p came from odd_words; odd blocks are the ones at an odd address.
    unsafe {
        if (p as usize) % 2 == 1 {
            odd_free(o, p)
        } else {
            libc::free(p)
        }
    }
}

/// One-shot deflate and inflate on streams with the given allocator.
fn round_trip_with(data: &[u8], zalloc: alloc_func, zfree: free_func) -> Vec<u8> {
    let mut comp = vec![0u8; data.len() + 1000];
    let mut s = z_stream {
        zalloc,
        zfree,
        ..Default::default()
    };
    assert_eq!(deflateInit_(st(&mut s), 9, ver(), SS), Z_OK);
    s.next_in = data.as_ptr().cast_mut();
    s.avail_in = data.len() as c_uint;
    s.next_out = comp.as_mut_ptr();
    s.avail_out = comp.len() as c_uint;
    assert_eq!(deflate(st(&mut s), Z_FINISH), Z_STREAM_END);
    comp.truncate(s.total_out as usize);
    assert_eq!(deflateEnd(st(&mut s)), Z_OK);
    let mut out = vec![0u8; data.len()];
    let mut s = z_stream {
        zalloc,
        zfree,
        ..Default::default()
    };
    assert_eq!(inflateInit_(st(&mut s), ver(), SS), Z_OK);
    s.next_in = comp.as_mut_ptr();
    s.avail_in = comp.len() as c_uint;
    s.next_out = out.as_mut_ptr();
    s.avail_out = out.len() as c_uint;
    assert_eq!(inflate(st(&mut s), Z_FINISH), Z_STREAM_END);
    assert_eq!(inflateEnd(st(&mut s)), Z_OK);
    out
}

/// A caller's allocator need not align (zlib asks for none): the port asks again with room to align
/// within the block, and frees the block it was given.
#[test]
fn a_misaligned_allocator_is_used() {
    let data = sample(20_000);
    assert_eq!(
        round_trip_with(&data, Some(odd_words), Some(odd_words_free)),
        data
    );
    assert_eq!(
        round_trip_with(&data, Some(odd_alloc), Some(odd_free)),
        data
    );
    let v = ver();
    unsafe {
        let mut window = vec![0u8; 1 << 15];
        let mut s = z_stream {
            zalloc: Some(odd_alloc),
            zfree: Some(odd_free),
            ..Default::default()
        };
        assert_eq!(
            inflateBackInit_(st(&mut s), 15, window.as_mut_ptr(), v, SS),
            Z_OK
        );
        assert_eq!(inflateBackEnd(st(&mut s)), Z_OK);
        // Copies take the source's allocator.
        let (mut src, mut dst) = (z_stream::default(), z_stream::default());
        assert_eq!(deflateInit_(st(&mut src), 6, v, SS), Z_OK);
        src.zalloc = Some(odd_alloc);
        src.zfree = Some(odd_free);
        assert_eq!(deflateCopy(st(&mut dst), st(&mut src)), Z_OK);
        assert_eq!(deflateEnd(st(&mut dst)), Z_OK);
        src.zalloc = Some(zcalloc);
        src.zfree = Some(zcfree);
        assert_eq!(deflateEnd(st(&mut src)), Z_OK);
        let (mut src, mut dst) = (z_stream::default(), z_stream::default());
        assert_eq!(inflateInit_(st(&mut src), v, SS), Z_OK);
        src.zalloc = Some(odd_alloc);
        src.zfree = Some(odd_free);
        assert_eq!(inflateCopy(st(&mut dst), st(&mut src)), Z_OK);
        assert_eq!(inflateEnd(st(&mut dst)), Z_OK);
        src.zalloc = Some(zcalloc);
        src.zfree = Some(zcfree);
        assert_eq!(inflateEnd(st(&mut src)), Z_OK);
    }
}

/// As in zlib, memory is given back with the stream's `zfree` and `opaque` as they are at the call that
/// frees it, not as they were when it was taken.
#[test]
fn memory_is_freed_with_the_streams_current_allocator() {
    let data = sample(5000);
    for inflating in [false, true] {
        let (mut first, mut second): (Vec<*mut c_void>, Vec<*mut c_void>) =
            (Vec::new(), Vec::new());
        let mut s = z_stream {
            zalloc: Some(recording_alloc),
            zfree: Some(recording_free),
            ..Default::default()
        };
        s.opaque = (&raw mut first).cast();
        let mut buf = vec![0u8; 8000];
        let comp = deflate_all(&data, 6, 15, 8, 0, 4096, Z_NO_FLUSH);
        if inflating {
            assert_eq!(inflateInit_(st(&mut s), ver(), SS), Z_OK);
            s.next_in = comp.as_ptr().cast_mut();
            s.avail_in = comp.len() as c_uint;
            s.next_out = buf.as_mut_ptr();
            s.avail_out = 100; // leaves a window to free
            assert_eq!(inflate(st(&mut s), Z_NO_FLUSH), Z_OK);
        } else {
            assert_eq!(deflateInit_(st(&mut s), 6, ver(), SS), Z_OK);
        }
        let taken = first.len();
        assert!(taken >= 2, "a state block and its buffers");
        // The caller moves the stream to another opaque: everything is freed through it.
        s.opaque = (&raw mut second).cast();
        let ret = if inflating {
            inflateEnd(st(&mut s))
        } else {
            deflateEnd(st(&mut s))
        };
        assert_eq!(ret, Z_OK);
        assert_eq!(first.len(), taken, "nothing freed through the old opaque");
        assert!(second.is_empty());
    }
}

/// A failed copy leaves dest untouched but for a NULL state (zlib 1.4).
#[test]
fn a_failed_copy_leaves_dest_with_no_state() {
    let v = ver();
    let marker = 0x5a as *mut crate::ffi::internal_state;
    let fresh = || z_stream {
        state: marker,
        total_in: 77,
        ..Default::default()
    };
    // From a stream that isn't one.
    let mut bad = z_stream::default();
    let mut d = fresh();
    assert_eq!(deflateCopy(st(&mut d), st(&mut bad)), Z_STREAM_ERROR);
    assert!(d.state.is_null() && d.total_in == 77);
    let mut d = fresh();
    assert_eq!(inflateCopy(st(&mut d), st(&mut bad)), Z_STREAM_ERROR);
    assert!(d.state.is_null() && d.total_in == 77);
    // When the allocator refuses.
    unsafe extern "C" fn refuse(_: *mut c_void, _: c_uint, _: c_uint) -> *mut c_void {
        ptr::null_mut()
    }
    let mut src = z_stream::default();
    assert_eq!(deflateInit_(st(&mut src), 6, v, SS), Z_OK);
    src.zalloc = Some(refuse);
    let mut d = fresh();
    assert_eq!(deflateCopy(st(&mut d), st(&mut src)), Z_MEM_ERROR);
    assert!(d.state.is_null() && d.total_in == 77);
    src.zalloc = Some(zcalloc);
    assert_eq!(deflateEnd(st(&mut src)), Z_OK);
    let mut src = z_stream::default();
    assert_eq!(inflateInit_(st(&mut src), v, SS), Z_OK);
    src.zalloc = Some(refuse);
    let mut d = fresh();
    assert_eq!(inflateCopy(st(&mut d), st(&mut src)), Z_MEM_ERROR);
    assert!(d.state.is_null() && d.total_in == 77);
    src.zalloc = Some(zcalloc);
    assert_eq!(inflateEnd(st(&mut src)), Z_OK);
}

/// deflateResetKeep in the middle of a stream: the input not yet compressed is dropped
/// and a new stream starts, with the window kept as its dictionary (zlib 1.4; 1.3.1 could read outside
/// the window). Level 9, 512-byte window, 5000 bytes deflated into 20, reset, level 0, then 100 bytes.
#[test]
fn deflate_reset_keep_mid_stream() {
    let data = sample(5100);
    let mut s = z_stream::default();
    assert_eq!(
        deflateInit2_(st(&mut s), 9, Z_DEFLATED, 9, 8, 0, ver(), SS),
        Z_OK
    );
    let mut out = vec![0u8; 1000];
    s.next_in = data.as_ptr().cast_mut();
    s.avail_in = 5000;
    s.next_out = out.as_mut_ptr();
    s.avail_out = 20;
    assert_eq!(deflate(st(&mut s), Z_NO_FLUSH), Z_OK);
    assert_eq!(deflateResetKeep(st(&mut s)), Z_OK);
    assert_eq!(deflateParams(st(&mut s), 0, 0), Z_OK);
    s.next_in = data[5000..].as_ptr().cast_mut();
    s.avail_in = 100;
    s.next_out = out.as_mut_ptr();
    s.avail_out = out.len() as c_uint;
    assert_eq!(deflate(st(&mut s), Z_FINISH), Z_STREAM_END);
    assert_eq!(s.total_out, 115, "as zlib 1.4");
    assert_ne!(
        out[1] & 0x20,
        0,
        "the kept window is the new stream's preset dictionary"
    );
    assert_eq!(deflateEnd(st(&mut s)), Z_OK);
}

/// An allocator that records its live blocks in the `Vec<*mut c_void>` that `opaque` points to.
unsafe extern "C" fn recording_alloc(
    opaque: *mut c_void,
    items: c_uint,
    size: c_uint,
) -> *mut c_void {
    // SAFETY: the caller is zlib, passing back the stream's opaque, which the test set to a live Vec.
    let live = unsafe { &mut *opaque.cast::<Vec<*mut c_void>>() };
    // SAFETY: plain allocation.
    let p = unsafe { zcalloc(ptr::null_mut(), items, size) };
    live.push(p);
    p
}
unsafe extern "C" fn recording_free(opaque: *mut c_void, p: *mut c_void) {
    // SAFETY: as in recording_alloc.
    let live = unsafe { &mut *opaque.cast::<Vec<*mut c_void>>() };
    live.retain(|&q| q != p);
    // SAFETY: p came from recording_alloc.
    unsafe { zcfree(ptr::null_mut(), p) };
}

#[test]
fn cross_kind_ends_and_bad_inflate_back_calls() {
    let v = ver();
    let n = size_of::<z_stream>() as c_int;
    unsafe {
        // inflateBackEnd frees whatever state it is given, an inflate state included.
        let mut s = z_stream::default();
        assert_eq!(inflateInit_(st(&mut s), v, n), Z_OK);
        assert_eq!(inflateUndermine(st(&mut s), 1), Z_DATA_ERROR);
        assert_eq!(inflateBackEnd(st(&mut s)), Z_OK);
        // inflateBack on a stream with no state, or an inflate state.
        let mut s = z_stream {
            zalloc: Some(zcalloc),
            zfree: Some(zcfree),
            ..Default::default()
        };
        assert_eq!(
            inflateBack(st(&mut s), None, ptr::null_mut(), None, ptr::null_mut()),
            Z_STREAM_ERROR
        );
        let mut s = z_stream::default();
        assert_eq!(inflateInit_(st(&mut s), v, n), Z_OK);
        assert_eq!(
            inflateBack(st(&mut s), None, ptr::null_mut(), None, ptr::null_mut()),
            Z_STREAM_ERROR
        );
        assert_eq!(inflateEnd(st(&mut s)), Z_OK);
        // inflateBack without callbacks.
        let mut window = vec![0u8; 1 << 15];
        let mut s = z_stream::default();
        assert_eq!(
            inflateBackInit_(st(&mut s), 15, window.as_mut_ptr(), v, n),
            Z_OK
        );
        assert_eq!(
            inflateBack(st(&mut s), None, ptr::null_mut(), None, ptr::null_mut()),
            Z_STREAM_ERROR
        );
        assert_eq!(inflateBackEnd(st(&mut s)), Z_OK);
        // inflateBackEnd given a deflate state frees the state block only, as zlib does (its buffers
        // leak, as in zlib). The allocator records the live blocks, so the test can free the leaked
        // buffers itself and Miri's leak check stays on.
        let mut live: Vec<*mut c_void> = Vec::new();
        let mut s = z_stream {
            zalloc: Some(recording_alloc),
            zfree: Some(recording_free),
            ..Default::default()
        };
        s.opaque = (&raw mut live).cast();
        assert_eq!(deflateInit_(st(&mut s), 6, v, n), Z_OK);
        let blocks = live.len();
        assert_eq!(inflateBackEnd(st(&mut s)), Z_OK);
        assert!(s.state.is_null());
        assert_eq!(live.len(), blocks - 1, "only the state block is freed");
        for p in live.drain(..) {
            zcfree(ptr::null_mut(), p);
        }
        // gzopen without a mode.
        assert!(
            crate::gz::gzopen(
                CStrArg::new(c"/dev/null".as_ptr()),
                CStrArg::new(ptr::null())
            )
            .is_null()
        );
    }
}

/// Every symbol zlib.map versions is defined, once, and nothing it keeps local is exported. (The map
/// lists only what zlib added after 1.2.0, and the local names; the rest are exported unversioned.)
#[test]
fn exports_match_zlib_map() {
    let map = include_str!("../zlib.map");
    let (mut global, mut local) = (Vec::new(), Vec::new());
    let mut is_global = true;
    for line in map.lines().map(str::trim) {
        match line {
            l if l.ends_with('{') || l == "global:" => is_global = true,
            "local:" => is_global = false,
            l if l.ends_with(';') && !l.starts_with('}') => {
                let name = l.trim_end_matches(';');
                if is_global {
                    global.push(name)
                } else {
                    local.push(name)
                }
            }
            _ => {}
        }
    }
    let have: Vec<&str> = [
        crate::adler32::EXPORTED,
        crate::compress::EXPORTED,
        crate::crc32::EXPORTED,
        crate::deflate::EXPORTED,
        crate::gz::EXPORTED,
        crate::infback::EXPORTED,
        crate::inflate::EXPORTED,
        crate::zutil::EXPORTED,
    ]
    .concat();
    let mut unique = have.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), have.len(), "a symbol is defined twice");
    assert_eq!(have.len(), 88, "zlib 1.3.1 exports 88 functions here");
    for name in global {
        assert!(
            have.contains(&name),
            "{name} is in zlib.map but not defined"
        );
    }
    for name in local.into_iter().filter(|n| !n.ends_with('*')) {
        assert!(
            !have.contains(&name),
            "{name} is local in zlib.map but exported"
        );
    }
}

#[test]
fn version_and_stream_size() {
    // zlib checks the caller's version (first character) and sizeof(z_stream) exactly: a larger or
    // smaller struct is a different ABI.
    let other = c"2.0";
    for (version, size, want) in [
        (ver(), SS, Z_OK),
        (ver(), SS + 8, Z_VERSION_ERROR),
        (ver(), SS - 8, Z_VERSION_ERROR),
        // SAFETY: a NUL-terminated string.
        (unsafe { CStrArg::new(other.as_ptr()) }, SS, Z_VERSION_ERROR),
    ] {
        let mut s = z_stream::default();
        assert_eq!(deflateInit_(st(&mut s), 6, version, size), want);
        if want == Z_OK {
            assert_eq!(deflateEnd(st(&mut s)), Z_OK);
        }
        let mut s = z_stream::default();
        assert_eq!(inflateInit_(st(&mut s), version, size), want);
        if want == Z_OK {
            assert_eq!(inflateEnd(st(&mut s)), Z_OK);
        }
    }
}

#[test]
fn compile_flags_are_zlib_1_3_1s_for_this_target() {
    // uInt 4 bytes, uLong 8, voidpf 8, z_off_t 8 on the 64-bit targets supported: 1 + 2<<2 + 2<<4 + 2<<6.
    assert_eq!(zlibCompileFlags(), 0xa9);
}

/// inflateBackEnd needs only `zfree` and a state, as in zlib: with `zalloc` cleared after init it still
/// frees the state block, its own or an inflate state's, with the stream's `zfree`.
#[test]
fn inflate_back_end_needs_only_zfree() {
    let mut window = vec![0u8; 1 << 15];
    let mut live: Vec<*mut c_void> = Vec::new();
    let mut s = z_stream {
        zalloc: Some(recording_alloc),
        zfree: Some(recording_free),
        ..Default::default()
    };
    s.opaque = (&raw mut live).cast();
    // SAFETY: the window is 32 KiB and outlives the stream's use of it.
    assert_eq!(
        unsafe { inflateBackInit_(st(&mut s), 15, window.as_mut_ptr(), ver(), SS) },
        Z_OK
    );
    assert_eq!(live.len(), 1, "inflateBackInit allocates the state block");
    s.zalloc = None;
    assert_eq!(inflateBackEnd(st(&mut s)), Z_OK);
    assert!(s.state.is_null());
    assert!(live.is_empty(), "the state block is freed");

    // An inflate state with zalloc cleared: the block alone is freed, as zlib frees it. (With zalloc set,
    // inflateBackEnd ends an inflate state properly and frees its window too, which zlib leaks.)
    let mut s = z_stream {
        zalloc: Some(recording_alloc),
        zfree: Some(recording_free),
        ..Default::default()
    };
    s.opaque = (&raw mut live).cast();
    assert_eq!(inflateInit_(st(&mut s), ver(), SS), Z_OK);
    assert_eq!(
        live.len(),
        1,
        "inflateInit allocates only the state block; the window comes later"
    );
    s.zalloc = None;
    assert_eq!(inflateBackEnd(st(&mut s)), Z_OK);
    assert!(s.state.is_null());
    assert!(live.is_empty(), "the state block is freed");

    // Without zfree, zlib refuses.
    let mut s = z_stream::default();
    // SAFETY: as above.
    assert_eq!(
        unsafe { inflateBackInit_(st(&mut s), 15, window.as_mut_ptr(), ver(), SS) },
        Z_OK
    );
    let zfree = s.zfree.take();
    assert_eq!(inflateBackEnd(st(&mut s)), Z_STREAM_ERROR);
    assert!(!s.state.is_null());
    s.zfree = zfree;
    assert_eq!(inflateBackEnd(st(&mut s)), Z_OK);
}

/// deflateSetHeader needs a gzip stream whose trailer isn't written yet: zlib checks `wrap == 2`, and
/// deflate negates `wrap` when it writes the trailer, until a reset.
#[test]
fn deflate_set_header_is_refused_once_the_gzip_trailer_is_written() {
    let mut h = gz_header::default();
    let mut s = z_stream::default();
    assert_eq!(deflateInit2_(st(&mut s), 6, 8, 31, 8, 0, ver(), SS), Z_OK);
    assert_eq!(deflateSetHeader(st(&mut s), hd(&mut h)), Z_OK);
    let mut out = [0u8; 64];
    s.next_out = out.as_mut_ptr();
    s.avail_out = out.len() as c_uint;
    assert_eq!(deflate(st(&mut s), Z_FINISH), Z_STREAM_END);
    assert_eq!(deflateSetHeader(st(&mut s), hd(&mut h)), Z_STREAM_ERROR);
    assert_eq!(deflateReset(st(&mut s)), Z_OK);
    assert_eq!(deflateSetHeader(st(&mut s), hd(&mut h)), Z_OK);
    assert_eq!(deflateEnd(st(&mut s)), Z_OK);
}

/// gzdopen refuses any negative descriptor, as zlib 1.4 does. Before, a write mode with -2 opened a
/// file named "<fd:-2>" in the current directory, which this test removes if it appears.
#[test]
fn gzdopen_refuses_negative_descriptors() {
    for fd in [-1, -2, -7] {
        // SAFETY: a NUL-terminated mode.
        let file = crate::gz::gzdopen(fd, unsafe { CStrArg::new(c"wb".as_ptr()) });
        let created = std::fs::remove_file(format!("<fd:{fd}>")).is_ok();
        assert!(file.is_null() && !created, "gzdopen({fd})");
    }
}
