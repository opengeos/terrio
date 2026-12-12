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

/// The largest dequantized coefficient, in magnitude, that [`try_idct_islow`] transforms in 32-bit
/// lanes. Each value of a pass of the butterfly is linear in its eight inputs, so at most 61,214
/// times the largest of them (the outputs are the largest; found at the corners of the inputs'
/// range): the first pass of coefficients up to 1,173 stays within 32 bits, its outputs are then
/// at most 61,214 x 1,173 / 2^11 + 1 = 35,061, and the values of the second pass at most
/// 61,214 x 35,061 + 2^17 < 2^31. The transform of 8-bit samples has coefficients of at most 1,024
/// in magnitude, dequantized to at most 1,024 + 255 / 2 with 8-bit quantizers. Blocks of a 16-bit
/// quantization table with an entry above 255 are refused whatever their coefficients, before any
/// other work: such tables can dequantize past the bound, and the scalar transform is then the
/// faster one.
#[cfg(any(target_arch = "x86_64", test))]
pub(super) const LANES_MAX: i32 = 1173;

/// [`super::idct::idct_islow`] of eight columns, then eight rows, at once, when the CPU has AVX2,
/// every quantizer is at most 255 and every coefficient and its dequantized value is within
/// [`LANES_MAX`] in magnitude; false, writing nothing, otherwise.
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

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn add(a: __m256i, b: __m256i) -> __m256i {
    _mm256_add_epi32(a, b)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn sub(a: __m256i, b: __m256i) -> __m256i {
    _mm256_sub_epi32(a, b)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn mul(a: __m256i, k: i32) -> __m256i {
    _mm256_mullo_epi32(a, _mm256_set1_epi32(k))
}

/// The even and odd parts of `jidctint.c`'s one-dimensional IDCT of `x` (0 to 7), in each lane.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn butterfly(x: [__m256i; 8]) -> [__m256i; 8] {
    let z1 = mul(add(x[2], x[6]), 4433); // FIX_0_541196100
    let tmp2 = add(z1, mul(x[6], -15137)); // FIX_1_847759065
    let tmp3 = add(z1, mul(x[2], 6270)); // FIX_0_765366865
    let tmp0 = _mm256_slli_epi32(add(x[0], x[4]), 13);
    let tmp1 = _mm256_slli_epi32(sub(x[0], x[4]), 13);
    let (tmp10, tmp13, tmp11, tmp12) = (add(tmp0, tmp3), sub(tmp0, tmp3), add(tmp1, tmp2), sub(tmp1, tmp2));
    let (t0, t1, t2, t3) = (x[7], x[5], x[3], x[1]);
    let (z1, z2, z3, z4) = (add(t0, t3), add(t1, t2), add(t0, t2), add(t1, t3));
    let z5 = mul(add(z3, z4), 9633); // FIX_1_175875602
    let (t0, t1, t2, t3) = (mul(t0, 2446), mul(t1, 16819), mul(t2, 25172), mul(t3, 12299));
    let (z1, z2) = (mul(z1, -7373), mul(z2, -20995));
    let (z3, z4) = (add(mul(z3, -16069), z5), add(mul(z4, -3196), z5));
    let t0 = add(t0, add(z1, z3));
    let t1 = add(t1, add(z2, z4));
    let t2 = add(t2, add(z2, z3));
    let t3 = add(t3, add(z1, z4));
    [add(tmp10, t3), add(tmp11, t2), add(tmp12, t1), add(tmp13, t0), sub(tmp13, t0), sub(tmp12, t1), sub(tmp11, t2), sub(tmp10, t3)]
}

/// The 8x8 matrix of `r` (a row a register) transposed.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn transpose(r: [__m256i; 8]) -> [__m256i; 8] {
    let t: [__m256i; 8] = std::array::from_fn(|k| {
        let (a, b) = (r[k / 2 * 2], r[k / 2 * 2 + 1]);
        if k % 2 == 0 { _mm256_unpacklo_epi32(a, b) } else { _mm256_unpackhi_epi32(a, b) }
    });
    // Within each 128-bit half: columns 0 to 3 (4 to 7) of rows 0 to 3, and of rows 4 to 7.
    let u = [
        _mm256_unpacklo_epi64(t[0], t[2]),
        _mm256_unpackhi_epi64(t[0], t[2]),
        _mm256_unpacklo_epi64(t[1], t[3]),
        _mm256_unpackhi_epi64(t[1], t[3]),
        _mm256_unpacklo_epi64(t[4], t[6]),
        _mm256_unpackhi_epi64(t[4], t[6]),
        _mm256_unpacklo_epi64(t[5], t[7]),
        _mm256_unpackhi_epi64(t[5], t[7]),
    ];
    [
        _mm256_permute2x128_si256(u[0], u[4], 0x20),
        _mm256_permute2x128_si256(u[1], u[5], 0x20),
        _mm256_permute2x128_si256(u[2], u[6], 0x20),
        _mm256_permute2x128_si256(u[3], u[7], 0x20),
        _mm256_permute2x128_si256(u[0], u[4], 0x31),
        _mm256_permute2x128_si256(u[1], u[5], 0x31),
        _mm256_permute2x128_si256(u[2], u[6], 0x31),
        _mm256_permute2x128_si256(u[3], u[7], 0x31),
    ]
}

/// Lanes of `a` within `lim` in magnitude (`i32::MIN` is not): all ones, others zero.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn within(a: __m256i, lim: __m256i) -> __m256i {
    let abs = _mm256_abs_epi32(a);
    _mm256_cmpeq_epi32(_mm256_min_epu32(abs, lim), abs)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn idct_islow_avx2(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) -> bool {
    // SAFETY: the 4 loads of 16 values are within `q`.
    let qs: [__m256i; 4] = std::array::from_fn(|k| unsafe { _mm256_loadu_si256(q.as_ptr().add(16 * k).cast()) });
    let any = _mm256_or_si256(_mm256_or_si256(qs[0], qs[1]), _mm256_or_si256(qs[2], qs[3]));
    if _mm256_testz_si256(any, _mm256_set1_epi16(0xff00u16 as i16)) == 0 {
        return false;
    }
    let lim = _mm256_set1_epi32(LANES_MAX);
    let mut x = [_mm256_setzero_si256(); 8];
    let mut fits = _mm256_set1_epi32(-1);
    for (r, x) in x.iter_mut().enumerate() {
        // SAFETY: row `r` of each, eight values, is in bounds.
        let (k, qr) = unsafe { (_mm256_loadu_si256(coef.as_ptr().add(r * 8).cast()), _mm_loadu_si128(q.as_ptr().add(r * 8).cast())) };
        // Within LANES_MAX, times a 16-bit quantizer: no overflow.
        *x = _mm256_mullo_epi32(k, _mm256_cvtepu16_epi32(qr));
        fits = _mm256_and_si256(fits, _mm256_and_si256(within(k, lim), within(*x, lim)));
    }
    if _mm256_movemask_epi8(fits) != -1 {
        return false;
    }
    let ac = x[1..].iter().fold(_mm256_blend_epi32(x[0], _mm256_setzero_si256(), 1), |a, &v| _mm256_or_si256(a, v));
    if _mm256_testz_si256(ac, ac) == 1 {
        // Only a DC term: every column's shortcut gives `dc << PASS1_BITS`, every row's
        // `descale(that, PASS1_BITS + 3)`.
        let dc = _mm256_cvtsi256_si32(x[0]);
        let v = super::idct::range_limit((dc * 4 + 16) >> 5);
        for r in 0..8 {
            out[r * stride..r * stride + 8].fill(v);
        }
        return true;
    }
    // Columns, a lane each: `descale(v, CONST_BITS - PASS1_BITS)`, then a lane a row.
    let y = butterfly(x);
    let y = transpose(y.map(|v| _mm256_srai_epi32(add(v, _mm256_set1_epi32(1 << 10)), 11)));
    // Rows: `descale(v, CONST_BITS + PASS1_BITS + 3)`, range limited as `range_limit`, then a row a
    // register.
    let y = butterfly(y);
    let rows = transpose(y.map(|v| {
        let v = _mm256_srai_epi32(add(v, _mm256_set1_epi32(1 << 17)), 18);
        let i = _mm256_and_si256(add(v, _mm256_set1_epi32(128)), _mm256_set1_epi32(1023));
        let dark = _mm256_cmpgt_epi32(i, _mm256_set1_epi32(639));
        _mm256_andnot_si256(dark, _mm256_min_epi32(i, _mm256_set1_epi32(255)))
    }));
    for (r, v) in rows.into_iter().enumerate() {
        // Samples 0 to 3 in the low half's first 4 bytes, 4 to 7 in the high half's.
        let p = _mm256_packus_epi32(v, v);
        let p = _mm256_packus_epi16(p, p);
        let lo = _mm_cvtsi128_si32(_mm256_castsi256_si128(p)) as u32;
        let hi = _mm_cvtsi128_si32(_mm256_extracti128_si256(p, 1)) as u32;
        out[r * stride..r * stride + 8].copy_from_slice(&(lo as u64 | (hi as u64) << 32).to_le_bytes());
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

#[cfg(target_arch = "x86_64")]
/// Byte shuffles building 16 bytes of interleaved RGB, from byte `from` of eight pixels, out of
/// eight red then eight green samples (`blue` false) or eight blue samples (`blue` true); -128
/// (high bit set) gives zero.
const fn rgb_shuffle(from: usize, blue: bool) -> [i8; 16] {
    let mut m = [-128i8; 16];
    let mut j = 0;
    while j < 16 {
        let at = from + j;
        let (px, ch) = (at / 3, at % 3);
        if at < 24 {
            m[j] = match (ch, blue) {
                (0, false) => px as i8,
                (1, false) => 8 + px as i8,
                (2, true) => px as i8,
                _ => -128,
            };
        }
        j += 1;
    }
    m
}

#[cfg(target_arch = "x86_64")]
const RGB_SHUFFLES: [[i8; 16]; 4] = [rgb_shuffle(0, false), rgb_shuffle(0, true), rgb_shuffle(16, false), rgb_shuffle(16, true)];

/// `jdcolor.c`'s red, green and blue offsets of 8 Cb and Cr samples, as [`super::color::YCC`]'s
/// tables hold them.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
fn ycc_offsets(cb: __m256i, cr: __m256i) -> [__m256i; 3] {
    use super::color::{FIX_0_34414, FIX_0_71414, FIX_1_40200, FIX_1_77200, ONE_HALF};
    let (cb, cr) = (_mm256_sub_epi32(cb, _mm256_set1_epi32(128)), _mm256_sub_epi32(cr, _mm256_set1_epi32(128)));
    let half = _mm256_set1_epi32(ONE_HALF);
    let r = _mm256_srai_epi32(add(mul(cr, FIX_1_40200), half), 16);
    let b = _mm256_srai_epi32(add(mul(cb, FIX_1_77200), half), 16);
    let g = _mm256_srai_epi32(add(add(mul(cb, -FIX_0_34414), half), mul(cr, -FIX_0_71414)), 16);
    [r, g, b]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn ycc_rgb_avx2(y: &[u8], cb: &[u8], cr: &[u8], out: &mut [u8]) -> usize {
    // SAFETY: each array holds 16 bytes.
    let [rg_a, b_a, rg_b, b_b] = RGB_SHUFFLES.map(|m| unsafe { _mm_loadu_si128(m.as_ptr().cast()) });
    let n = y.len().min(cb.len()).min(cr.len()).min(out.len() / 3);
    let mut p = 0;
    while p + 16 <= n {
        // SAFETY: each slice holds 16 bytes.
        let [yv, cbv, crv] = [&y[p..p + 16], &cb[p..p + 16], &cr[p..p + 16]].map(|s| unsafe { _mm_loadu_si128(s.as_ptr().cast()) });
        let widen = |v: __m128i| [_mm256_cvtepu8_epi32(v), _mm256_cvtepu8_epi32(_mm_srli_si128(v, 8))];
        let ([y0, y1], [cb0, cb1], [cr0, cr1]) = (widen(yv), widen(cbv), widen(crv));
        let (lo, hi) = (ycc_offsets(cb0, cr0), ycc_offsets(cb1, cr1));
        // Each channel's 16 samples in order, clamped to 0..=255 by the saturating packs.
        let [r, g, b]: [__m256i; 3] =
            std::array::from_fn(|c| _mm256_permute4x64_epi64(_mm256_packus_epi32(add(y0, lo[c]), add(y1, hi[c])), 0b11_01_10_00));
        // Per 128-bit half (pixels 0 to 7, 8 to 15): red then green samples, and blue samples.
        let (rg, bb) = (_mm256_packus_epi16(r, g), _mm256_packus_epi16(b, b));
        for (h, (rg, bb)) in
            [(_mm256_castsi256_si128(rg), _mm256_castsi256_si128(bb)), (_mm256_extracti128_si256(rg, 1), _mm256_extracti128_si256(bb, 1))]
                .into_iter()
                .enumerate()
        {
            let a = _mm_or_si128(_mm_shuffle_epi8(rg, rg_a), _mm_shuffle_epi8(bb, b_a));
            let b = _mm_or_si128(_mm_shuffle_epi8(rg, rg_b), _mm_shuffle_epi8(bb, b_b));
            let o = &mut out[3 * (p + 8 * h)..3 * (p + 8 * h) + 24];
            // SAFETY: `o` holds 24 bytes.
            unsafe {
                _mm_storeu_si128(o.as_mut_ptr().cast(), a);
                _mm_storel_epi64(o.as_mut_ptr().add(16).cast(), b);
            }
        }
        p += 16;
    }
    p
}
