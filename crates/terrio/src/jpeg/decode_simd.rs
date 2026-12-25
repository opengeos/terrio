// SPDX-FileCopyrightText: Copyright (C) 1991-1998, Thomas G. Lane.
// SPDX-FileCopyrightText: Modification developed 2002-2018 by Guido Vollbeding.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2020, 2022, 2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 1991-1996, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright 2009 Pierre Ossman <ossman@cendio.se> for Cendio AB
// SPDX-FileCopyrightText: Copyright (C) 2010, 2015-2016, 2022, 2024-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 1991-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 2009, 2011-2012, 2014-2015, 2022, 2024-2025, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jidctint.c
//     src/jdsample.c
//     src/jdcolor.c

//! AVX2 kernels for baseline JPEG decoding: libjpeg's 8x8 integer IDCT (`jpeg_idct_islow`), its
//! "fancy" 2x1 and 2x2 chroma upsampling and its YCbCr to RGB conversion. Each computes the same
//! integers as the scalar code it stands for ([`super::idct::idct_islow`], the triangle filters of
//! [`super::color::upsample_row`], [`super::color::ycc`]), so decoded samples are identical on
//! every CPU. Each returns how much it did (false or 0 without AVX2) and the caller completes the
//! rest with the scalar code.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

#[cfg(target_arch = "x86_64")]
fn avx2() -> bool {
    super::encode_simd::SimdBackend::detect() == super::encode_simd::SimdBackend::Avx2
}

/// The largest dequantized coefficient, in magnitude, that [`try_idct_islow`] transforms, with each pass's
/// inputs in 16-bit lanes and its sums in 32-bit ones. Each value of a pass of the butterfly is linear in its
/// eight inputs, so at most 61,214 times the largest of them (the outputs are the largest; found at the corners
/// of the inputs' range): from coefficients up to 1,096 the first pass's outputs are at most
/// 61,214 x 1,096 / 2^11 + 1 = 32,760, which 16 bits hold, and the values of the second pass at most
/// 61,214 x 32,760 + 2^17 < 2^31. The transform of 8-bit samples has coefficients of at most 1,024 in
/// magnitude, which quantizers of 8 bits take past the bound only at the lowest qualities: 157 is the smallest
/// that can. Blocks of a 16-bit quantization table with an entry above 255 are refused whatever their
/// coefficients, before any other work: such tables can dequantize past the bound, and the scalar transform is
/// then the faster one.
#[cfg(any(target_arch = "x86_64", test))]
pub(super) const LANES_MAX: i32 = 1096;

/// [`super::idct::idct_islow`] of eight columns, then eight rows, at once, when the CPU has AVX2,
/// every quantizer is at most 255 and every dequantized coefficient is within [`LANES_MAX`] in
/// magnitude; false, writing nothing, otherwise.
#[inline]
pub(super) fn try_idct_islow(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    if avx2() {
        // SAFETY: the CPU has AVX2.
        return unsafe { idct_islow_avx2(coef, q, out, stride) };
    }
    let _ = (coef, q, out, stride);
    false
}

/// libjpeg's fancy 2x1 upsampling of the samples between a row's first and last (`h2v1`): the
/// pairs of `o` (`2 * (i.len() - 2)` samples) that it fills, from the first, with AVX2.
#[inline]
pub(super) fn h2v1_prefix(i: &[u8], o: &mut [u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    if avx2() {
        // SAFETY: the CPU has AVX2.
        return unsafe { h2v1_pairs_avx2(i, o) };
    }
    let _ = (i, o);
    0
}

/// libjpeg's fancy 2x2 upsampling of the samples between a row's first and last (`h2v2`), from
/// the nearer row `i0` and the farther `i1`: the pairs of `o` that it fills, from the first, with
/// AVX2.
#[inline]
pub(super) fn h2v2_prefix(i0: &[u8], i1: &[u8], o: &mut [u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    if avx2() {
        // SAFETY: the CPU has AVX2.
        return unsafe { h2v2_pairs_avx2(i0, i1, o) };
    }
    let _ = (i0, i1, o);
    0
}

/// The YCbCr samples converted to interleaved RGB (`out` three samples a pixel): how many pixels,
/// from the first, it converted with AVX2.
#[inline]
pub(super) fn ycc_rgb_prefix(y: &[u8], cb: &[u8], cr: &[u8], out: &mut [u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    if avx2() {
        // SAFETY: the CPU has AVX2.
        return unsafe { ycc_rgb_avx2(y, cb, cr, out) };
    }
    let _ = (y, cb, cr, out);
    0
}

/// Pairs of 16-bit lanes `(a, b)`, one after the other.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn pair(a: i16, b: i16) -> __m256i {
    _mm256_set1_epi32((a as u16 as u32 | (b as u16 as u32) << 16) as i32)
}

/// `jidctint.c`'s one-dimensional IDCT of eight columns, each a lane of 32 bits, with `round` added to every
/// output. `x` holds inputs 0 and 4, 1 and 5, 2 and 6, and 3 and 7, a pair of 16 bits a lane. Each output is
/// the sum the C code reaches, its products gathered by input: the same integer, as none overflows.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn butterfly(x: [__m256i; 4], round: i32) -> [__m256i; 8] {
    let [x04, x15, x26, x37] = x;
    let (add, sub) = (|a, b| _mm256_add_epi32(a, b), |a, b| _mm256_sub_epi32(a, b));
    let round = _mm256_set1_epi32(round);
    let tmp0 = add(_mm256_madd_epi16(x04, pair(8192, 8192)), round);
    let tmp1 = add(_mm256_madd_epi16(x04, pair(8192, -8192)), round);
    // FIX_0_541196100 = 4433, and with it FIX_0_765366865 = 6270 and -FIX_1_847759065 = -15137.
    let tmp3 = _mm256_madd_epi16(x26, pair(4433 + 6270, 4433));
    let tmp2 = _mm256_madd_epi16(x26, pair(4433, 4433 - 15137));
    let (tmp10, tmp13, tmp11, tmp12) = (add(tmp0, tmp3), sub(tmp0, tmp3), add(tmp1, tmp2), sub(tmp1, tmp2));
    // `z5` takes every odd input times FIX_1_175875602 = 9633, `z1` to `z4` two each, and each output one
    // times its own constant.
    let odd = |x1, x5, x3, x7| add(_mm256_madd_epi16(x15, pair(x1, x5)), _mm256_madd_epi16(x37, pair(x3, x7)));
    let t0 = odd(9633 - 7373, 9633, 9633 - 16069, 2446 - 7373 - 16069 + 9633);
    let t1 = odd(9633 - 3196, (16819 - 20995) - 3196 + 9633, 9633 - 20995, 9633);
    let t2 = odd(9633, 9633 - 20995, (25172 - 20995) - 16069 + 9633, 9633 - 16069);
    let t3 = odd(12299 - 7373 - 3196 + 9633, 9633 - 3196, 9633, 9633 - 7373);
    [add(tmp10, t3), add(tmp11, t2), add(tmp12, t1), add(tmp13, t0), sub(tmp13, t0), sub(tmp12, t1), sub(tmp11, t2), sub(tmp10, t3)]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn idct_islow_avx2(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) -> bool {
    // Rows 0 and 1, 2 and 3, and so on.
    // SAFETY: the 4 loads of 16 values are within `q`.
    let qs: [__m256i; 4] = std::array::from_fn(|k| unsafe { _mm256_loadu_si256(q.as_ptr().add(16 * k).cast()) });
    let any = _mm256_or_si256(_mm256_or_si256(qs[0], qs[1]), _mm256_or_si256(qs[2], qs[3]));
    if _mm256_testz_si256(any, _mm256_set1_epi16(0xff00u16 as i16)) == 0 {
        return false;
    }
    // Two rows' first four values, then their last four.
    let mut x = [_mm256_setzero_si256(); 4];
    let mut fits = _mm256_set1_epi16(-1);
    let lim = _mm256_set1_epi16(LANES_MAX as i16);
    for ((x, &q), rows) in x.iter_mut().zip(&qs).zip(coef.as_chunks::<16>().0) {
        // SAFETY: `rows` holds 16 values.
        let (a, b) = unsafe { (_mm256_loadu_si256(rows.as_ptr().cast()), _mm256_loadu_si256(rows.as_ptr().add(8).cast())) };
        // Coefficients past 16 bits stay beyond the bound, unless their quantizer is 0.
        let k = _mm256_packs_epi32(a, b);
        let q = _mm256_permute4x64_epi64(q, 0b11_01_10_00);
        *x = _mm256_mullo_epi16(k, q);
        let whole = _mm256_cmpeq_epi16(_mm256_mulhi_epi16(k, q), _mm256_srai_epi16(*x, 15));
        let abs = _mm256_abs_epi16(*x);
        fits = _mm256_and_si256(fits, _mm256_and_si256(whole, _mm256_cmpeq_epi16(_mm256_min_epu16(abs, lim), abs)));
    }
    if _mm256_movemask_epi8(fits) != -1 {
        return false;
    }
    let rest = _mm256_or_si256(_mm256_or_si256(x[1], x[2]), x[3]);
    let ac = _mm256_or_si256(rest, _mm256_blend_epi16(x[0], _mm256_setzero_si256(), 1));
    // The blend clears the first value of either half: that of the upper half is row 0's fifth.
    if _mm256_testz_si256(ac, ac) == 1 && _mm_cvtsi128_si32(_mm256_extracti128_si256(x[0], 1)) as i16 == 0 {
        // Only a DC term: every column's shortcut gives `dc << PASS1_BITS`, every row's
        // `descale(that, PASS1_BITS + 3)`.
        let dc = _mm_cvtsi128_si32(_mm256_castsi256_si128(x[0])) as i16 as i32;
        let v = super::idct::range_limit((dc * 4 + 16) >> 5);
        for r in 0..8 {
            out[r * stride..r * stride + 8].fill(v);
        }
        return true;
    }
    // Columns, a lane each: `descale(v, CONST_BITS - PASS1_BITS)`.
    let (lo, hi) = (|a, b| _mm256_unpacklo_epi16(a, b), |a, b| _mm256_unpackhi_epi16(a, b));
    let pairs = [lo(x[0], x[2]), hi(x[0], x[2]), lo(x[1], x[3]), hi(x[1], x[3])];
    let y = butterfly(pairs, 1 << 10).map(|v| _mm256_srai_epi32(v, 11));
    // Rows, a lane each, those of even number then the odd: values 0 and 4, 1 and 5, 2 and 6, and 3 and 7.
    let pairing = _mm256_broadcastsi128_si256(_mm_setr_epi8(0, 1, 8, 9, 2, 3, 10, 11, 4, 5, 12, 13, 6, 7, 14, 15));
    let two = |a, b| _mm256_shuffle_epi8(_mm256_permute4x64_epi64(_mm256_packs_epi32(a, b), 0b11_01_10_00), pairing);
    let r = [two(y[0], y[1]), two(y[2], y[3]), two(y[4], y[5]), two(y[6], y[7])];
    let t = [
        _mm256_unpacklo_epi32(r[0], r[1]),
        _mm256_unpacklo_epi32(r[2], r[3]),
        _mm256_unpackhi_epi32(r[0], r[1]),
        _mm256_unpackhi_epi32(r[2], r[3]),
    ];
    let pairs = [
        _mm256_unpacklo_epi64(t[0], t[1]),
        _mm256_unpackhi_epi64(t[0], t[1]),
        _mm256_unpacklo_epi64(t[2], t[3]),
        _mm256_unpackhi_epi64(t[2], t[3]),
    ];
    // `descale(v, CONST_BITS + PASS1_BITS + 3)`, range limited as `range_limit`: the value modulo 1024, from
    // -512 to 511, clamped to a signed byte, then centred on 128.
    let y = butterfly(pairs, 1 << 17).map(|v| _mm256_srai_epi32(_mm256_slli_epi32(v, 4), 22));
    let four = |a, b, c, d| _mm256_packs_epi16(_mm256_packs_epi32(a, b), _mm256_packs_epi32(c, d));
    // Four columns of four rows a half, turned to rows.
    let turn = _mm256_broadcastsi128_si256(_mm_setr_epi8(0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15));
    let left = _mm256_shuffle_epi8(four(y[0], y[1], y[2], y[3]), turn);
    let right = _mm256_shuffle_epi8(four(y[4], y[5], y[6], y[7]), turn);
    let centre = _mm256_set1_epi8(-128);
    // Rows 0 and 2, then 1 and 3; 4 and 6, then 5 and 7.
    let top = _mm256_xor_si256(_mm256_unpacklo_epi32(left, right), centre);
    let bottom = _mm256_xor_si256(_mm256_unpackhi_epi32(left, right), centre);
    for (at, two) in [
        (0, _mm256_castsi256_si128(top)),
        (1, _mm256_extracti128_si256(top, 1)),
        (4, _mm256_castsi256_si128(bottom)),
        (5, _mm256_extracti128_si256(bottom, 1)),
    ] {
        out[at * stride..at * stride + 8].copy_from_slice(&_mm_cvtsi128_si64(two).to_le_bytes());
        out[(at + 2) * stride..(at + 2) * stride + 8].copy_from_slice(&_mm_extract_epi64(two, 1).to_le_bytes());
    }
    true
}

/// 16 bytes from `s` at `at`, widened to 16-bit lanes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn load16(s: &[u8], at: usize) -> __m256i {
    let s = &s[at..at + 16];
    // SAFETY: `s` holds 16 bytes.
    _mm256_cvtepu8_epi16(unsafe { _mm_loadu_si128(s.as_ptr().cast()) })
}

/// Stores 16-bit lanes `even` and `odd` (each at most 255) interleaved as 32 bytes at `o[at..]`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn store_pairs(o: &mut [u8], at: usize, even: __m256i, odd: __m256i) {
    let o = &mut o[at..at + 32];
    // SAFETY: `o` holds 32 bytes.
    unsafe { _mm256_storeu_si256(o.as_mut_ptr().cast(), _mm256_or_si256(even, _mm256_slli_epi16(odd, 8))) };
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn h2v1_pairs_avx2(i: &[u8], o: &mut [u8]) -> usize {
    // Pair `k` of `o` is sample `k + 1`'s, from samples `k` to `k + 2`.
    let pairs = (o.len() / 2).min(i.len().saturating_sub(2));
    let mut k = 0;
    while k + 16 <= pairs {
        let (a, b, c) = (load16(i, k), load16(i, k + 1), load16(i, k + 2));
        let b3 = _mm256_add_epi16(_mm256_slli_epi16(b, 1), b);
        let even = _mm256_srli_epi16(_mm256_add_epi16(_mm256_add_epi16(b3, a), _mm256_set1_epi16(1)), 2);
        let odd = _mm256_srli_epi16(_mm256_add_epi16(_mm256_add_epi16(b3, c), _mm256_set1_epi16(2)), 2);
        store_pairs(o, 2 * k, even, odd);
        k += 16;
    }
    k
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn h2v2_pairs_avx2(i0: &[u8], i1: &[u8], o: &mut [u8]) -> usize {
    // Pair `k` of `o` is column `k + 1`'s, from the column sums `3 * i0 + i1` of `k` to `k + 2`.
    let pairs = (o.len() / 2).min(i0.len().min(i1.len()).saturating_sub(2));
    let sum = |at: usize| {
        let a = load16(i0, at);
        _mm256_add_epi16(_mm256_add_epi16(_mm256_slli_epi16(a, 1), a), load16(i1, at))
    };
    let mut k = 0;
    while k + 16 <= pairs {
        let (last, this, next) = (sum(k), sum(k + 1), sum(k + 2));
        let this3 = _mm256_add_epi16(_mm256_slli_epi16(this, 1), this);
        let even = _mm256_srli_epi16(_mm256_add_epi16(_mm256_add_epi16(this3, last), _mm256_set1_epi16(8)), 4);
        let odd = _mm256_srli_epi16(_mm256_add_epi16(_mm256_add_epi16(this3, next), _mm256_set1_epi16(7)), 4);
        store_pairs(o, 2 * k, even, odd);
        k += 16;
    }
    k
}

/// `jdcolor.c`'s red, green and blue of 16 samples in 16-bit lanes, not clamped yet: with [`super::color::YCC`]'s
/// tables, `(k * v + ONE_HALF) >> 16` each, `k` split so that its 16 low bits' product is taken in halves.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn ycc_lanes(y: __m256i, cb: __m256i, cr: __m256i) -> [__m256i; 3] {
    use super::color::{FIX_0_34414, FIX_0_71414, FIX_1_40200, FIX_1_77200, ONE_HALF};
    let add = |a, b| _mm256_add_epi16(a, b);
    let (cb, cr) = (_mm256_sub_epi16(cb, _mm256_set1_epi16(128)), _mm256_sub_epi16(cr, _mm256_set1_epi16(128)));
    let (cb2, cr2) = (add(cb, cb), add(cr, cr));
    // `(k * v + (1 << 15)) >> 16`, from `k * 2 * v >> 16`.
    let scaled = |v2, k: i32| _mm256_srai_epi16(add(_mm256_mulhi_epi16(v2, _mm256_set1_epi16(k as i16)), _mm256_set1_epi16(1)), 1);
    let r = add(add(y, cr), scaled(cr2, FIX_1_40200 - (1 << 16)));
    let b = add(add(y, cb2), scaled(cb2, FIX_1_77200 - (2 << 16)));
    let k = pair(-FIX_0_34414 as i16, ((1 << 16) - FIX_0_71414) as i16);
    let green = |v| _mm256_srai_epi32(_mm256_add_epi32(_mm256_madd_epi16(v, k), _mm256_set1_epi32(ONE_HALF)), 16);
    let g = _mm256_packs_epi32(green(_mm256_unpacklo_epi16(cb, cr)), green(_mm256_unpackhi_epi16(cb, cr)));
    [r, add(_mm256_sub_epi16(y, cr), g), b]
}

/// For each channel, which of 16 samples goes to each of the 16 bytes of a third of their interleaved RGB, turned
/// so that one shuffle of the channel serves the three thirds: byte `j` of third `t` is sample `(16 * t + j) / 3`
/// of channel `(16 * t + j) % 3`.
#[cfg(target_arch = "x86_64")]
const fn spread(channel: usize) -> [i8; 16] {
    let mut m = [0i8; 16];
    let mut px = 0;
    while px < 16 {
        m[(3 * px + channel) % 16] = px as i8;
        px += 1;
    }
    m
}

/// The bytes of third `t` that channel `channel` has, all ones.
#[cfg(target_arch = "x86_64")]
const fn thirds(t: usize, channel: usize) -> [i8; 16] {
    let mut m = [0i8; 16];
    let mut j = 0;
    while j < 16 {
        if (16 * t + j) % 3 == channel {
            m[j] = -1;
        }
        j += 1;
    }
    m
}

#[cfg(target_arch = "x86_64")]
const SPREAD: [[i8; 16]; 3] = [spread(0), spread(1), spread(2)];
#[cfg(target_arch = "x86_64")]
const GREEN: [[i8; 16]; 3] = [thirds(0, 1), thirds(1, 1), thirds(2, 1)];
#[cfg(target_arch = "x86_64")]
const BLUE: [[i8; 16]; 3] = [thirds(0, 2), thirds(1, 2), thirds(2, 2)];

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn ycc_rgb_avx2(y: &[u8], cb: &[u8], cr: &[u8], out: &mut [u8]) -> usize {
    // SAFETY: each array holds 16 bytes.
    let twice = |m: [i8; 16]| _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(m.as_ptr().cast()) });
    let (spread, green, blue) = (SPREAD.map(twice), GREEN.map(twice), BLUE.map(twice));
    let n = y.len().min(cb.len()).min(cr.len()).min(out.len() / 3);
    let mut p = 0;
    while p + 32 <= n {
        let lo = ycc_lanes(load16(y, p), load16(cb, p), load16(cr, p));
        let hi = ycc_lanes(load16(y, p + 16), load16(cb, p + 16), load16(cr, p + 16));
        // Each channel's 32 samples in order, clamped to 0..=255 by the saturating pack.
        let [r, g, b]: [__m256i; 3] = std::array::from_fn(|c| {
            _mm256_shuffle_epi8(_mm256_permute4x64_epi64(_mm256_packus_epi16(lo[c], hi[c]), 0b11_01_10_00), spread[c])
        });
        let [a, m, z]: [__m256i; 3] = std::array::from_fn(|t| _mm256_blendv_epi8(_mm256_blendv_epi8(r, g, green[t]), b, blue[t]));
        let o = &mut out[3 * p..3 * p + 96];
        let o = o.as_mut_ptr().cast::<__m256i>();
        // Each holds a third of pixels 0 to 15 and one of 16 to 31.
        // SAFETY: the slice holds 96 bytes.
        unsafe {
            _mm256_storeu_si256(o, _mm256_permute2x128_si256(a, m, 0x20));
            _mm256_storeu_si256(o.add(1), _mm256_permute2x128_si256(z, a, 0x30));
            _mm256_storeu_si256(o.add(2), _mm256_permute2x128_si256(m, z, 0x31));
        }
        p += 32;
    }
    p
}
