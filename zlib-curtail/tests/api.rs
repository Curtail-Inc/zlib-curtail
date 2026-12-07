//! The public API: round trips in every format, zlib's exact output, streaming adapters, gzip headers,
//! dictionaries and errors.

use std::io::{Read, Write};

use zlib_curtail::{
    Adler32, Compression, Crc32, Decoder, Encoder, Error, Flush, Format, GzHeader, Status,
    Strategy, adler32, compress, crc32, decompress, read, write,
};

fn sample(n: usize) -> Vec<u8> {
    (0..n as u32)
        .map(|i| {
            if i % 11 < 7 {
                b"the quick brown fox "[(i % 20) as usize]
            } else {
                (i.wrapping_mul(2654435761) >> 24) as u8
            }
        })
        .collect()
}

#[test]
fn round_trips_every_format_level_and_strategy() {
    let data = sample(50_000);
    for format in [Format::Zlib, Format::Gzip, Format::Raw] {
        for level in 0..=9 {
            for strategy in [
                Strategy::Default,
                Strategy::Filtered,
                Strategy::HuffmanOnly,
                Strategy::Rle,
                Strategy::Fixed,
            ] {
                let mut enc = Encoder::builder(format)
                    .level(Compression::new(level))
                    .strategy(strategy)
                    .build()
                    .unwrap();
                let mut z = Vec::with_capacity(enc.bound(data.len() as u64) as usize);
                let p = enc.compress_vec(&data, &mut z, Flush::Finish).unwrap();
                assert_eq!((p.status, p.consumed), (Status::StreamEnd, data.len()));
                assert_eq!(
                    decompress(&z, format).unwrap(),
                    data,
                    "{format:?} {level} {strategy:?}"
                );
            }
        }
    }
}

#[test]
fn output_is_zlibs() {
    // zlib 1.3.1, compress2(level 6) and deflate with windowBits -15 / 31, of b"hello".
    assert_eq!(
        compress(b"hello", Compression::DEFAULT, Format::Zlib),
        [
            0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x06, 0x2c, 0x02, 0x15
        ]
    );
    assert_eq!(
        compress(b"hello", Compression::DEFAULT, Format::Raw),
        [0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00]
    );
    let gz = compress(b"hello", Compression::DEFAULT, Format::Gzip);
    // The operating system byte is zlib's on this platform: 19 on Apple platforms, 3 (Unix) elsewhere.
    let os = if cfg!(target_vendor = "apple") { 19 } else { 3 };
    assert_eq!(&gz[..10], [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, os]);
    assert_eq!(&gz[gz.len() - 8..], [0x86, 0xa6, 0x10, 0x36, 5, 0, 0, 0]);
}

#[test]
fn auto_detects_zlib_and_gzip() {
    for format in [Format::Zlib, Format::Gzip] {
        let z = compress(b"either", Compression::FAST, format);
        assert_eq!(decompress(&z, Format::Auto).unwrap(), b"either");
    }
}

#[test]
fn checksums() {
    assert_eq!(crc32(b""), 0);
    assert_eq!(adler32(b""), 1);
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    let data = sample(10_000);
    let (a, b) = data.split_at(3_333);
    let mut c = Crc32::new();
    c.update(a).combine(Crc32::new().update(b));
    assert_eq!((c.value(), c.len()), (crc32(&data), data.len() as u64));
    let mut d = Adler32::new();
    d.update(a).combine(Adler32::new().update(b));
    assert_eq!(d.value(), adler32(&data));
}

#[test]
fn byte_at_a_time_buffers() {
    let data = sample(5_000);
    let z = compress(&data, Compression::BEST, Format::Zlib);
    let mut dec = Decoder::new(Format::Zlib);
    let (mut at, mut out, mut byte) = (0, Vec::new(), [0u8; 1]);
    loop {
        let p = dec
            .decompress(&z[at..(at + 1).min(z.len())], &mut byte, Flush::None)
            .unwrap();
        at += p.consumed;
        out.extend_from_slice(&byte[..p.produced]);
        if p.status == Status::StreamEnd {
            break;
        }
    }
    assert_eq!(out, data);
    assert_eq!(
        (dec.total_in(), dec.total_out()),
        (z.len() as u64, data.len() as u64)
    );
}

#[test]
fn read_and_write_adapters() {
    let data = sample(200_000);
    for format in [Format::Zlib, Format::Gzip, Format::Raw] {
        let mut z = Vec::new();
        read::Encoder::new(&data[..], Compression::DEFAULT, format)
            .read_to_end(&mut z)
            .unwrap();
        assert_eq!(
            z,
            compress(&data, Compression::DEFAULT, format),
            "read::Encoder is the same stream"
        );

        let mut w = write::Encoder::new(Vec::new(), Compression::DEFAULT, format);
        for chunk in data.chunks(777) {
            w.write_all(chunk).unwrap();
        }
        assert_eq!(w.finish().unwrap(), z, "write::Encoder is the same stream");

        let mut back = Vec::new();
        read::Decoder::new(&z[..], format)
            .read_to_end(&mut back)
            .unwrap();
        assert_eq!(back, data);

        let mut wd = write::Decoder::new(Vec::new(), format);
        for chunk in z.chunks(1000) {
            wd.write_all(chunk).unwrap();
        }
        assert_eq!(wd.finish().unwrap(), data);
    }
}

#[test]
fn flushed_output_decodes_up_to_the_flush() {
    let mut w = write::Encoder::new(Vec::new(), Compression::DEFAULT, Format::Zlib);
    w.write_all(b"first part").unwrap();
    w.flush().unwrap();
    let so_far = w.get_ref().clone();
    let mut dec = Decoder::new(Format::Zlib);
    let mut out = [0u8; 64];
    let p = dec.decompress(&so_far, &mut out, Flush::None).unwrap();
    assert_eq!(&out[..p.produced], b"first part");
}

#[test]
fn gzip_header_round_trip() {
    let header = GzHeader {
        name: Some(b"notes.txt".to_vec()),
        comment: Some(b"a comment".to_vec()),
        extra: Some(vec![1, 2, 3, 4]),
        mtime: 1_700_000_000,
        os: 3,
        text: true,
        header_crc: true,
    };
    let mut enc = Encoder::builder(Format::Gzip)
        .gzip_header(header.clone())
        .build()
        .unwrap();
    let mut z = Vec::with_capacity(256);
    assert_eq!(
        enc.compress_vec(b"body", &mut z, Flush::Finish)
            .unwrap()
            .status,
        Status::StreamEnd
    );
    let mut dec = Decoder::new(Format::Auto);
    assert_eq!(dec.gzip_header(), None);
    let mut out = [0u8; 16];
    let p = dec.decompress(&z, &mut out, Flush::None).unwrap();
    assert_eq!(
        (p.status, &out[..p.produced]),
        (Status::StreamEnd, &b"body"[..])
    );
    assert_eq!(dec.gzip_header(), Some(header));
}

#[test]
fn preset_dictionary() {
    let dict = b"common words that appear in every message: hello world";
    let mut enc = Encoder::builder(Format::Zlib)
        .dictionary(dict)
        .build()
        .unwrap();
    let mut z = Vec::with_capacity(128);
    enc.compress_vec(b"hello world, hello world", &mut z, Flush::Finish)
        .unwrap();

    // Asked for, then supplied: the call that asked reports what it consumed.
    let mut dec = Decoder::new(Format::Zlib);
    let mut out = [0u8; 64];
    let p = dec.decompress(&z, &mut out, Flush::None).unwrap();
    assert_eq!(
        (p.status, p.produced),
        (Status::NeedDictionary(adler32(dict)), 0)
    );
    assert_eq!(dec.set_dictionary(b"wrong"), Err(Error::Dictionary));
    dec.set_dictionary(dict).unwrap();
    let q = dec
        .decompress(&z[p.consumed..], &mut out, Flush::None)
        .unwrap();
    assert_eq!(
        (q.status, &out[..q.produced]),
        (Status::StreamEnd, &b"hello world, hello world"[..])
    );

    // Given in advance: applied when asked for, and again after a reset.
    let mut dec = Decoder::new(Format::Zlib).with_dictionary(dict).unwrap();
    for _ in 0..2 {
        let p = dec.decompress(&z, &mut out, Flush::None).unwrap();
        assert_eq!(
            (p.status, p.consumed, &out[..p.produced]),
            (Status::StreamEnd, z.len(), &b"hello world, hello world"[..])
        );
        dec.reset();
    }
    let mut back = Vec::new();
    read::Decoder::with_decoder(
        &z[..],
        Decoder::new(Format::Zlib).with_dictionary(dict).unwrap(),
    )
    .read_to_end(&mut back)
    .unwrap();
    assert_eq!(back, b"hello world, hello world");

    // Without it, the adapters and the one-call function fail.
    assert_eq!(
        decompress(&z, Format::Zlib),
        Err(Error::NeedDictionary(adler32(dict)))
    );
    let e = read::Decoder::new(&z[..], Format::Zlib)
        .read_to_end(&mut Vec::new())
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);

    // Raw streams take it before the data, and keep it across a reset.
    let mut enc = Encoder::builder(Format::Raw)
        .dictionary(dict)
        .build()
        .unwrap();
    let mut r = Vec::with_capacity(128);
    enc.compress_vec(b"hello world again", &mut r, Flush::Finish)
        .unwrap();
    let mut dec = Decoder::new(Format::Raw).with_dictionary(dict).unwrap();
    for _ in 0..2 {
        let p = dec.decompress(&r, &mut out, Flush::None).unwrap();
        assert_eq!(
            (p.status, &out[..p.produced]),
            (Status::StreamEnd, &b"hello world again"[..])
        );
        dec.reset();
    }
}

#[test]
fn errors() {
    assert_eq!(
        decompress(b"not compressed", Format::Zlib),
        Err(Error::Data("incorrect header check"))
    );
    let mut z = compress(&sample(1000), Compression::DEFAULT, Format::Zlib);
    let n = z.len();
    z[n - 1] ^= 1;
    assert_eq!(
        decompress(&z, Format::Zlib),
        Err(Error::Data("incorrect data check"))
    );
    assert_eq!(
        decompress(&z[..n / 2], Format::Zlib),
        Err(Error::Data("unexpected end of stream"))
    );
    assert!(Encoder::builder(Format::Auto).build().is_err());
    assert_eq!(
        Encoder::builder(Format::Zlib)
            .window_bits(16)
            .build()
            .unwrap_err(),
        Error::Parameter
    );
    assert_eq!(
        Decoder::with_window_bits(Format::Zlib, 7).unwrap_err(),
        Error::Parameter
    );
    let mut truncated = Vec::new();
    let e = read::Decoder::new(&z[..n / 2], Format::Zlib)
        .read_to_end(&mut truncated)
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[test]
fn reset_and_params() {
    let mut enc = Encoder::new(Compression::FAST, Format::Zlib);
    let mut z1 = Vec::with_capacity(1024);
    enc.compress_vec(b"one", &mut z1, Flush::Finish).unwrap();
    enc.reset();
    let mut z2 = Vec::with_capacity(1024);
    enc.compress_vec(b"one", &mut z2, Flush::Finish).unwrap();
    assert_eq!(z1, z2);

    let data = sample(20_000);
    let mut enc = Encoder::new(Compression::FAST, Format::Zlib);
    let mut z = Vec::with_capacity(64 * 1024);
    let (a, b) = data.split_at(10_000);
    enc.compress_vec(a, &mut z, Flush::None).unwrap();
    let mut room = [0u8; 32 * 1024];
    let p = enc
        .set_params(Compression::BEST, Strategy::Filtered, &mut room)
        .unwrap();
    assert_eq!(p.status, Status::Ok);
    z.extend_from_slice(&room[..p.produced]);
    enc.compress_vec(b, &mut z, Flush::Finish).unwrap();
    assert_eq!(decompress(&z, Format::Zlib).unwrap(), data);
}

#[test]
fn params_with_little_output_room_keeps_every_byte_written() {
    let data = sample(200_000);
    let mut enc = Encoder::new(Compression::FAST, Format::Zlib);
    let mut z = Vec::new();
    let mut out = [0u8; 1000];
    // One call that fills `out`, so compressed output is still waiting when the settings change.
    let p = enc.compress(&data, &mut out, Flush::None).unwrap();
    assert_eq!(p.produced, out.len());
    z.extend_from_slice(&out);
    let mut input = &data[p.consumed..];

    let mut room = [0u8; 16];
    let mut buf_errors = 0;
    loop {
        let p = enc
            .set_params(Compression::BEST, Strategy::Default, &mut room)
            .unwrap();
        assert_eq!(p.consumed, 0);
        z.extend_from_slice(&room[..p.produced]);
        match p.status {
            Status::BufError => buf_errors += 1,
            Status::Ok => break,
            s => panic!("set_params ended with {s:?}"),
        }
    }
    assert!(
        buf_errors > 0,
        "16 bytes of room should not have been enough to complete the old settings' output"
    );

    loop {
        let p = enc.compress(input, &mut out, Flush::Finish).unwrap();
        z.extend_from_slice(&out[..p.produced]);
        input = &input[p.consumed..];
        if p.status == Status::StreamEnd {
            break;
        }
    }
    assert_eq!(decompress(&z, Format::Zlib).unwrap(), data);
}

#[test]
fn encoder_window_bits_outside_8_to_15_is_a_parameter_error_in_every_format() {
    for format in [Format::Zlib, Format::Gzip, Format::Raw] {
        for bits in [0, 7, 16, 24, 25, 31, 32, 255] {
            assert_eq!(
                Encoder::builder(format)
                    .window_bits(bits)
                    .build()
                    .unwrap_err(),
                Error::Parameter,
                "{format:?} {bits}"
            );
        }
        for bits in 9..=15 {
            let mut enc = Encoder::builder(format).window_bits(bits).build().unwrap();
            let mut z = Vec::with_capacity(1024);
            enc.compress_vec(b"window", &mut z, Flush::Finish).unwrap();
            assert_eq!(
                decompress(&z, format).unwrap(),
                b"window",
                "{format:?} {bits}"
            );
        }
    }
    // 8 is zlib's only: it is made 9, and raw and gzip streams refuse it.
    assert!(
        Encoder::builder(Format::Zlib)
            .window_bits(8)
            .build()
            .is_ok()
    );
    assert_eq!(
        Encoder::builder(Format::Raw)
            .window_bits(8)
            .build()
            .unwrap_err(),
        Error::Parameter
    );
    assert_eq!(
        Encoder::builder(Format::Gzip)
            .window_bits(8)
            .build()
            .unwrap_err(),
        Error::Parameter
    );
}

#[test]
fn decoder_window_bits_outside_8_to_15_is_a_parameter_error_in_every_format() {
    for format in [Format::Zlib, Format::Gzip, Format::Raw, Format::Auto] {
        for bits in [0, 7, 16, 24, 25, 31, 32, 255] {
            assert_eq!(
                Decoder::with_window_bits(format, bits).unwrap_err(),
                Error::Parameter,
                "{format:?} {bits}"
            );
        }
        for bits in 8..=15 {
            assert!(
                Decoder::with_window_bits(format, bits).is_ok(),
                "{format:?} {bits}"
            );
        }
    }
}

#[test]
fn checksum_lengths_wrap_at_2_to_the_64() {
    let mut crc = Crc32::from_value(0x1234, u64::MAX);
    crc.update(b"x");
    assert_eq!(crc.len(), 0);
    let mut crc = Crc32::from_value(0x1234, u64::MAX);
    crc.combine(&Crc32::from_value(0x5678, 2));
    assert_eq!(crc.len(), 1);
    let mut adler = Adler32::from_value(0x1234, u64::MAX);
    adler.update(b"x");
    assert_eq!(adler.len(), 0);
    let mut adler = Adler32::from_value(0x1234, u64::MAX);
    adler.combine(&Adler32::from_value(0x5678, 2));
    assert_eq!(adler.len(), 1);
}

#[test]
fn combine_is_correct_for_lengths_of_2_to_the_63_and_above() {
    // Appending 2^63 bytes is the same as appending 2^62 bytes twice.
    let half = 1u64 << 62;
    let mut whole = Crc32::from_value(0xdead_beef, 5);
    whole.combine(&Crc32::from_value(0x1234_5678, half * 2));
    let mut halves = Crc32::from_value(0xdead_beef, 5);
    halves
        .combine(&Crc32::from_value(0, half))
        .combine(&Crc32::from_value(0x1234_5678, half));
    assert_eq!(whole.value(), halves.value());
    assert_eq!(whole.len(), halves.len());

    let mut whole = Crc32::from_value(0xdead_beef, 0);
    whole.combine(&Crc32::from_value(0x1234_5678, u64::MAX));
    let mut parts = Crc32::from_value(0xdead_beef, 0);
    parts
        .combine(&Crc32::from_value(0, half))
        .combine(&Crc32::from_value(0, half))
        .combine(&Crc32::from_value(0, half));
    parts.combine(&Crc32::from_value(0x1234_5678, half - 1));
    assert_eq!(whole.value(), parts.value());

    // Adler-32 depends on the length only modulo 65521.
    let mut big = Adler32::from_value(0x0123_4567, 5);
    big.combine(&Adler32::from_value(0x89ab_cdef, 1 << 63));
    let mut small = Adler32::from_value(0x0123_4567, 5);
    small.combine(&Adler32::from_value(0x89ab_cdef, (1u64 << 63) % 65521));
    assert_eq!(big.value(), small.value());
    assert_ne!(big.value(), 0xffff_ffff);

    // Values from zlib 1.3.1's crc32_combine/adler32_combine, composed in 2^62-byte pieces, and from a
    // separate GF(2) computation of x^(8n) mod the CRC polynomial.
    for (len, crc, adler) in [
        (1u64 << 63, 0xa263_7f8a, 0x04f1_1364),
        (u64::MAX, 0xcc99_e897, 0x399f_1364),
    ] {
        let mut c = Crc32::from_value(0xdead_beef, 0);
        c.combine(&Crc32::from_value(0x1234_5678, len));
        let mut a = Adler32::from_value(0x0123_4567, 0);
        a.combine(&Adler32::from_value(0x89ab_cdef, len));
        assert_eq!((c.value(), a.value()), (crc, adler), "length {len}");
    }
}

#[test]
fn decoder_dictionary_is_refused_for_gzip_and_used_by_auto_on_a_zlib_stream() {
    assert_eq!(
        Decoder::new(Format::Gzip)
            .with_dictionary(b"abc")
            .unwrap_err(),
        Error::Parameter
    );
    assert!(Decoder::new(Format::Zlib).with_dictionary(b"abc").is_ok());
    assert!(Decoder::new(Format::Raw).with_dictionary(b"abc").is_ok());

    let dict = b"words that are common in every message";
    let mut z = Vec::with_capacity(64);
    Encoder::builder(Format::Zlib)
        .dictionary(dict)
        .build()
        .unwrap()
        .compress_vec(b"common words", &mut z, Flush::Finish)
        .unwrap();
    let mut dec = Decoder::new(Format::Auto).with_dictionary(dict).unwrap();
    let mut out = [0u8; 64];
    let p = dec.decompress(&z, &mut out, Flush::None).unwrap();
    assert_eq!(
        (p.status, &out[..p.produced]),
        (Status::StreamEnd, &b"common words"[..])
    );
}

#[test]
fn default_gzip_header_has_the_os_code_of_a_stream_without_one() {
    let gzip = |header: Option<GzHeader>| {
        let mut b = Encoder::builder(Format::Gzip);
        if let Some(h) = header {
            b = b.gzip_header(h);
        }
        let mut z = Vec::with_capacity(256);
        b.build()
            .unwrap()
            .compress_vec(b"os", &mut z, Flush::Finish)
            .unwrap();
        z
    };
    let default = gzip(Some(GzHeader::default()));
    assert_eq!(default, gzip(None));
    assert_ne!(default[9], 0);
    assert_eq!(GzHeader::default().os, default[9]);
    assert_eq!(
        gzip(Some(GzHeader {
            name: Some(b"n".to_vec()),
            ..Default::default()
        }))[9],
        default[9]
    );
}
