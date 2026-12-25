// SPDX-FileCopyrightText: Copyright (C) 1991-1998, Thomas G. Lane.
// SPDX-FileCopyrightText: Modification developed 2002-2018 by Guido Vollbeding.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2020, 2022, 2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 1991-1996, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright 2009 Pierre Ossman <ossman@cendio.se> for Cendio AB
// SPDX-FileCopyrightText: Copyright (C) 2010, 2015-2016, 2022, 2024-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015, Google, Inc.
// SPDX-FileCopyrightText: Copyright (C) 2019-2020, Arm Limited.
// SPDX-FileCopyrightText: Copyright (C) 1991-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Modified 2011 by Guido Vollbeding.
// SPDX-FileCopyrightText: Copyright (C) 2009, 2011-2012, 2014-2015, 2022, 2024-2025, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2013, Linaro Limited.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// The reference transforms in `mod reference` are derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jidctint.c
//     src/jdsample.c
//     src/jdcolor.c

use super::*;

/// The decoder's output stages as first written: the reference of the faster ones.
mod reference {
    use super::super::*;

    /// libjpeg's slow-but-accurate integer IDCT (`jpeg_idct_islow`), with its output range limiting.
    pub(super) fn idct_islow(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
        const CONST_BITS: i32 = 13;
        const PASS1_BITS: i32 = 2;
        const F_0_298631336: i64 = 2446;
        const F_0_390180644: i64 = 3196;
        const F_0_541196100: i64 = 4433;
        const F_0_765366865: i64 = 6270;
        const F_0_899976223: i64 = 7373;
        const F_1_175875602: i64 = 9633;
        const F_1_501321110: i64 = 12299;
        const F_1_847759065: i64 = 15137;
        const F_1_961570560: i64 = 16069;
        const F_2_053119869: i64 = 16819;
        const F_2_562915447: i64 = 20995;
        const F_3_072711026: i64 = 25172;
        let descale = |x: i64, n: i32| (x + (1i64 << (n - 1))) >> n;
        // The even and odd parts of a one-dimensional IDCT of `x` (0 to 7).
        let butterfly = |x: [i64; 8]| -> [i64; 8] {
            let (z2, z3) = (x[2], x[6]);
            let z1 = (z2 + z3) * F_0_541196100;
            let tmp2 = z1 + z3 * -F_1_847759065;
            let tmp3 = z1 + z2 * F_0_765366865;
            let tmp0 = (x[0] + x[4]) << CONST_BITS;
            let tmp1 = (x[0] - x[4]) << CONST_BITS;
            let (tmp10, tmp13, tmp11, tmp12) = (tmp0 + tmp3, tmp0 - tmp3, tmp1 + tmp2, tmp1 - tmp2);
            let (mut t0, mut t1, mut t2, mut t3) = (x[7], x[5], x[3], x[1]);
            let (z1, z2, z3, z4) = (t0 + t3, t1 + t2, t0 + t2, t1 + t3);
            let z5 = (z3 + z4) * F_1_175875602;
            t0 *= F_0_298631336;
            t1 *= F_2_053119869;
            t2 *= F_3_072711026;
            t3 *= F_1_501321110;
            let (z1, z2) = (z1 * -F_0_899976223, z2 * -F_2_562915447);
            let (z3, z4) = (z3 * -F_1_961570560 + z5, z4 * -F_0_390180644 + z5);
            t0 += z1 + z3;
            t1 += z2 + z4;
            t2 += z2 + z3;
            t3 += z1 + z4;
            [tmp10 + t3, tmp11 + t2, tmp12 + t1, tmp13 + t0, tmp13 - t0, tmp12 - t1, tmp11 - t2, tmp10 - t3]
        };
        let mut ws = [0i64; 64];
        for col in 0..8 {
            let x: [i64; 8] = std::array::from_fn(|r| coef[r * 8 + col] as i64 * q[r * 8 + col] as i64);
            let y = butterfly(x);
            for r in 0..8 {
                ws[r * 8 + col] = descale(y[r], CONST_BITS - PASS1_BITS) as i32 as i64;
            }
        }
        for row in 0..8 {
            let x: [i64; 8] = std::array::from_fn(|c| ws[row * 8 + c]);
            let y = butterfly(x);
            for c in 0..8 {
                out[row * stride + c] = range_limit(descale(y[c], CONST_BITS + PASS1_BITS + 3) as i32);
            }
        }
    }

    /// libjpeg's post-IDCT range limiting, as its table reads.
    pub(super) fn range_limit(v: i32) -> u8 {
        match v & 1023 {
            i @ 0..=127 => (i + 128) as u8,
            128..=511 => 255,
            512..=895 => 0,
            i => (i - 896) as u8,
        }
    }

    /// Upsamples the components to the image size (libjpeg's fancy upsampling) and converts colours.
    pub(super) fn output(width: usize, height: usize, comps: &[Component], color: Color) -> Result<Image> {
        let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
        let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
        let planes: Vec<Vec<u8>> =
            comps.iter().map(|c| upsample(c, hmax / c.h.max(1), vmax / c.v.max(1), width, height)).collect::<Result<_>>()?;
        let n = comps.len();
        let mut data = zeroed(&[width, height, n], "a JPEG image")?;
        for (k, p) in planes.iter().enumerate() {
            for (i, v) in p.iter().enumerate() {
                data[i * n + k] = *v;
            }
        }
        if n == 3 && color == Color::Rgb {
            ycc_to_rgb(&mut data);
        }
        Ok(Image { width, height, components: n, data })
    }

    /// A component's samples at the image's size, `width` x `height`: copied, or upsampled by
    /// `hs` x `vs` as libjpeg does by default (`jdsample.c`: triangle filters for 2x1, 2x2 and 1x2,
    /// replication otherwise), its edge rows repeated beyond the image.
    fn upsample(c: &Component, hs: usize, vs: usize, width: usize, height: usize) -> Result<Vec<u8>> {
        let stride = c.bw * 8;
        let (w, h) = (c.w, c.hgt);
        // A row of the component, its index clamped to the rows it holds.
        let row = |r: isize| -> &[u8] {
            let r = r.clamp(0, h as isize - 1) as usize;
            &c.plane[r * stride..r * stride + w]
        };
        let mut out = zeroed(&[width, height], "a JPEG component")?;
        let mut put_row = |r: usize, vals: &[u8]| {
            if r < height {
                let n = width.min(vals.len());
                out[r * width..r * width + n].copy_from_slice(&vals[..n]);
            }
        };
        let fancy = w > 2;
        match (hs, vs) {
            (1, 1) => (0..h).for_each(|r| put_row(r, row(r as isize))),
            (2, 1) if fancy => {
                for r in 0..h {
                    let i = row(r as isize);
                    let mut o = Vec::with_capacity(2 * w);
                    o.push(i[0]);
                    o.push(((i[0] as u32 * 3 + i[1] as u32 + 2) >> 2) as u8);
                    for x in 1..w - 1 {
                        let v = i[x] as u32 * 3;
                        o.push(((v + i[x - 1] as u32 + 1) >> 2) as u8);
                        o.push(((v + i[x + 1] as u32 + 2) >> 2) as u8);
                    }
                    o.push(((i[w - 1] as u32 * 3 + i[w - 2] as u32 + 1) >> 2) as u8);
                    o.push(i[w - 1]);
                    put_row(r, &o);
                }
            }
            (2, 2) if fancy => {
                for r in 0..h {
                    for v in 0..2 {
                        let i0 = row(r as isize);
                        let i1 = row(if v == 0 { r as isize - 1 } else { r as isize + 1 });
                        let sum = |x: usize| i0[x] as u32 * 3 + i1[x] as u32;
                        let mut o = Vec::with_capacity(2 * w);
                        let first = sum(0);
                        let (mut last, mut this) = (first, sum(1));
                        o.push(((first * 4 + 8) >> 4) as u8);
                        o.push(((first * 3 + this + 7) >> 4) as u8);
                        for x in 2..w {
                            let next = sum(x);
                            o.push(((this * 3 + last + 8) >> 4) as u8);
                            o.push(((this * 3 + next + 7) >> 4) as u8);
                            (last, this) = (this, next);
                        }
                        o.push(((this * 3 + last + 8) >> 4) as u8);
                        o.push(((this * 4 + 7) >> 4) as u8);
                        put_row(2 * r + v, &o);
                    }
                }
            }
            (1, 2) => {
                for r in 0..h {
                    for v in 0..2 {
                        let i0 = row(r as isize);
                        let i1 = row(if v == 0 { r as isize - 1 } else { r as isize + 1 });
                        let bias = if v == 0 { 1 } else { 2 };
                        let o: Vec<u8> = (0..w).map(|x| ((i0[x] as u32 * 3 + i1[x] as u32 + bias) >> 2) as u8).collect();
                        put_row(2 * r + v, &o);
                    }
                }
            }
            _ => {
                // Replication.
                for r in 0..h {
                    let i = row(r as isize);
                    let o: Vec<u8> = i.iter().flat_map(|v| std::iter::repeat_n(*v, hs)).collect();
                    for k in 0..vs {
                        put_row(r * vs + k, &o);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Converts YCbCr samples to RGB in place, with libjpeg's fixed-point tables (`jdcolor.c`).
    pub(super) fn ycc_to_rgb(v: &mut [u8]) {
        const SCALEBITS: i32 = 16;
        const ONE_HALF: i32 = 1 << (SCALEBITS - 1);
        let fix = |x: f64| (x * (1i64 << SCALEBITS) as f64 + 0.5) as i32;
        let (cr_r, cb_b, cr_g, cb_g) = (fix(1.40200), fix(1.77200), fix(0.71414), fix(0.34414));
        for px in v.as_chunks_mut::<3>().0 {
            let y = px[0] as i32;
            let (cb, cr) = (px[1] as i32 - 128, px[2] as i32 - 128);
            let r = y + ((cr_r * cr + ONE_HALF) >> SCALEBITS);
            let g = y + ((-cb_g * cb + ONE_HALF - cr_g * cr) >> SCALEBITS);
            let b = y + ((cb_b * cb + ONE_HALF) >> SCALEBITS);
            px[0] = r.clamp(0, 255) as u8;
            px[1] = g.clamp(0, 255) as u8;
            px[2] = b.clamp(0, 255) as u8;
        }
    }
}

#[test]
fn duplicate_frame_cannot_bypass_header_preflight() {
    let sof = |size: u16| {
        let mut raw = vec![0xff, 0xc0, 0, 11, 8];
        raw.extend_from_slice(&size.to_be_bytes());
        raw.extend_from_slice(&size.to_be_bytes());
        raw.extend_from_slice(&[1, 1, 0x11, 0]);
        raw
    };
    let stream = [vec![0xff, 0xd8], sof(1), sof(65535), vec![0xff, 0xd9]].concat();
    assert_eq!(frame_dimensions(&stream).unwrap(), (1, 1, 1));
    assert!(matches!(decode(&stream, Color::Raw), Err(super::DecodeError::InvalidData(e)) if e == "multiple JPEG frame headers"));
}

#[test]
fn ycc_converts_as_libjpeg() {
    // Grey stays grey; saturated chroma, worked out with libjpeg's tables.
    assert_eq!([ycc(128, 128, 128), ycc(0, 0, 255), ycc(255, 255, 0)], [[128, 128, 128], [178, 0, 0], [76, 255, 255]]);
    // Every sample, as the arithmetic gives it.
    let (cb, cr): (Vec<u8>, Vec<u8>) = (0..1u32 << 16).map(|i| ((i >> 8) as u8, i as u8)).unzip();
    let mut row = vec![0; 3 << 16];
    for y in 0..=255u8 {
        let mut theirs: Vec<u8> = (0..1 << 16).flat_map(|i: u32| [y, (i >> 8) as u8, i as u8]).collect();
        let ours: Vec<u8> = theirs.as_chunks::<3>().0.iter().flat_map(|p| ycc(p[0], p[1], p[2])).collect();
        reference::ycc_to_rgb(&mut theirs);
        assert_eq!(ours, theirs, "Y {y}");
        // A row at a time, as the SIMD kernel converts it where the CPU has one.
        let ys = vec![y; 1 << 16];
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            assert_eq!(super::decode_simd::ycc_rgb_prefix(&ys, &cb, &cr, &mut row), 1 << 16);
            assert_eq!(row, theirs, "Y {y}, AVX2");
        }
        ycc_row(&ys, &cb, &cr, &mut row);
        assert_eq!(row, theirs, "Y {y}, by row");
    }
}

#[test]
fn range_limit_follows_libjpegs_table() {
    assert_eq!([-129, -128, 0, 127, 128, 511, 512].map(range_limit), [0, 0, 128, 255, 255, 255, 0]);
    // Every residue modulo 1024, and the extremes a corrupt stream's coefficients can reach.
    for v in (-1024..1024).chain([i32::MIN, i32::MIN + 1, i32::MAX - 128, i32::MAX - 127, i32::MAX]) {
        assert_eq!(range_limit(v), reference::range_limit(v), "{v}");
    }
}

#[test]
fn decodes_subsampled_and_restarted_streams() {
    // Images coded by another encoder, decoded within the rounding differences of another
    // decoder: every chroma subsampling libjpeg upsamples, with and without restart markers.
    let (w, h) = (37, 29);
    let rgb: Vec<u8> = (0..w * h).flat_map(|i| [(i * 7 % 256) as u8, (i / w * 8) as u8, (255 - i % w * 6) as u8]).collect();
    use jpeg_encoder::SamplingFactor as F;
    for (sampling, restart) in [(F::F_1_1, 0), (F::F_2_1, 3), (F::F_1_2, 0), (F::F_2_2, 1), (F::F_2_2, 0)] {
        let mut bytes = Vec::new();
        let mut enc = jpeg_encoder::Encoder::new(&mut bytes, 90);
        enc.set_sampling_factor(sampling);
        if restart > 0 {
            enc.set_restart_interval(restart);
        }
        enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).unwrap();
        let ours = decode(&bytes, Color::Auto).unwrap();
        assert_eq!((ours.width, ours.height, ours.components), (w, h, 3));
        let mut other = jpeg_decoder::Decoder::new(std::io::Cursor::new(&bytes));
        let theirs = other.decode().unwrap();
        let max = ours.data.iter().zip(&theirs).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        assert!(max <= 4, "{sampling:?}, restart {restart}: differs by {max}");
    }
    // Grey.
    let grey: Vec<u8> = (0..w * h).map(|i| (i * 3 % 256) as u8).collect();
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, 75).encode(&grey, w as u16, h as u16, jpeg_encoder::ColorType::Luma).unwrap();
    let ours = decode_file(&bytes).unwrap();
    assert_eq!((ours.width, ours.height, ours.components), (w, h, 1));
}

/// The wide refill reads the same bits as a byte-by-byte reader whatever its alignment: stuffed
/// `0xFF 0x00` pairs at every offset of an eight-byte window, then the marker that ends the
/// segment and the zero bits after it.
#[test]
fn wide_refill_reads_stuffed_streams_bit_for_bit() {
    for seed in 0..96u64 {
        let spacing = 1 + seed as usize % 11;
        let raw: Vec<u8> =
            noise(150 + seed as usize, seed).into_iter().enumerate().map(|(i, b)| if i % spacing == 0 { 0xff } else { b }).collect();
        let mut data: Vec<u8> = raw.iter().flat_map(|&b| if b == 0xff { vec![0xff, 0x00] } else { vec![b] }).collect();
        data.extend_from_slice(&[0xff, 0xd9]);
        let expected_bits: Vec<u8> =
            raw.iter().flat_map(|b| (0..8).rev().map(move |i| b >> i & 1)).chain(std::iter::repeat_n(0, 128)).collect();
        let widths = [1u32, 7, 3, 16, 5, 13, 8, 2, 11, 9, 24, 4];
        let mut bits = Bits::new(&data, 0);
        let mut at = 0usize;
        for n in widths.iter().cycle() {
            if at > raw.len() * 8 + 64 {
                break;
            }
            let want = expected_bits[at..at + *n as usize].iter().fold(0u32, |v, &b| v << 1 | b as u32);
            assert_eq!(bits.bits(*n), want, "seed {seed}, bit {at}");
            at += *n as usize;
        }
        assert!(bits.marker, "seed {seed}");
    }
}

/// Streams full of stuffed bytes (noise at quality 100) decode alike with the combined-lookup
/// block decoder of the whole-image reader and the streaming reader's per-symbol one, with and
/// without restart intervals, optimized Huffman tables (codes past the lookup) and subsampling.
#[test]
fn combined_lookup_decoder_matches_the_streaming_reader_on_noisy_streams() {
    use jpeg_encoder::SamplingFactor as F;
    let (w, h) = (61usize, 45usize);
    let rgb = noise(w * h * 3, 7);
    let (mut checked, mut stuffed) = (0, 0);
    for (sampling, restart, optimized, quality) in
        [(F::F_1_1, 0, false, 100), (F::F_1_1, 0, true, 100), (F::F_2_2, 5, false, 95), (F::F_2_1, 3, false, 60), (F::F_1_2, 0, false, 100)]
    {
        let mut bytes = Vec::new();
        let mut enc = jpeg_encoder::Encoder::new(&mut bytes, quality);
        enc.set_sampling_factor(sampling);
        enc.set_optimized_huffman_tables(optimized);
        if restart > 0 {
            enc.set_restart_interval(restart);
        }
        enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).unwrap();
        stuffed += bytes.windows(2).filter(|p| *p == [0xff, 0x00]).count();
        for color in [Color::Raw, Color::Rgb] {
            let eager = decode(&bytes, color).unwrap();
            let streaming = decode_streaming_bytes(&bytes, color).unwrap();
            assert!(eager.data == streaming.data, "{sampling:?}, restart {restart}, optimized {optimized}");
            checked += 1;
        }
        // Cut anywhere in the entropy-coded data, as libjpeg continues with zero bits: the two
        // readers still agree, errors included.
        for cut in (bytes.len() - 12..bytes.len()).chain((600..bytes.len()).step_by(37)) {
            let (eager, streaming) = (decode(&bytes[..cut], Color::Raw), decode_streaming_bytes(&bytes[..cut], Color::Raw));
            let what = format!("{sampling:?}, restart {restart}, cut {cut}");
            assert_eq!(eager.is_err(), streaming.is_err(), "{what}");
            if let (Ok(eager), Ok(streaming)) = (eager, streaming) {
                assert!(eager.data == streaming.data, "{what}");
            }
        }
    }
    assert_eq!(checked, 10);
    assert!(stuffed > 20, "{stuffed} stuffed bytes");
}

/// The block decoder's table entries and its fallbacks, on hand-built bits: a ZRL symbol (three
/// of them skip 48 coefficients), a code longer than the lookup (11 ones then a zero is 12 bits),
/// and a DC symbol above 11 (an error as before).
#[test]
fn combined_lookup_handles_zrl_long_codes_and_invalid_dc_sizes() {
    // DC: one 1-bit code for size 0. AC: three 2-bit codes, 00 = EOB, 01 = ZRL, 10 = run 0 size 1.
    let dc = Huffman::new(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], vec![0], false).unwrap();
    let ac = Huffman::new(&[0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], vec![0x00, 0xf0, 0x01], true).unwrap();
    // 0 (DC) 01 01 01 (ZRL x3) 10 1 (coefficient 1 at zigzag 49) 00 (EOB).
    let data = [0b0010_1011, 0b0100_0000, 0xff, 0xd9];
    let mut block = [0i32; 64];
    let mut pred = 5;
    Bits::new(&data, 0).decode_block(&dc, &ac, &mut pred, &mut block).unwrap();
    let mut expected = [0i32; 64];
    expected[0] = 5;
    expected[ZIGZAG[49]] = 1;
    assert_eq!(block, expected);

    // AC codes of 1 to 12 bits, one each: 0, 10, 110, ... The 12-bit code 111111111110 is symbol
    // 0x03 (size 3) and is not in the lookup; it reads the extra bits 101 = 5.
    let mut counts = [1u8; 16];
    counts[12..].fill(0);
    let values = vec![0x00, 0x01, 0x02, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x03];
    let ac = Huffman::new(&counts, values, true).unwrap();
    assert!(ac.combined.contains(&0), "a code past the lookup has no entry");
    // 0 (DC) 111111111110 101 0 (EOB).
    let data = [0b0111_1111, 0b1111_0101, 0b0100_0000, 0xff, 0xd9];
    let mut block = [0i32; 64];
    Bits::new(&data, 0).decode_block(&dc, &ac, &mut 0, &mut block).unwrap();
    let mut expected = [0i32; 64];
    expected[ZIGZAG[1]] = 5;
    assert_eq!(block, expected);

    // A DC symbol above 11 is an error.
    let dc_bad = Huffman::new(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], vec![12], false).unwrap();
    let data = [0u8; 8];
    assert!(Bits::new(&data, 0).decode_block(&dc_bad, &ac, &mut 0, &mut [0i32; 64]).is_err());
}

/// A table with more codes of one length than fit in that many bits is an error, not a panic.
#[test]
fn overfull_huffman_table_is_an_error() {
    let mut counts = [0u8; 16];
    counts[0] = 2;
    assert!(Huffman::new(&counts, vec![0, 1], true).is_ok());
    counts[0] = 3;
    assert!(Huffman::new(&counts, vec![0, 1, 2], true).is_err());
}

/// A scan naming a Huffman table beyond JPEG's four is an error, not a panic.
#[test]
fn scan_with_an_invalid_table_selector_is_an_error() {
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, 75).encode(&[128; 64], 8, 8, jpeg_encoder::ColorType::Luma).unwrap();
    assert!(decode(&bytes, Color::Auto).is_ok());
    // SOS: the marker, its length, the component count, then each component and its tables.
    let sos = bytes.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    bytes[sos + 6] = 0x44;
    let err = decode(&bytes, Color::Auto).err().unwrap();
    assert!(matches!(&err, super::DecodeError::InvalidData(message) if message.contains("selector")), "{err}");
}

/// The whole-image decoder reports a frame of another precision (a 12-bit `SOF1`) as invalid data.
#[test]
fn twelve_bit_frame_is_invalid_data_to_the_whole_image_decoder() {
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, 75).encode(&[128; 64], 8, 8, jpeg_encoder::ColorType::Luma).unwrap();
    // SOF0: the marker, its length, then the sample precision.
    let sof = bytes.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    bytes[sof + 1] = 0xc1;
    bytes[sof + 4] = 12;
    let err = decode(&bytes, Color::Auto).err().unwrap();
    assert!(matches!(&err, super::DecodeError::InvalidData(message) if message.contains("12-bit")), "{err}");
}

/// Pseudo-random bytes from `seed`.
fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..n)
        .map(|_| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 56) as u8
        })
        .collect()
}

/// The IDCT, with libjpeg's shortcuts for columns and rows without AC terms, gives the full
/// transform's samples: on blocks of every sparsity, coefficients as far out of range as a
/// stream can code included.
#[test]
fn idct_shortcuts_give_the_full_transform() {
    for seed in 0..4000u64 {
        let bytes = noise(64 * 3 + 64, seed);
        let mut coef = [0i32; 64];
        let mut q = [0u16; 64];
        for i in 0..64 {
            // Most coefficients zero, the more so the higher the seed's class.
            let keep = bytes[192 + i] as u64 % 8 < (seed % 8);
            let v = i16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]) as i32;
            coef[i] = match seed % 5 {
                _ if !keep && i > 0 => 0,
                0 => v,
                1 => v % 64,
                // A DC term as far out as its wrapping predictor reaches.
                2 if i == 0 => v.wrapping_mul(70_000),
                _ => v % 8,
            };
            q[i] = if seed % 3 == 0 { u16::from_le_bytes([bytes[128 + i], bytes[i]]) } else { 1 + bytes[128 + i] as u16 % 32 };
        }
        let (mut ours, mut theirs) = ([0u8; 64], [0u8; 64]);
        idct_islow(&coef, &q, &mut ours, 8);
        reference::idct_islow(&coef, &q, &mut theirs, 8);
        assert_eq!(ours, theirs, "seed {seed}: {coef:?} {q:?}");
    }
}

/// The SIMD kernels, where the CPU has them, give the scalar code's samples: the IDCT of blocks of
/// every sparsity with dequantized coefficients up to `LANES_MAX` in magnitude (all of them at
/// that bound on a quarter of the blocks), refused beyond it without a sample written; the
/// upsampled pairs of rows of every width up to several vectors, extremes included. Without AVX2
/// it checks only that the kernels decline; the x86-64 runners of the `ubuntu-latest` CI jobs have
/// it (AMD EPYC 7763, 9V45 and 9V74, Intel Xeon 6973P and 6975P, as the bench workflow records).
#[test]
fn simd_kernels_give_the_scalar_samples() {
    use super::decode_simd::{self, LANES_MAX};
    #[cfg(target_arch = "x86_64")]
    let simd = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let simd = false;
    for seed in 0..20_000u64 {
        let bytes = noise(64 * 4, seed);
        let (mut coef, mut q) = ([0i32; 64], [1u16; 64]);
        for i in 0..64 {
            if i > 0 && bytes[192 + i] as u64 % 8 >= seed % 9 {
                continue;
            }
            let v = i16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]) as i32;
            if seed % 4 == 0 {
                coef[i] = if v < 0 { -LANES_MAX } else { LANES_MAX };
            } else {
                q[i] = 1 + bytes[128 + i] as u16 % 16;
                coef[i] = v % (LANES_MAX + 1) / q[i] as i32;
            }
        }
        let (mut ours, mut theirs) = ([0u8; 64], [0u8; 64]);
        assert_eq!(decode_simd::try_idct_islow(&coef, &q, &mut ours, 8), simd, "seed {seed}");
        idct_islow_scalar(&coef, &q, &mut theirs, 8);
        if simd {
            assert_eq!(ours, theirs, "seed {seed}: {coef:?} {q:?}");
        }
    }
    // At the bound with each output sample's signs (those of its basis function, so that every
    // term adds to it), or their opposite: the largest values either pass reaches.
    let sign = |k: usize, at: usize| if (std::f64::consts::PI * ((2 * at + 1) * k) as f64 / 16.0).cos() < 0.0 { -1 } else { 1 };
    for (r, c, s) in (0..64).flat_map(|i| [(i / 8, i % 8, 1), (i / 8, i % 8, -1)]) {
        let coef: [i32; 64] = std::array::from_fn(|k| s * LANES_MAX * sign(k / 8, r) * sign(k % 8, c));
        let (mut ours, mut theirs) = ([0u8; 64], [0u8; 64]);
        assert_eq!(decode_simd::try_idct_islow(&coef, &[1; 64], &mut ours, 8), simd);
        idct_islow_scalar(&coef, &[1; 64], &mut theirs, 8);
        if simd {
            assert_eq!(ours, theirs, "sample ({r}, {c}), sign {s}");
        }
    }
    // Beyond the bound, as a coefficient or dequantized, or with a 16-bit table's quantizer above
    // 255 (even one it does not dequantize past): refused.
    let refused = [
        (LANES_MAX + 1, 1),
        (-LANES_MAX - 1, 1),
        (i32::MIN, 1),
        (i32::MIN, 255),
        (i32::MAX, 1),
        (LANES_MAX, 2),
        (600, 2),
        (1, 256),
        (0, 65535),
    ];
    for (k, qk) in refused {
        for at in [0, 9, 63] {
            let (mut coef, mut q) = ([0i32; 64], [1u16; 64]);
            (coef[at], q[at]) = (k, qk);
            let mut out = [7u8; 64];
            assert!(!decode_simd::try_idct_islow(&coef, &q, &mut out, 8), "{k} x {qk} at {at}");
            assert_eq!(out, [7; 64]);
        }
    }
    // Any coefficient of a quantizer of 0 is 0.
    let (mut coef, mut q, mut out) = ([0i32; 64], [1u16; 64], [7u8; 64]);
    (coef[0], coef[9], q[9], coef[63], q[63]) = (80, i32::MAX, 0, i32::MIN, 0);
    assert_eq!(decode_simd::try_idct_islow(&coef, &q, &mut out, 8), simd);
    assert_eq!(out, if simd { [138; 64] } else { [7; 64] });
    // A block of one coefficient is a DC term alone only when it is the first.
    for at in 0..64 {
        let mut coef = [0i32; 64];
        coef[at] = 700;
        let (mut ours, mut theirs) = ([0u8; 64], [0u8; 64]);
        idct_islow(&coef, &[1; 64], &mut ours, 8);
        reference::idct_islow(&coef, &[1; 64], &mut theirs, 8);
        assert_eq!(ours, theirs, "coefficient {at}");
    }
    for w in (3..300).chain([1000, 1027]) {
        for (i0, i1) in [(noise(w, w as u64), noise(w, w as u64 + 1)), (vec![255; w], vec![255; w]), (vec![255; w], vec![0; w])] {
            let pairs = w - 2;
            let expected = if simd { pairs / 16 * 16 } else { 0 };
            let mut o = vec![0u8; 2 * pairs];
            assert_eq!(decode_simd::h2v1_prefix(&i0, &mut o), expected, "width {w}");
            for k in 0..expected {
                let (a, b, c) = (i0[k] as u32, i0[k + 1] as u32, i0[k + 2] as u32);
                assert_eq!(o[2 * k..2 * k + 2], [((3 * b + a + 1) >> 2) as u8, ((3 * b + c + 2) >> 2) as u8], "h2v1, width {w}, {k}");
            }
            assert_eq!(decode_simd::h2v2_prefix(&i0, &i1, &mut o), expected, "width {w}");
            let sum = |x: usize| i0[x] as u32 * 3 + i1[x] as u32;
            for k in 0..expected {
                let (last, this, next) = (sum(k), sum(k + 1), sum(k + 2));
                assert_eq!(
                    o[2 * k..2 * k + 2],
                    [((3 * this + last + 8) >> 4) as u8, ((3 * this + next + 7) >> 4) as u8],
                    "h2v2, width {w}, {k}"
                );
            }
        }
    }
}

/// The row-by-row output stage gives the image the plane-by-plane one gives: every sampling
/// factor of up to four components (those libjpeg upsamples, those it replicates, and ratios
/// that do not divide), images narrower and shorter than an MCU, raw and YCbCr colour.
#[test]
fn output_rows_match_the_whole_planes() {
    // Some wide enough for the SIMD kernels' vectors, with remainders.
    let sizes: [(usize, usize); 10] = [(1, 1), (2, 3), (3, 2), (5, 7), (16, 16), (17, 9), (37, 29), (64, 33), (139, 5), (517, 3)];
    let factors = [1, 2, 3, 4];
    let mut seed = 0;
    for &(width, height) in &sizes {
        for &h0 in &factors {
            for &v0 in &factors {
                for n in 1..=4usize {
                    // The first component at (h0, v0), the others at 1x1, or at 2x1 for the
                    // fourth, so that some frames mix several upsamplings.
                    let fs: Vec<(usize, usize)> = (0..n)
                        .map(|k| match k {
                            0 => (h0, v0),
                            3 => (2, 1),
                            _ => (1, 1),
                        })
                        .collect();
                    let hmax = fs.iter().map(|f| f.0).max().unwrap();
                    let vmax = fs.iter().map(|f| f.1).max().unwrap();
                    let (mcux, mcuy) = (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax));
                    let comps: Vec<Component> = fs
                        .iter()
                        .map(|&(h, v)| {
                            seed += 1;
                            let (bw, bh) = (mcux * h, mcuy * v);
                            let (w, hgt) = ((width * h).div_ceil(hmax), (height * v).div_ceil(vmax));
                            Component { h, v, tq: 0, bw, bh, w, hgt, plane: noise(bw * 8 * bh * 8, seed), first: 0 }
                        })
                        .collect();
                    for color in [Color::Raw, Color::Rgb] {
                        let ours = output(width, height, &comps, color, vec![9; 5]).unwrap();
                        let theirs = reference::output(width, height, &comps, color).unwrap();
                        assert_eq!(ours.data, theirs.data, "{width}x{height}, factors {fs:?}, {color:?}");
                    }
                }
            }
        }
    }
}

/// The components of a stream, each in its whole plane.
fn planes(bytes: &[u8], color: Color) -> (usize, usize, Vec<Component>, Color) {
    match decode_frame(bytes, color, None::<(usize, fn(usize) -> Option<Vec<u8>>)>).unwrap() {
        Decoded::Planes(width, height, comps, color) => (width, height, comps, color),
        Decoded::Image(_) => panic!("decoded by rows"),
    }
}

/// A stream decoded by rows however small, in a buffer of `held` if any.
fn by_rows(bytes: &[u8], color: Color, held: Option<u8>) -> Image {
    decode_with(bytes, color, |len| held.map(|v| vec![v; len]), 0).unwrap()
}

/// Whether a stream is decoded to its image by rows, without its whole planes.
fn is_by_rows(bytes: &[u8]) -> bool {
    matches!(decode_frame(bytes, Color::Raw, Some((0, |_| None))).unwrap(), Decoded::Image(_))
}

/// A stream of one scan, decoded a few rows of its planes at a time, gives the image of its whole planes:
/// every subsampling the encoder writes, images of a part of a row of MCUs and of several, with restart
/// markers and without, cut short, and in the buffer of another image.
#[test]
fn a_scan_decoded_by_rows_gives_the_image_of_whole_planes() {
    use jpeg_encoder::SamplingFactor as F;
    for (w, h) in [(45usize, 31usize), (3, 3), (16, 16), (17, 33), (70, 129), (131, 96), (1, 65)] {
        let rgb = noise(w * h * 3, (w * h) as u64);
        for sampling in [F::F_1_1, F::F_2_1, F::F_1_2, F::F_2_2, F::F_4_1, F::F_4_2, F::F_1_4, F::F_2_4] {
            for restarts in [0, 3] {
                let mut bytes = Vec::new();
                let mut enc = jpeg_encoder::Encoder::new(&mut bytes, 85);
                enc.set_sampling_factor(sampling);
                if restarts > 0 {
                    enc.set_restart_interval(restarts);
                }
                enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).unwrap();
                // The encoder gives the components of the larger factors a scan each.
                let scans = bytes.windows(2).filter(|b| b == &[0xff, 0xda]).count();
                assert_eq!(is_by_rows(&bytes), scans == 1, "{sampling:?}");
                // Cut short within the last scan's data, past its header.
                let coded = bytes.windows(2).rposition(|b| b == [0xff, 0xda]).unwrap() + 14;
                let cut = coded + (bytes.len() - coded) * 4 / 5;
                for bytes in [&bytes[..], &bytes[..cut]] {
                    for color in [Color::Raw, Color::Rgb, Color::Auto] {
                        let what = format!("{w} x {h}, {sampling:?}, {restarts}, {color:?}");
                        let (width, height, comps, made) = planes(bytes, color);
                        let theirs = reference::output(width, height, &comps, made).unwrap();
                        assert_eq!(by_rows(bytes, color, None).data, theirs.data, "{what}");
                        let ours = by_rows(bytes, color, Some(9));
                        assert_eq!(ours.data, theirs.data, "{what}");
                        let ours = decode_into(bytes, color, |len| Some(vec![9; len])).unwrap();
                        assert_eq!(ours.data, theirs.data, "whole planes, {what}");
                    }
                }
            }
        }
        let mut bytes = Vec::new();
        jpeg_encoder::Encoder::new(&mut bytes, 85).encode(&rgb[..w * h], w as u16, h as u16, jpeg_encoder::ColorType::Luma).unwrap();
        assert!(is_by_rows(&bytes));
        let (width, height, comps, made) = planes(&bytes, Color::Raw);
        assert_eq!(by_rows(&bytes, Color::Raw, None).data, reference::output(width, height, &comps, made).unwrap().data);
    }
}

/// Images whose planes take [`BY_ROWS_BYTES`] or more are decoded by rows, and smaller ones from whole planes,
/// to the same samples.
#[test]
fn only_large_planes_are_decoded_by_rows() {
    use jpeg_encoder::{ColorType, SamplingFactor as F};
    // Gray planes of 128 KiB and of a column of blocks less; 4:2:0 ones, of half as much again as the image's pixels.
    for (w, h, color, large) in [
        (512usize, 256usize, ColorType::Luma, true),
        (504, 256, ColorType::Luma, false),
        (512, 176, ColorType::Rgb, true),
        (256, 256, ColorType::Rgb, false),
    ] {
        let samples = noise(w * h * if color == ColorType::Rgb { 3 } else { 1 }, 5);
        let mut bytes = Vec::new();
        let mut enc = jpeg_encoder::Encoder::new(&mut bytes, 85);
        enc.set_sampling_factor(F::F_2_2);
        enc.encode(&samples, w as u16, h as u16, color).unwrap();
        let decoded = decode_frame(&bytes, Color::Auto, Some((BY_ROWS_BYTES, |_| None))).unwrap();
        assert_eq!(matches!(decoded, Decoded::Image(_)), large, "{w} x {h}");
        let (width, height, comps, made) = planes(&bytes, Color::Auto);
        let theirs = reference::output(width, height, &comps, made).unwrap();
        assert_eq!(decode_into(&bytes, Color::Auto, |_| None).unwrap().data, theirs.data, "{w} x {h}");
    }
}

/// The planes that hold a few rows at a time give the image that the whole ones give, for all the sampling
/// factors that divide, up to four components.
#[test]
fn rows_of_planes_give_the_image_of_whole_ones() {
    let mut seen = 0;
    for (width, height) in [(5usize, 3usize), (37, 70), (64, 97), (19, 200)] {
        for factors in 0..256usize {
            let (n, code) = (2 + factors % 3, factors / 3);
            // The first at up to 4 x 4, the others at 1, 2 or 4 either way.
            let of = |k: usize| [1, 2, 4][k % 3];
            let fs = [(of(code), of(code / 3)), (of(code / 9), 1), (1, of(code / 27)), (2, 1)];
            let (hmax, vmax) = (fs[..n].iter().map(|f| f.0).max().unwrap(), fs[..n].iter().map(|f| f.1).max().unwrap());
            let (mcux, mcuy) = (width.div_ceil(8 * hmax), height.div_ceil(8 * vmax));
            let whole: Vec<Component> = fs[..n]
                .iter()
                .enumerate()
                .map(|(k, &(h, v))| {
                    let (bw, bh) = (mcux * h, mcuy * v);
                    let (w, hgt) = ((width * h).div_ceil(hmax), (height * v).div_ceil(vmax));
                    Component { h, v, tq: 0, bw, bh, w, hgt, plane: noise(bw * 8 * bh * 8, (factors * 4 + k) as u64), first: 0 }
                })
                .collect();
            let scan: Vec<_> = (0..n).map(|k| (k, 0, 0)).collect();
            assert!(ByRows::fits(&whole, &scan));
            let mut comps: Vec<Component> = whole.iter().map(|c| Component { plane: Vec::new(), ..c.clone() }).collect();
            let output = Output::new((width, height), &comps, Color::Rgb, Vec::new()).unwrap();
            let mut rows = ByRows::new(&mut comps, output).unwrap();
            for my in 0..mcuy {
                for (c, from) in comps.iter_mut().zip(&whole) {
                    let (stride, at) = (c.bw * 8, my * 8 * c.v);
                    let to = (at - c.first) * stride;
                    c.plane[to..to + 8 * c.v * stride].copy_from_slice(&from.plane[at * stride..(at + 8 * c.v) * stride]);
                }
                rows.decoded(&mut comps, my + 1);
            }
            let theirs = reference::output(width, height, &whole, Color::Rgb).unwrap();
            assert_eq!(rows.output.finish().data, theirs.data, "{width} x {height}, {:?}", &fs[..n]);
            seen += 1;
        }
    }
    assert_eq!(seen, 1024);
}

/// What follows the scan that an image was made from by rows still counts: another scan decodes over it, and a
/// marker says which colours it has.
#[test]
fn what_follows_a_scan_decoded_by_rows_counts() {
    let (w, h) = (40usize, 40usize);
    let encoded = |seed| {
        let mut bytes = Vec::new();
        jpeg_encoder::Encoder::new(&mut bytes, 85)
            .encode(&noise(w * h * 3, seed), w as u16, h as u16, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        bytes
    };
    let find = |bytes: &[u8], marker: u8| bytes.windows(2).position(|b| b == [0xff, marker]).unwrap();
    let (one, two) = (encoded(1), encoded(2));
    // The second stream's scan after the first's: the same tables, so its image.
    let end = one.len() - 2;
    let both = [&one[..end], &two[find(&two, 0xda)..]].concat();
    assert_ne!(by_rows(&one, Color::Rgb, None).data, by_rows(&two, Color::Rgb, None).data);
    assert_eq!(by_rows(&both, Color::Rgb, None).data, by_rows(&two, Color::Rgb, None).data);
    // An Adobe marker of no transform after the scan, and no JFIF marker before it: RGB as coded.
    let jfif = find(&one, 0xe0);
    let after = jfif + 2 + u16::from_be_bytes([one[jfif + 2], one[jfif + 3]]) as usize;
    let bare = [&one[..jfif], &one[after..end]].concat();
    let adobe = [&bare[..], b"\xff\xee\x00\x0eAdobe\x00\x64\x00\x00\x00\x00\x00", &[0xff, 0xd9]].concat();
    assert_eq!(by_rows(&bare, Color::Auto, None).data, by_rows(&one, Color::Rgb, None).data);
    assert_eq!(by_rows(&adobe, Color::Auto, None).data, by_rows(&one, Color::Raw, None).data);
}

#[test]
fn dc_only_block_is_flat() {
    let mut coef = [0i32; 64];
    coef[0] = 80; // with a quantizer of 1: 80 / 8 = 10 above the centre
    let mut out = [0u8; 64];
    idct_islow(&coef, &[1; 64], &mut out, 8);
    assert!(out.iter().all(|v| *v == 138));
    let mut out4 = [0u8; 16];
    idct_4x4(&coef, &[1; 64], &mut out4, 4);
    assert!(out4.iter().all(|v| *v == 138));
    let mut out2 = [0u8; 4];
    idct_2x2(&coef, &[1; 64], &mut out2, 2);
    assert!(out2.iter().all(|v| *v == 138));
    let mut out1 = [0u8; 1];
    idct_1x1(&coef, &[1; 64], &mut out1);
    assert_eq!(out1, [138]);
}

/// GDAL 3.13.3 overview dimensions and thresholds (`JPGDatasetCommon::InitInternalOverviews`):
/// `denom` in `[2, 4, 8]` included iff `width / denom >= 128 || height / denom >= 128`, with
/// sizes `ceil(width / denom) x ceil(height / denom)`.
#[test]
fn gdal_overview_dimensions_and_thresholds() {
    assert_eq!(gdal_overviews(255, 255), vec![]);
    assert_eq!(gdal_overviews(256, 255), vec![(2, 128, 128)]);
    assert_eq!(gdal_overviews(254, 256), vec![(2, 127, 128)]);
    assert_eq!(gdal_overviews(511, 511), vec![(2, 256, 256)]);
    assert_eq!(gdal_overviews(512, 511), vec![(2, 256, 256), (4, 128, 128)]);
    assert_eq!(gdal_overviews(1023, 1023), vec![(2, 512, 512), (4, 256, 256)]);
    assert_eq!(gdal_overviews(1024, 1023), vec![(2, 512, 512), (4, 256, 256), (8, 128, 128)]);
    assert_eq!(gdal_overviews(1024, 1), vec![(2, 512, 1), (4, 256, 1), (8, 128, 1)]);
    assert_eq!(gdal_overviews(2600, 1800), vec![(2, 1300, 900), (4, 650, 450), (8, 325, 225)]);
    assert_eq!(gdal_overviews(2601, 1801), vec![(2, 1301, 901), (4, 651, 451), (8, 326, 226)]);
    assert_eq!(gdal_overviews(2607, 1807), vec![(2, 1304, 904), (4, 652, 452), (8, 326, 226)]);
}

/// Streaming MCU-row decoding matches whole-image decoding bit-for-bit across all standard
/// subsampling modes, restart intervals, odd dimensions, forward/backward/single-band windows,
/// and both baseline and progressive streams (including DCT-scaled 1/2, 1/4, 1/8 overviews).
#[test]
fn streaming_baseline_and_progressive_match_full_decode_and_overviews() {
    let (w, h) = (131usize, 93usize);
    let rgb: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            let (x, y) = (i % w, i / w);
            [((x * 5 + y * 3) % 256) as u8, ((x * 2 + y * 7 + 40) % 256) as u8, (255 - (x * 3 + y * 11) % 256) as u8]
        })
        .collect();
    use jpeg_encoder::SamplingFactor as F;
    for (sampling, restart) in [(F::F_1_1, 0), (F::F_2_1, 3), (F::F_1_2, 0), (F::F_2_2, 0), (F::F_2_2, 5)] {
        let mut base_bytes = Vec::new();
        let mut enc = jpeg_encoder::Encoder::new(&mut base_bytes, 85);
        enc.set_sampling_factor(sampling);
        if restart > 0 {
            enc.set_restart_interval(restart);
        }
        enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).unwrap();

        let mut prog_bytes = Vec::new();
        let mut enc = jpeg_encoder::Encoder::new(&mut prog_bytes, 85);
        enc.set_sampling_factor(sampling);
        enc.set_progressive(true);
        if restart > 0 {
            enc.set_restart_interval(restart);
        }
        enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).unwrap();

        let whole = decode(&base_bytes, Color::Auto).unwrap();
        let base_src = JpegSource::Bytes(Arc::new(base_bytes));
        let base_hdr = JpegHeader::parse(&base_src, Color::Auto).unwrap();
        assert!(!base_hdr.progressive);
        let mut base_state = LazyJpegState::new(base_src, base_hdr);

        let prog_src = JpegSource::Bytes(Arc::new(prog_bytes));
        let prog_hdr = JpegHeader::parse(&prog_src, Color::Auto).unwrap();
        assert!(prog_hdr.progressive);
        let mut prog_state = LazyJpegState::new(prog_src, prog_hdr);

        // Full-resolution baseline streaming matches whole decode bit-for-bit, and progressive
        // matches baseline bit-for-bit (same quantization tables & DCT coefficients).
        let base_full = base_state.read_window(1, 0, 0, w, h, &[1, 2, 3]).unwrap();
        let prog_full = prog_state.read_window(1, 0, 0, w, h, &[1, 2, 3]).unwrap();
        for b in 0..3 {
            for i in 0..w * h {
                assert_eq!(base_full[b * w * h + i], whole.data[i * 3 + b], "{sampling:?} r={restart} b={b} i={i}");
            }
        }
        assert_eq!(prog_full, base_full, "progressive vs baseline full-res {sampling:?} r={restart}");

        // Windows in forward, bottom, backward, and single-band order.
        for (x, y, ww, wh, bands) in [
            (0, 0, 17, 15, &[1, 2, 3][..]),
            (50, 40, 33, 25, &[1, 2, 3][..]),
            (w - 19, h - 17, 19, 17, &[2][..]),
            (13, 11, 29, 23, &[3, 1][..]), // backward seek + reordered bands
        ] {
            let bw = base_state.read_window(1, x, y, ww, wh, bands).unwrap();
            let pw = prog_state.read_window(1, x, y, ww, wh, bands).unwrap();
            assert_eq!(pw, bw, "prog vs base window ({x},{y},{ww},{wh}) {sampling:?}");
            for (bi, &b1) in bands.iter().enumerate() {
                for r in 0..wh {
                    for c in 0..ww {
                        assert_eq!(
                            bw[bi * ww * wh + r * ww + c],
                            whole.data[((y + r) * w + (x + c)) * 3 + (b1 - 1)],
                            "window ({x},{y},{ww},{wh}) b={b1} ({c},{r}) {sampling:?}"
                        );
                    }
                }
            }
        }

        // DCT-scaled 1/2, 1/4, 1/8 levels: progressive matches baseline bit-for-bit, and
        // sub-windows match full scaled reads bit-for-bit.
        for denom in [2usize, 4, 8] {
            let (ow, oh) = (w.div_ceil(denom), h.div_ceil(denom));
            let bo = base_state.read_window(denom, 0, 0, ow, oh, &[1, 2, 3]).unwrap();
            let po = prog_state.read_window(denom, 0, 0, ow, oh, &[1, 2, 3]).unwrap();
            assert_eq!(po, bo, "prog vs base scale 1/{denom} {sampling:?}");
            let (sx, sy, sw, sh) = (ow / 3, oh / 3, (ow / 2).max(1), (oh / 2).max(1));
            let sub = prog_state.read_window(denom, sx, sy, sw, sh, &[2]).unwrap();
            for r in 0..sh {
                for c in 0..sw {
                    assert_eq!(sub[r * sw + c], bo[ow * oh + (sy + r) * ow + (sx + c)], "scale 1/{denom} subwin");
                }
            }
        }
    }
}

/// 4-component (CMYK / Adobe YCCK) streams are left as `Unsupported` by the streaming path so
/// progressive files keep the `jpeg-decoder` route (including Adobe YCCK conversion).
#[test]
fn progressive_four_component_ycck_falls_back_to_jpeg_decoder() {
    let (w, h) = (24usize, 20usize);
    let cmyk: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            let (x, y) = (i % w, i / w);
            [((x * 9) % 256) as u8, ((y * 11) % 256) as u8, (((x + y) * 7) % 256) as u8, ((255 - x * 5) % 256) as u8]
        })
        .collect();
    for color_type in [jpeg_encoder::ColorType::CmykAsYcck, jpeg_encoder::ColorType::Cmyk] {
        let mut bytes = Vec::new();
        let mut enc = jpeg_encoder::Encoder::new(&mut bytes, 85);
        enc.set_progressive(true);
        enc.encode(&cmyk, w as u16, h as u16, color_type).unwrap();

        let src = JpegSource::Bytes(Arc::new(bytes.clone()));
        let err = JpegHeader::parse(&src, Color::Auto).unwrap_err();
        assert!(is_unsupported(&err), "{color_type:?}: expected Unsupported, got {err}");

        let ours = decode_file(&bytes).unwrap();
        let mut dec = jpeg_decoder::Decoder::new(std::io::Cursor::new(&bytes));
        let theirs = dec.decode().unwrap();
        assert_eq!((ours.width, ours.height, ours.components), (w, h, 4), "{color_type:?}");
        assert_eq!(ours.data, theirs, "{color_type:?}: decode_file must match jpeg-decoder");
    }
}

/// A scanless JPEG parses its frame header lazily and checks window allocation before failing
/// with `"no JPEG scan"`.
#[test]
fn scanless_frame_header_defers_no_scan_error_until_after_window_allocation() {
    let small = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 8, 0, 8, 1, 1, 0x11, 0, 0xff, 0xd9];
    let src = JpegSource::Bytes(Arc::new(small.to_vec()));
    let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
    assert_eq!((hdr.width, hdr.height, hdr.components), (8, 8, 1));
    let mut state = LazyJpegState::new(src, hdr);
    let err = state.read_window(1, 0, 0, 8, 8, &[1]).unwrap_err();
    assert!(matches!(err, DecodeError::InvalidData(ref m) if m == "no JPEG scan"), "{err}");

    let large = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0x80, 0x00, 0xff, 0xff, 1, 1, 0x11, 0, 0xff, 0xd9];
    let src = JpegSource::Bytes(Arc::new(large.to_vec()));
    let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
    assert_eq!((hdr.width, hdr.height, hdr.components), (65535, 32768, 1));
    let mut state = LazyJpegState::new(src, hdr);
    let err = state.read_window(1, 0, 0, usize::MAX, 2, &[1]).unwrap_err();
    assert!(is_resource_refusal(&err), "expected resource refusal, got {err}");
}

/// Minimal DC-only Huffman JPEG builder for constructing custom sampling factors and
/// multi-scan DQT redefinition streams in tests.
fn build_dc_only_jpeg(
    (w, h): (usize, usize),
    (yh, yv): (usize, usize),
    separate_scans: bool,
    (q_y, q_chroma): (u8, u8),
    block_dc: impl Fn(usize, usize, usize) -> i32,
) -> Vec<u8> {
    let mut out = vec![0xff, 0xd8];
    let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
        out.push(0xff);
        out.push(marker);
        out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(payload);
    };
    // JFIF APP0
    seg(&mut out, 0xe0, b"JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00");
    // Initial DQT slot 0 = q_y
    let mut dqt0 = vec![0u8];
    dqt0.resize(65, q_y);
    seg(&mut out, 0xdb, &dqt0);
    // SOF0: 3 components, all referencing quantization table slot 0
    let mut sof0 = vec![8u8];
    sof0.extend_from_slice(&(h as u16).to_be_bytes());
    sof0.extend_from_slice(&(w as u16).to_be_bytes());
    sof0.push(3);
    sof0.extend_from_slice(&[1, ((yh as u8) << 4) | (yv as u8), 0, 2, 0x11, 0, 3, 0x11, 0]);
    seg(&mut out, 0xc0, &sof0);
    // Minimal DC table (12 symbols 0..=11 all at length 4) and AC table (EOB 0x00 at length 1).
    let mut dht_dc = vec![0u8; 1 + 16 + 12];
    dht_dc[0] = 0x00;
    dht_dc[4] = 12;
    for i in 0..12u8 {
        dht_dc[17 + i as usize] = i;
    }
    seg(&mut out, 0xc4, &dht_dc);
    let mut dht_ac = vec![0u8; 1 + 16 + 1];
    dht_ac[0] = 0x10;
    dht_ac[1] = 1;
    dht_ac[17] = 0x00;
    seg(&mut out, 0xc4, &dht_ac);

    struct BitWriter {
        buf: Vec<u8>,
        acc: u8,
        nbits: u8,
    }
    impl BitWriter {
        fn new() -> Self {
            Self { buf: Vec::new(), acc: 0, nbits: 0 }
        }
        fn write(&mut self, val: u32, n: u8) {
            for i in (0..n).rev() {
                self.acc = (self.acc << 1) | (((val >> i) & 1) as u8);
                self.nbits += 1;
                if self.nbits == 8 {
                    self.buf.push(self.acc);
                    if self.acc == 0xff {
                        self.buf.push(0x00);
                    }
                    self.acc = 0;
                    self.nbits = 0;
                }
            }
        }
        fn encode_dc(&mut self, diff: i32) {
            let s = if diff == 0 { 0u8 } else { (32 - diff.unsigned_abs().leading_zeros()) as u8 };
            self.write(s as u32, 4);
            if s > 0 {
                let v = if diff > 0 { diff as u32 } else { (diff + (1 << s) - 1) as u32 };
                self.write(v, s);
            }
            self.write(0, 1); // AC EOB
        }
        fn finish(mut self) -> Vec<u8> {
            if self.nbits > 0 {
                let pad = 8 - self.nbits;
                self.write((1u32 << pad) - 1, pad);
            }
            self.buf
        }
    }

    let mcux = w.div_ceil(8 * yh);
    let mcuy = h.div_ceil(8 * yv);
    if separate_scans {
        for ci in 0..3usize {
            if ci == 1 && q_chroma != q_y {
                let mut dqt_next = vec![0u8];
                dqt_next.resize(65, q_chroma);
                seg(&mut out, 0xdb, &dqt_next);
            }
            seg(&mut out, 0xda, &[1, (ci + 1) as u8, 0x00, 0, 63, 0]);
            let (ch, cv) = if ci == 0 { (yh, yv) } else { (1, 1) };
            let bw = (w * ch).div_ceil(yh).div_ceil(8);
            let bh = (h * cv).div_ceil(yv).div_ceil(8);
            let mut bits = BitWriter::new();
            let mut pred = 0i32;
            for by in 0..bh {
                for bx in 0..bw {
                    let dc = block_dc(ci, bx, by);
                    bits.encode_dc(dc - pred);
                    pred = dc;
                }
            }
            out.extend_from_slice(&bits.finish());
        }
    } else {
        seg(&mut out, 0xda, &[3, 1, 0x00, 2, 0x00, 3, 0x00, 0, 63, 0]);
        let mut bits = BitWriter::new();
        let mut pred = [0i32; 3];
        for my in 0..mcuy {
            for mx in 0..mcux {
                for v in 0..yv {
                    for hh in 0..yh {
                        let dc = block_dc(0, mx * yh + hh, my * yv + v);
                        bits.encode_dc(dc - pred[0]);
                        pred[0] = dc;
                    }
                }
                for ci in [1usize, 2] {
                    let dc = block_dc(ci, mx, my);
                    bits.encode_dc(dc - pred[ci]);
                    pred[ci] = dc;
                }
            }
        }
        out.extend_from_slice(&bits.finish());
    }
    out.extend_from_slice(&[0xff, 0xd9]);
    out
}

/// In a sequential multi-scan JPEG where DQT redefines slot 0 between component scans, each
/// component keeps the quantization table active when it first appeared in a scan (matching
/// libjpeg-turbo's `latch_quant_tables` and the eager decoder).
#[test]
fn sequential_multiscan_redefined_dqt_preserves_first_component_table() {
    let (w, h) = (16usize, 16usize);
    // Slot 0 starts with DC quantizer 1 for Y (DC=80 -> 128 + 10 = 138, NOT 148),
    // then is redefined to DC quantizer 2 before Cb (DC=40 -> 138) and Cr (DC=-40 -> 118).
    let bytes = build_dc_only_jpeg((w, h), (1, 1), true, (1, 2), |ci, _, _| match ci {
        0 => 80,
        1 => 40,
        _ => -40,
    });

    for color in [Color::Raw, Color::Auto] {
        let eager = decode(&bytes, color).unwrap();
        let src = JpegSource::Bytes(Arc::new(bytes.clone()));
        let hdr = JpegHeader::parse(&src, color).unwrap();
        let mut state = LazyJpegState::new(src, hdr);
        let lazy = state.read_window(1, 0, 0, w, h, &[1, 2, 3]).unwrap();
        for b in 0..3 {
            for i in 0..w * h {
                assert_eq!(lazy[b * w * h + i], eager.data[i * 3 + b], "{color:?} b={b} i={i}");
            }
        }
        if color == Color::Raw {
            assert!(lazy[..w * h].iter().all(|&v| v == 138), "Y must use initial q=1 (138, not 148)");
            assert!(lazy[w * h..2 * w * h].iter().all(|&v| v == 138), "Cb must use redefined q=2 (138)");
            assert!(lazy[2 * w * h..].iter().all(|&v| v == 118), "Cr must use redefined q=2 (118)");
            let half = state.read_window(2, 0, 0, w / 2, h / 2, &[1, 2, 3]).unwrap();
            let hn = (w / 2) * (h / 2);
            assert!(half[..hn].iter().all(|&v| v == 138));
            assert!(half[hn..2 * hn].iter().all(|&v| v == 138));
            assert!(half[2 * hn..].iter().all(|&v| v == 118));
        }
    }
}

/// Streams with more than `MAX_SCANS` SOS markers return a typed resource refusal from both
/// lazy reads and `decode_file` (never retrying through `jpeg-decoder`).
#[test]
fn excessive_scan_count_returns_typed_resource_refusal() {
    for sof_marker in [0xc0u8, 0xc2u8] {
        let mut bytes = vec![0xff, 0xd8];
        let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
            out.push(0xff);
            out.push(marker);
            out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(payload);
        };
        let mut dqt = vec![0u8];
        dqt.resize(65, 1);
        seg(&mut bytes, 0xdb, &dqt);
        // 8x8 3-component frame (single-component scans enter multi-scan indexing for both
        // sequential SOF0 and progressive SOF2).
        seg(&mut bytes, sof_marker, &[8, 0, 8, 0, 8, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
        // Minimal DC and AC Huffman tables (single 1-bit code 0 -> symbol 0)
        let mut dht_dc = vec![0x00u8; 18];
        dht_dc[1] = 1;
        seg(&mut bytes, 0xc4, &dht_dc);
        let mut dht_ac = vec![0u8; 18];
        dht_ac[0] = 0x10;
        dht_ac[1] = 1;
        seg(&mut bytes, 0xc4, &dht_ac);
        // Append MAX_SCANS + 1 valid SOS headers (each with a 1-byte zero entropy payload).
        let sos = if sof_marker == 0xc2 { [1, 1, 0x00, 0, 0, 0] } else { [1, 1, 0x00, 0, 63, 0] };
        for _ in 0..=MAX_SCANS {
            seg(&mut bytes, 0xda, &sos);
            bytes.push(0x00);
        }
        bytes.extend_from_slice(&[0xff, 0xd9]);

        let src = JpegSource::Bytes(Arc::new(bytes.clone()));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        let mut state = LazyJpegState::new(src, hdr);
        let err = state.read_window(1, 0, 0, 8, 8, &[1]).unwrap_err();
        assert!(is_resource_refusal(&err), "SOF 0x{sof_marker:02x} lazy: expected Resource, got {err}");

        let err = decode_file(&bytes).unwrap_err();
        assert!(is_resource_refusal(&err), "SOF 0x{sof_marker:02x} decode_file: expected Resource, got {err}");
    }
}

/// Unusual `(2x3, 1x1, 1x1)` sampling factors decode at all reduced scales (`1/2`, `1/4`,
/// `1/8`) without truncating the vertical upsampling ratio or panicking, matching GDAL 3.13.3
/// (libjpeg-turbo 3.x) pixel values.
#[test]
fn unusual_2x3_sampling_decodes_all_reduced_scales_without_panicking() {
    let (w, h) = (1024usize, 1024usize);
    let bytes = build_dc_only_jpeg((w, h), (2, 3), false, (1, 1), |ci, bx, by| match ci {
        0 => ((bx * 37 + by * 53) % 800) as i32 - 400,
        1 => {
            if by.is_multiple_of(2) {
                -400
            } else {
                400
            }
        }
        _ => {
            if bx.is_multiple_of(2) {
                320
            } else {
                -320
            }
        }
    });
    let src = JpegSource::Bytes(Arc::new(bytes));
    let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
    let mut state = LazyJpegState::new(src, hdr);

    // Reference col 0 rows 0..8 from live GDAL 3.13.3 (libjpeg-turbo 3.x).
    let expected = [
        (2usize, [134u8, 134, 134, 134, 141, 141, 141, 141], [67u8, 67, 67, 67, 74, 74, 74, 74], [0u8, 0, 0, 0, 0, 0, 0, 0]),
        (4, [134, 134, 141, 141, 147, 147, 154, 154], [67, 67, 74, 74, 80, 80, 52, 52], [0, 0, 0, 0, 2, 2, 187, 187]),
        (8, [134, 141, 147, 154, 161, 167, 174, 180], [67, 74, 80, 52, 59, 65, 107, 113], [0, 0, 2, 187, 194, 200, 29, 35]),
    ];
    for (denom, exp_r, exp_g, exp_b) in expected {
        let (ow, oh) = (w.div_ceil(denom), h.div_ceil(denom));
        // Read past the first MCU row (where truncated vertical ratios previously panicked).
        let win_h = oh.min(32);
        let out = state.read_window(denom, 0, 0, ow, win_h, &[1, 2, 3]).unwrap();
        let plane = ow * win_h;
        let got_r: Vec<u8> = (0..8).map(|r| out[r * ow]).collect();
        let got_g: Vec<u8> = (0..8).map(|r| out[plane + r * ow]).collect();
        let got_b: Vec<u8> = (0..8).map(|r| out[2 * plane + r * ow]).collect();
        assert_eq!(got_r, exp_r, "2x3 scale 1/{denom} R");
        assert_eq!(got_g, exp_g, "2x3 scale 1/{denom} G");
        assert_eq!(got_b, exp_b, "2x3 scale 1/{denom} B");
    }
}

/// At `1/8` scale (`min_DCT_scaled_size == 1`), fancy upsampling is disabled frame-wide even
/// for components whose own `DCT_scaled_size == 2` (such as chroma in `(2x4, 1x1, 1x1)`), while
/// `1/4` scale (`min_DCT_scaled_size == 2`) keeps fancy 1x2 vertical interpolation (matching
/// libjpeg-turbo `jdsample.c` and GDAL 3.13.3).
#[test]
fn one_eighth_scale_disables_fancy_upsampling_frame_wide() {
    let (w, h) = (1024usize, 1024usize);
    let bytes = build_dc_only_jpeg((w, h), (2, 4), false, (1, 1), |ci, bx, by| match ci {
        0 => ((bx * 37 + by * 53) % 800) as i32 - 400,
        1 => {
            if by.is_multiple_of(2) {
                -400
            } else {
                400
            }
        }
        _ => {
            if bx.is_multiple_of(2) {
                320
            } else {
                -320
            }
        }
    });
    let src = JpegSource::Bytes(Arc::new(bytes));
    let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
    let mut state = LazyJpegState::new(src, hdr);

    // Reference col 0 rows 0..8 from live GDAL 3.13.3 (libjpeg-turbo 3.x):
    // At 1/4 scale row 7 has fancy vertical blending (G=78, B=54);
    // at 1/8 scale row 3 has NO blending with row 4 (G=87, B=9; row 4 jumps cleanly to G=59, B=194).
    let expected = [
        (2usize, [134u8, 134, 134, 134, 141, 141, 141, 141], [67u8, 67, 67, 67, 74, 74, 74, 74], [0u8, 0, 0, 0, 0, 0, 0, 0]),
        (4, [134, 134, 141, 141, 147, 147, 154, 154], [67, 67, 74, 74, 80, 80, 87, 78], [0, 0, 0, 0, 2, 2, 9, 54]),
        (8, [134, 141, 147, 154, 161, 167, 174, 180], [67, 74, 80, 87, 59, 65, 72, 78], [0, 0, 2, 9, 194, 200, 207, 213]),
    ];
    for (denom, exp_r, exp_g, exp_b) in expected {
        let (ow, oh) = (w.div_ceil(denom), h.div_ceil(denom));
        let win_h = oh.min(16);
        let out = state.read_window(denom, 0, 0, ow, win_h, &[1, 2, 3]).unwrap();
        let plane = ow * win_h;
        let got_r: Vec<u8> = (0..8).map(|r| out[r * ow]).collect();
        let got_g: Vec<u8> = (0..8).map(|r| out[plane + r * ow]).collect();
        let got_b: Vec<u8> = (0..8).map(|r| out[2 * plane + r * ow]).collect();
        assert_eq!(got_r, exp_r, "2x4 scale 1/{denom} R");
        assert_eq!(got_g, exp_g, "2x4 scale 1/{denom} G");
        assert_eq!(got_b, exp_b, "2x4 scale 1/{denom} B");
    }
}

/// `read_all_or_eof` loops across short reads and `Interrupted` errors until the destination
/// buffer is full or EOF is reached, while propagating other I/O errors.
#[test]
fn read_all_or_eof_handles_short_reads_and_interrupts() {
    struct ShortReader {
        data: Vec<u8>,
        pos: usize,
        calls: usize,
        fail_at: Option<usize>,
    }
    impl Read for ShortReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.calls += 1;
            if self.calls == 2 {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "EINTR"));
            }
            if self.fail_at == Some(self.calls) {
                return Err(std::io::Error::other("disk error"));
            }
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = 1.min(buf.len()).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    let mut r = ShortReader { data: vec![0xff, 0xd8, 0xff, 0x00, 0xab], pos: 0, calls: 0, fail_at: None };
    let mut dst = [0u8; 4];
    assert_eq!(read_all_or_eof(&mut r, &mut dst).unwrap(), 4);
    assert_eq!(dst, [0xff, 0xd8, 0xff, 0x00]);
    let mut tail = [0u8; 4];
    assert_eq!(read_all_or_eof(&mut r, &mut tail).unwrap(), 1);
    assert_eq!(tail[0], 0xab);

    let mut err_r = ShortReader { data: vec![1, 2, 3, 4], pos: 0, calls: 0, fail_at: Some(3) };
    let mut buf = [0u8; 4];
    assert!(read_all_or_eof(&mut err_r, &mut buf).is_err());
}

/// Referencing a quantization-table slot that was never defined by a DQT marker is rejected
/// with an error on both single-scan and multi-scan streams (eager and lazy).
#[test]
fn undefined_dqt_slot_is_rejected() {
    let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
        out.push(0xff);
        out.push(marker);
        out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(payload);
    };
    let build = |single_scan: bool| {
        let mut out = vec![0xff, 0xd8];
        // Define only slot 0; leave slot 1 undefined.
        let mut dqt0 = vec![0u8];
        dqt0.resize(65, 1);
        seg(&mut out, 0xdb, &dqt0);
        if single_scan {
            // 8x8 grayscale referencing undefined slot 1.
            seg(&mut out, 0xc0, &[8, 0, 8, 0, 8, 1, 1, 0x11, 1]);
        } else {
            // 8x8 3-component: Y uses defined slot 0, Cb/Cr reference undefined slot 1.
            seg(&mut out, 0xc0, &[8, 0, 8, 0, 8, 3, 1, 0x11, 0, 2, 0x11, 1, 3, 0x11, 1]);
        }
        let mut dht_dc = vec![0x00u8; 18];
        dht_dc[1] = 1;
        seg(&mut out, 0xc4, &dht_dc);
        let mut dht_ac = vec![0x00u8; 18];
        dht_ac[0] = 0x10;
        dht_ac[1] = 1;
        seg(&mut out, 0xc4, &dht_ac);
        if single_scan {
            seg(&mut out, 0xda, &[1, 1, 0x00, 0, 63, 0]);
            out.push(0x00);
        } else {
            for comp_id in 1u8..=3 {
                seg(&mut out, 0xda, &[1, comp_id, 0x00, 0, 63, 0]);
                out.push(0x00);
            }
        }
        out.extend_from_slice(&[0xff, 0xd9]);
        out
    };

    for single_scan in [true, false] {
        let bytes = build(single_scan);
        let src = JpegSource::Bytes(Arc::new(bytes.clone()));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        let mut state = LazyJpegState::new(src, hdr);
        assert!(state.read_window(1, 0, 0, 8, 8, &[1]).is_err(), "lazy single_scan={single_scan} must reject undefined DQT");
        assert!(decode(&bytes, Color::Auto).is_err(), "eager single_scan={single_scan} must reject undefined DQT");
    }
}

/// Builds a minimal grayscale progressive JPEG (`w x h`, multiples of 8) with unit quantizers,
/// the given block DC values in raster order, and an optional all-zero AC scan `(ss, se, al)`.
fn build_prog_gray_jpeg(w: usize, h: usize, dcs: &[i32], ac_scan: Option<(u8, u8, u8)>) -> Vec<u8> {
    let mut out = vec![0xff, 0xd8];
    let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
        out.push(0xff);
        out.push(marker);
        out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(payload);
    };
    let mut dqt = vec![0u8];
    dqt.resize(65, 1);
    seg(&mut out, 0xdb, &dqt);
    seg(&mut out, 0xc2, &[8, (h >> 8) as u8, h as u8, (w >> 8) as u8, w as u8, 1, 1, 0x11, 0]);
    // DC Huffman table: 13 symbols (0..=12) with 4-bit codes.
    let mut dht_dc = vec![0x00u8; 17];
    dht_dc[4] = 13;
    dht_dc.extend(0u8..13);
    seg(&mut out, 0xc4, &dht_dc);
    // DC scan: Ss=0, Se=0, Ah=0, Al=0.
    seg(&mut out, 0xda, &[1, 1, 0x00, 0, 0, 0]);
    let write_bits = |bits: &[(u32, u8)]| -> Vec<u8> {
        let mut buf = Vec::new();
        let (mut acc, mut nbits) = (0u8, 0u8);
        for &(val, len) in bits {
            for i in (0..len).rev() {
                acc = (acc << 1) | (((val >> i) & 1) as u8);
                nbits += 1;
                if nbits == 8 {
                    buf.push(acc);
                    if acc == 0xff {
                        buf.push(0x00);
                    }
                    acc = 0;
                    nbits = 0;
                }
            }
        }
        if nbits > 0 {
            let pad = 8 - nbits;
            acc = (acc << pad) | ((1u8 << pad) - 1);
            buf.push(acc);
            if acc == 0xff {
                buf.push(0x00);
            }
        }
        buf
    };
    let mut dc_bits = Vec::new();
    let mut pred = 0i32;
    for &dc in dcs {
        let diff = dc - pred;
        pred = dc;
        let s = if diff == 0 { 0u8 } else { (32 - diff.unsigned_abs().leading_zeros()) as u8 };
        dc_bits.push((s as u32, 4));
        if s > 0 {
            let v = if diff > 0 { diff as u32 } else { (diff + (1 << s) - 1) as u32 };
            dc_bits.push((v, s));
        }
    }
    out.extend_from_slice(&write_bits(&dc_bits));
    if let Some((ss, se, al)) = ac_scan {
        // AC Huffman table: single 1-bit code 0 -> 0x00 (EOB).
        let mut dht_ac = vec![0x00u8; 18];
        dht_ac[0] = 0x10;
        dht_ac[1] = 1;
        seg(&mut out, 0xc4, &dht_ac);
        seg(&mut out, 0xda, &[1, 1, 0x00, ss, se, al]);
        let ac_bits: Vec<(u32, u8)> = vec![(0, 1); dcs.len()];
        out.extend_from_slice(&write_bits(&ac_bits));
    }
    out.extend_from_slice(&[0xff, 0xd9]);
    out
}

/// Reads an 8-bit RGB PNG into `(width, height, interleaved RGB samples)`.
fn read_rgb_png(path: &std::path::Path) -> (usize, usize, Vec<u8>) {
    let mut reader = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).unwrap())).read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!((info.color_type, info.bit_depth), (png::ColorType::Rgb, png::BitDepth::Eight));
    buf.truncate(info.buffer_size());
    (info.width as usize, info.height as usize, buf)
}

/// Progressive 4:2:0 JPEGs whose luma block-row count is not a multiple of its vertical
/// sampling factor (17 and 40 rows: 3 and 5 luma block rows in 2-row iMCU rows) have a partial
/// last iMCU row. DC-only scans make block smoothing predict every low-frequency coefficient
/// from the 5x5 DC neighbourhood, so the edge rows libjpeg-turbo picks there decide the output.
/// Full-resolution and 1/2-scaled decodes, eager and lazy, equal libjpeg-turbo 3.2.1's `djpeg`
/// exactly; GDAL 3.12.1 (libjpeg-turbo 3.1.2) decodes the same pixels. Fixtures and references:
/// `tests/data/progressive_smoothing/README.md`.
#[test]
fn smoothing_partial_last_mcu_row_matches_libjpeg() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/progressive_smoothing");
    for name in ["dc_only_420_40x17", "dc_only_420_37x40"] {
        let jpg = std::fs::read(dir.join(format!("{name}.jpg"))).unwrap();
        let (w, h, full) = read_rgb_png(&dir.join(format!("{name}.png")));
        let (hw, hh, half) = read_rgb_png(&dir.join(format!("{name}_half.png")));
        let eager = decode_file(&jpg).unwrap();
        assert_eq!((eager.width, eager.height, eager.components), (w, h, 3), "{name}");
        assert!(eager.data == full, "{name}: eager decode differs from libjpeg-turbo");

        let planar = |rgb: &[u8], n: usize| {
            (0..3).flat_map(|b| rgb.iter().skip(b).step_by(3).take(n).copied().collect::<Vec<_>>()).collect::<Vec<u8>>()
        };
        let src = JpegSource::Bytes(Arc::new(jpg));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        let mut state = LazyJpegState::new(src, hdr);
        assert!(state.read_window(1, 0, 0, w, h, &[1, 2, 3]).unwrap() == planar(&full, w * h), "{name}: lazy full resolution");
        assert!(state.read_window(2, 0, 0, hw, hh, &[1, 2, 3]).unwrap() == planar(&half, hw * hh), "{name}: lazy 1/2 scale");
        // The partial last iMCU row alone, after a backward seek.
        let last = h - 8;
        let tail = state.read_window(1, 0, last, w, 8, &[1]).unwrap();
        let expected: Vec<u8> = full[last * w * 3..].iter().step_by(3).copied().collect();
        assert!(tail == expected, "{name}: lazy last rows");
    }
}

/// Progressive JPEGs that omit or leave unrefined low-frequency AC coefficients apply
/// libjpeg-turbo 3.2.1's interblock smoothing (`src/jdcoefct.c` `decompress_smooth_data`),
/// matching live GDAL 3.13.3 bit-for-bit across full resolution, overviews and random windows,
/// while full-precision progressive streams keep the direct IDCT path.
#[test]
fn progressive_block_smoothing_matches_gdal_reference() {
    let dcs = [-640, -320, 0, 320, 640];

    // 1. Omitted AC[1], AC[2..=63]=0 at Al=0 (change_dc = false).
    //    Reference row 0 from live GDAL 3.13.3 (libjpeg-turbo 3.2.1):
    let expected_omit_ac1: [u8; 40] = [
        40, 41, 44, 46, 50, 52, 55, 56, 71, 73, 78, 85, 91, 98, 103, 105, 112, 115, 119, 125, 131, 137, 141, 144, 151, 153, 158, 165, 171,
        178, 183, 185, 200, 201, 204, 206, 210, 212, 215, 216,
    ];
    let jpg_omit = build_prog_gray_jpeg(40, 8, &dcs, Some((2, 63, 0)));
    let eager = decode_file(&jpg_omit).unwrap();
    assert_eq!(&eager.data[..40], &expected_omit_ac1);
    let src = JpegSource::Bytes(Arc::new(jpg_omit));
    let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
    let mut state = LazyJpegState::new(src, hdr);
    assert_eq!(state.read_window(1, 0, 0, 40, 1, &[1]).unwrap(), expected_omit_ac1);
    assert_eq!(state.read_window(1, 16, 4, 8, 1, &[1]).unwrap(), expected_omit_ac1[16..24]);

    // 2. DC-only progressive stream (all AC bands omitted -> change_dc = true).
    let expected_dc_only: [u8; 40] = [
        40, 41, 42, 43, 45, 50, 55, 59, 64, 68, 75, 81, 87, 93, 100, 105, 110, 114, 120, 126, 130, 136, 142, 146, 151, 156, 163, 169, 175,
        181, 188, 192, 197, 201, 206, 211, 213, 214, 215, 216,
    ];
    let jpg_dc = build_prog_gray_jpeg(40, 8, &dcs, None);
    assert_eq!(&decode_file(&jpg_dc).unwrap().data[..40], &expected_dc_only);

    // 3. Full precision AC[1..=63]=0 at Al=0: no smoothing (direct IDCT path -> flat 128).
    let jpg_full = build_prog_gray_jpeg(40, 8, &dcs, Some((1, 63, 0)));
    let src_full = JpegSource::Bytes(Arc::new(jpg_full.clone()));
    let hdr_full = JpegHeader::parse(&src_full, Color::Auto).unwrap();
    let (reader_full, _) = JpegStreamReader::open(&src_full, &hdr_full, None, 1).unwrap();
    assert!(reader_full.smooth.is_none(), "full-precision progressive stream must keep direct IDCT path");
    assert_eq!(&decode_file(&jpg_full).unwrap().data[16..24], &[128; 8]);

    // 4. Unrefined AC[1..=63]=0 at Al=4: prediction clamped to (1 << 4) - 1 = 15.
    let jpg_al4 = build_prog_gray_jpeg(40, 8, &dcs, Some((1, 63, 4)));
    assert_eq!(&decode_file(&jpg_al4).unwrap().data[16..24], &[125, 126, 127, 127, 129, 129, 130, 131]);

    // 5. 2D 48x48 (6x6 blocks) exercising vertical 5-block-row neighbors and backward seeks.
    let dcs_2d: Vec<i32> = (0..6).flat_map(|by| (0..6).map(move |bx| (bx - 2) * 180 + (by - 2) * 120)).collect();
    let jpg_2d_dc = build_prog_gray_jpeg(48, 48, &dcs_2d, None);
    let eager_2d = decode_file(&jpg_2d_dc).unwrap();
    let src_2d = JpegSource::Bytes(Arc::new(jpg_2d_dc));
    let hdr_2d = JpegHeader::parse(&src_2d, Color::Auto).unwrap();
    let mut state_2d = LazyJpegState::new(src_2d, hdr_2d);
    // Jump past block row 2 (row 24 -> MCU row 3), then seek backward across the MCU-row
    // boundary to block row 2 (rows 16..24 -> MCU row 2) so SmoothState::reset runs.
    let next_top = state_2d.read_window(1, 16, 24, 8, 1, &[1]).unwrap();
    let mid_top = state_2d.read_window(1, 16, 16, 8, 1, &[1]).unwrap();
    let mid_center = state_2d.read_window(1, 16, 20, 8, 1, &[1]).unwrap();
    let mid_bottom = state_2d.read_window(1, 16, 23, 8, 1, &[1]).unwrap();
    assert_eq!(next_top, &eager_2d.data[24 * 48 + 16..24 * 48 + 24]);
    assert_eq!(mid_top, [111, 113, 116, 119, 122, 125, 129, 131]);
    assert_eq!(mid_center, [118, 121, 124, 128, 130, 134, 137, 140]);
    assert_eq!(mid_bottom, [125, 127, 131, 134, 137, 140, 143, 145]);

    // 6. 256x256 overview scale 1/2 (128x128) matches live GDAL 3.13.3 for both omit-AC[1] and DC-only.
    let dcs_256: Vec<i32> = (0..32).flat_map(|by| (0..32).map(move |bx| (bx - 16) * 40 + (by - 16) * 20)).collect();
    for (ac_scan, exp_top, exp_mid) in [
        (Some((2, 63, 0)), [7u8, 8, 8, 9, 11, 12, 14, 15], [126u8, 127, 129, 130, 131, 132, 134, 135]),
        (None, [7, 7, 8, 9, 10, 11, 13, 14], [125, 126, 128, 129, 130, 131, 133, 134]),
    ] {
        let jpg = build_prog_gray_jpeg(256, 256, &dcs_256, ac_scan);
        let src = JpegSource::Bytes(Arc::new(jpg));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        let mut state = LazyJpegState::new(src, hdr);
        assert_eq!(state.read_window(2, 0, 0, 8, 1, &[1]).unwrap(), exp_top);
        assert_eq!(state.read_window(2, 64, 64, 8, 1, &[1]).unwrap(), exp_mid);
    }
}

/// On the single-scan sequential fast path (first SOS names every frame component),
/// `JpegHeader::index_scans` stops at the first SOS in O(1) without scanning trailing SOS
/// markers, while eager `decode_frame` scans the full stream and enforces `MAX_SCANS`.
#[test]
fn single_scan_fast_path_skips_trailing_sos_while_eager_enforces_max_scans() {
    let mut bytes = vec![0xff, 0xd8];
    let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
        out.push(0xff);
        out.push(marker);
        out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(payload);
    };
    let mut dqt = vec![0u8];
    dqt.resize(65, 1);
    seg(&mut bytes, 0xdb, &dqt);
    // 8x8 1-component baseline frame; first SOS covers all frame components.
    seg(&mut bytes, 0xc0, &[8, 0, 8, 0, 8, 1, 1, 0x11, 0]);
    let mut dht_dc = vec![0x00u8; 18];
    dht_dc[1] = 1;
    seg(&mut bytes, 0xc4, &dht_dc);
    let mut dht_ac = vec![0x00u8; 18];
    dht_ac[0] = 0x10;
    dht_ac[1] = 1;
    seg(&mut bytes, 0xc4, &dht_ac);
    for _ in 0..=MAX_SCANS {
        seg(&mut bytes, 0xda, &[1, 1, 0x00, 0, 63, 0]);
        bytes.push(0x00);
    }
    bytes.extend_from_slice(&[0xff, 0xd9]);

    let src = JpegSource::Bytes(Arc::new(bytes.clone()));
    let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
    let mut handle = src.open().unwrap();
    let (scans, _) = hdr.index_scans(&mut handle).unwrap();
    assert_eq!(scans.len(), 1, "single-scan fast path returns only the first SOS");
    let mut state = LazyJpegState::new(src, hdr);
    assert_eq!(state.read_window(1, 0, 0, 8, 8, &[1]).unwrap(), vec![128u8; 64]);

    let err = decode(&bytes, Color::Auto).unwrap_err();
    assert!(is_resource_refusal(&err), "eager decode_frame must enforce MAX_SCANS, got {err}");
}

/// An SOS header that repeats a frame component selector (e.g. naming component 1 twice in a
/// 3-component frame while omitting component 2) must be rejected instead of taking the
/// single-scan fast path and leaving an unpopulated component buffer.
#[test]
fn duplicate_component_selector_in_sos_is_rejected() {
    let mut base = vec![0xff, 0xd8];
    let seg = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
        out.push(0xff);
        out.push(marker);
        out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(payload);
    };
    let mut dqt = vec![0u8];
    dqt.extend_from_slice(&[16u8; 64]);
    seg(&mut base, 0xdb, &dqt);
    // 8x8 3-component 4:4:4 baseline frame (components 1, 2, 3).
    seg(&mut base, 0xc0, &[8, 0, 8, 0, 8, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
    // Minimal 1-symbol DC table 0 (0 -> cat 0) and AC table 0 (0 -> EOB).
    let mut dht_dc = vec![0x00u8];
    dht_dc.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    seg(&mut base, 0xc4, &dht_dc);
    let mut dht_ac = vec![0x10u8];
    dht_ac.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    seg(&mut base, 0xc4, &dht_ac);

    // Repeated selector: component 1 named twice, component 2 omitted.
    let mut dup = base.clone();
    seg(&mut dup, 0xda, &[3, 1, 0x00, 1, 0x00, 3, 0x00, 0, 63, 0]);
    dup.push(0x00);
    dup.extend_from_slice(&[0xff, 0xd9]);

    let dup_src = JpegSource::Bytes(Arc::new(dup.clone()));
    assert!(JpegHeader::parse(&dup_src, Color::Auto).is_err(), "lazy header parse must reject repeated SOS component");
    assert!(decode_streaming_bytes(&dup, Color::Auto).is_err(), "streaming decode must reject repeated SOS component");
    assert!(decode(&dup, Color::Auto).is_err(), "eager decode_frame must reject repeated SOS component");

    // Distinct selectors (1, 2, 3) still take the single-scan fast path and decode cleanly.
    let mut ok = base;
    seg(&mut ok, 0xda, &[3, 1, 0x00, 2, 0x00, 3, 0x00, 0, 63, 0]);
    ok.push(0x00);
    ok.extend_from_slice(&[0xff, 0xd9]);
    let ok_src = JpegSource::Bytes(Arc::new(ok.clone()));
    let hdr = JpegHeader::parse(&ok_src, Color::Auto).unwrap();
    let mut handle = ok_src.open().unwrap();
    let (scans, _) = hdr.index_scans(&mut handle).unwrap();
    assert_eq!(scans.len(), 1);
    let mut state = LazyJpegState::new(ok_src, hdr);
    let lazy = state.read_window(1, 0, 0, 8, 8, &[1, 2, 3]).unwrap();
    assert_eq!(lazy.len(), 8 * 8 * 3);
}

/// Restart intervals cut short by the following `SOS`, `DHT` or `EOI`, and restart markers
/// renumbered ahead or behind, decode as libjpeg-turbo 3.2.1 resynchronizes
/// (`jpeg_resync_to_restart` in `src/jdmarker.c`): the eager and streaming readers, whole and by
/// window after a backward seek, equal `djpeg`'s pixels exactly, which GDAL 3.12.1 also decodes.
/// Fixtures and references: `tests/data/jpeg_restart_resync/README.md`.
#[test]
fn restart_resync_matches_libjpeg() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/jpeg_restart_resync");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.unwrap().file_name().into_string().ok()?.strip_suffix(".jpg").map(str::to_owned))
        .collect();
    names.sort();
    assert_eq!(names.len(), 10, "{names:?}");
    for name in &names {
        let jpg = std::fs::read(dir.join(format!("{name}.jpg"))).unwrap();
        let (w, h, expected) = read_rgb_png(&dir.join(format!("{name}.png")));
        // `decode_file` takes the eager reader for baseline files and the streaming one for
        // progressive files; `decode_streaming_bytes` takes the streaming reader for both.
        assert!(decode_file(&jpg).unwrap().data == expected, "{name}: decode_file");
        assert!(decode_streaming_bytes(&jpg, Color::Auto).unwrap().data == expected, "{name}: streaming");
        // Without its EOI, the file ends where libjpeg supplies one.
        if name.ends_with("_eoi") {
            let cut = &jpg[..jpg.len() - 2];
            assert!(decode_file(cut).unwrap().data == expected, "{name}: decode_file, no EOI");
            assert!(decode_streaming_bytes(cut, Color::Auto).unwrap().data == expected, "{name}: streaming, no EOI");
        }

        let src = JpegSource::Bytes(Arc::new(jpg));
        let hdr = JpegHeader::parse(&src, Color::Auto).unwrap();
        let mut state = LazyJpegState::new(src, hdr);
        let band = |b: usize, rows: std::ops::Range<usize>| -> Vec<u8> {
            rows.flat_map(|y| (0..w).map(move |x| (y, x))).map(|(y, x)| expected[(y * w + x) * 3 + b]).collect()
        };
        let all: Vec<u8> = (0..3).flat_map(|b| band(b, 0..h)).collect();
        assert!(state.read_window(1, 0, 0, w, h, &[1, 2, 3]).unwrap() == all, "{name}: lazy whole");
        assert!(state.read_window(1, 0, 24, w, h - 24, &[2]).unwrap() == band(1, 24..h), "{name}: lazy lower rows");
        assert!(state.read_window(1, 0, 0, w, 16, &[3]).unwrap() == band(2, 0..16), "{name}: lazy backward seek");
    }
}

/// libjpeg-turbo 3.2.1's `jpeg_resync_to_restart` table: invalid codes scan forward, valid
/// non-restart markers and the next two restart markers stay unread, the previous two restart
/// markers scan forward, and the others are discarded.
#[test]
fn restart_resync_action_follows_libjpeg() {
    for desired in 0u8..8 {
        let rst = |offset: u8| 0xd0 + (desired.wrapping_add(offset) & 7);
        for invalid in [0x01, 0x02, 0x80, 0xbf] {
            assert_eq!(resync_action(invalid, desired), Resync::ScanForward, "{invalid:#x} for RST{desired}");
        }
        for valid in [0xc0, 0xc2, 0xc4, 0xd8, 0xd9, 0xda, 0xdb, 0xdd, 0xe0, 0xfe] {
            assert_eq!(resync_action(valid, desired), Resync::Leave, "{valid:#x} for RST{desired}");
        }
        assert_eq!(resync_action(rst(1), desired), Resync::Leave);
        assert_eq!(resync_action(rst(2), desired), Resync::Leave);
        assert_eq!(resync_action(rst(7), desired), Resync::ScanForward);
        assert_eq!(resync_action(rst(6), desired), Resync::ScanForward);
        for far in [0, 3, 4, 5] {
            assert_eq!(resync_action(rst(far), desired), Resync::Discard, "RST{} for RST{desired}", (desired + far) & 7);
        }
    }
}

/// The slice and the buffered streaming bit readers resynchronize alike, wherever their
/// 64-byte refills split the markers, stuffed bytes and fill bytes they scan over.
#[test]
fn restart_resync_slice_and_stream_readers_agree() {
    let tails: [&[u8]; 4] = [
        // A stuffed byte, then RST2 behind fill bytes, then RST3.
        &[0xff, 0x00, 0x11, 0xff, 0xff, 0xd2, 0x22, 0x33, 0xff, 0xd3, 0x44],
        // An invalid marker, then SOS.
        &[0xff, 0x05, 0x55, 0xff, 0xda, 0x00],
        // A trailing fill byte at the end of the data.
        &[0x66, 0xff],
        // Nothing more: the end of the data.
        &[],
    ];
    for tail in tails {
        for lead in 0..140 {
            let mut data: Vec<u8> = (0..lead).map(|i| (i % 0xfe) as u8).collect();
            data.extend_from_slice(tail);
            for desired in 0u8..8 {
                let mut bits = Bits::new(&data, 0);
                bits.next_restart = desired;
                bits.restart().unwrap();

                let mut handle = SourceHandle::Slice(&data);
                let mut stream = StreamBits::new(0, 64).unwrap();
                stream.next_restart = desired;
                stream.restart(&mut handle).unwrap();
                let stream_pos = stream.file_pos as usize - (stream.buf_len - stream.buf_pos);

                let what = format!("lead {lead}, tail {tail:x?}, RST{desired}");
                assert_eq!((bits.marker, bits.next_restart), (stream.marker, stream.next_restart), "{what}");
                assert_eq!(bits.pos, stream_pos, "{what}");
                // A marker left unread is where both readers stop at it.
                if bits.marker && bits.pos < data.len() {
                    assert_eq!(data[bits.pos], 0xff, "{what}");
                }
            }
        }
    }
}
