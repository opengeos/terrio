// SPDX-FileCopyrightText: Copyright (C) 1991-1996, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1994-1996, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1999, Ken Murchison.
// SPDX-FileCopyrightText: Copyright (C) 1999-2006, MIYASAKA Masaru.
// SPDX-FileCopyrightText: Copyright 2009 Pierre Ossman <ossman@cendio.se> for Cendio AB
// SPDX-FileCopyrightText: Copyright (C) 2009-2012, 2015, 2022, 2024-2025, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2019, 2022, 2024-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2020, 2022, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2011, 2014-2015, 2022, 2024-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jccolor.c
//     src/jcsample.c
//     src/jfdctint.c
//     src/jcdctmgr.c

//! SIMD and scalar kernels for baseline JPEG encoding: RGB to YCbCr conversion with 4:2:0
//! averaged chroma downsampling, libjpeg's 13-bit integer forward DCT (`jpeg_fdct_islow`),
//! reciprocal quantization, and zigzag nonzero-mask extraction.
//!
//! Every SIMD kernel (x86_64 AVX2, x86_64 SSE2, aarch64 NEON) executes the exact same integer
//! arithmetic as the scalar reference path, so encoded JPEG bytes are identical across CPUs.

/// Natural index of each zigzag coefficient `0..64`.
pub(super) const ZIGZAG: [usize; 64] = super::ZIGZAG;

/// Precomputed quantization parameters for an 8x8 block (natural order).
///
/// For each FDCT output `v` in `-8192..=8192` and quantization entry `q` in `1..=255`, the
/// divisor is `d = 8 * q` (`8..=2040`). Rounded away from zero:
/// `qabs = (|v| + 4 * q) / (8 * q) = ((((|v| + half_d) * recip) >> 16) * shift_mul) >> 16`.
#[derive(Clone, Copy)]
pub(super) struct QuantTable {
    /// Quantization values in natural order (`1..=255`).
    pub q: [u16; 64],
    /// `4 * q` (`half_d = d >> 1`), used to round away from zero.
    pub half_d: [i16; 64],
    /// `ceil(2^(16 + shift) / (8 * q))`, where `shift = ceil(log2(8 * q)) - 1` (in `2..=10`).
    pub recip: [u16; 64],
    /// `1 << (16 - shift)`, turning per-lane right shift by `shift` into `mulhi_epu16`.
    pub shift_mul: [u16; 64],
}

impl QuantTable {
    pub(super) fn from_natural(q: [u16; 64]) -> Self {
        let mut half_d = [0i16; 64];
        let mut recip = [0u16; 64];
        let mut shift_mul = [0u16; 64];
        for i in 0..64 {
            let qi = q[i].clamp(1, 255);
            let d = u32::from(qi) * 8;
            // ceil(log2(d)): d is in 8..=2040, so n is in 3..=11 and shift = n - 1 is in 2..=10.
            let n = (d - 1).ilog2() + 1;
            let shift = n - 1;
            let m = (1u32 << (16 + shift)).div_ceil(d);
            debug_assert!(m <= u32::from(u16::MAX));
            half_d[i] = (d >> 1) as i16;
            recip[i] = m as u16;
            shift_mul[i] = (1u32 << (16 - shift)) as u16;
        }
        Self { q, half_d, recip, shift_mul }
    }
}

/// Active SIMD backend chosen once per encode call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum SimdBackend {
    Scalar,
    #[cfg(target_arch = "x86_64")]
    Sse2,
    #[cfg(target_arch = "x86_64")]
    Avx2,
    #[cfg(target_arch = "aarch64")]
    Neon,
}

impl SimdBackend {
    #[inline]
    pub(super) fn detect() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") { Self::Avx2 } else { Self::Sse2 }
        }
        #[cfg(target_arch = "aarch64")]
        {
            Self::Neon
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            Self::Scalar
        }
    }
}

// ─── Scalar reference kernels ───────────────────────────────────────────────────────────────────

/// Converts a single RGB pixel to level-shifted YCbCr (`-128..=127`), exact libjpeg `jccolor.c`
/// 16-bit fixed-point arithmetic (ITU-R BT.601 full-range).
#[inline(always)]
pub(super) fn rgb_to_ycbcr_scalar(r: u8, g: u8, b: u8) -> (i16, i16, i16) {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let y = ((19595 * r + 38470 * g + 7471 * b + 32768) >> 16) - 128;
    let cb = (-11059 * r - 21709 * g + 32768 * b + 32767) >> 16;
    let cr = (32768 * r - 27439 * g - 5329 * b + 32767) >> 16;
    (y as i16, cb as i16, cr as i16)
}

/// Converts a pair of planar RGB rows into two level-shifted Y rows (`padded_w` samples each,
/// edge-replicated past `width`) and one horizontally + vertically averaged 4:2:0 Cb/Cr row
/// (`padded_w / 2` samples each, alternating `+1, +2` bias as libjpeg `h2v2_downsample`).
#[allow(clippy::too_many_arguments)]
pub(super) fn rgb_planar_420_pair(
    backend: SimdBackend,
    r0: &[u8],
    g0: &[u8],
    b0: &[u8],
    r1: &[u8],
    g1: &[u8],
    b1: &[u8],
    width: usize,
    y0: &mut [i16],
    y1: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    assert!(
        width > 0
            && r0.len() >= width
            && g0.len() >= width
            && b0.len() >= width
            && r1.len() >= width
            && g1.len() >= width
            && b1.len() >= width
            && y0.len() >= width
            && y1.len() == y0.len()
            && y0.len().is_multiple_of(2)
            && cb.len() >= y0.len() / 2
            && cr.len() >= y0.len() / 2,
        "planar 4:2:0 slice bounds"
    );
    let simd_w = match backend {
        #[cfg(target_arch = "x86_64")]
        SimdBackend::Avx2 => {
            let n = width & !15;
            if n > 0 {
                // SAFETY: AVX2 detected by caller.
                unsafe { rgb_planar_420_pair_avx2(r0, g0, b0, r1, g1, b1, n, y0, y1, cb, cr) };
            }
            n
        }
        #[cfg(target_arch = "x86_64")]
        SimdBackend::Sse2 => {
            let n = width & !7;
            if n > 0 {
                // SAFETY: SSE2 is baseline on x86_64.
                unsafe { rgb_planar_420_pair_sse2(r0, g0, b0, r1, g1, b1, n, y0, y1, cb, cr) };
            }
            n
        }
        #[cfg(target_arch = "aarch64")]
        SimdBackend::Neon => {
            let n = width & !15;
            if n > 0 {
                // SAFETY: NEON is baseline on aarch64.
                unsafe { rgb_planar_420_pair_neon(r0, g0, b0, r1, g1, b1, n, y0, y1, cb, cr) };
            }
            n
        }
        SimdBackend::Scalar => 0,
    };
    rgb_planar_420_pair_tail_scalar(r0, g0, b0, r1, g1, b1, simd_w, width, y0, y1, cb, cr);
}

#[allow(clippy::too_many_arguments)]
fn rgb_planar_420_pair_tail_scalar(
    r0: &[u8],
    g0: &[u8],
    b0: &[u8],
    r1: &[u8],
    g1: &[u8],
    b1: &[u8],
    start: usize,
    width: usize,
    y0: &mut [i16],
    y1: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    let padded_w = y0.len();
    debug_assert_eq!(start & 1, 0);
    debug_assert!(padded_w.is_multiple_of(2));
    let last = width - 1;
    let mut x = start;
    while x < padded_w {
        let x0 = x.min(last);
        let x1 = (x + 1).min(last);
        let (ya0, cba0, cra0) = rgb_to_ycbcr_scalar(r0[x0], g0[x0], b0[x0]);
        let (ya1, cba1, cra1) = rgb_to_ycbcr_scalar(r0[x1], g0[x1], b0[x1]);
        let (yb0, cbb0, crb0) = rgb_to_ycbcr_scalar(r1[x0], g1[x0], b1[x0]);
        let (yb1, cbb1, crb1) = rgb_to_ycbcr_scalar(r1[x1], g1[x1], b1[x1]);
        y0[x] = ya0;
        y0[x + 1] = ya1;
        y1[x] = yb0;
        y1[x + 1] = yb1;
        let cx = x >> 1;
        let bias = if cx & 1 == 0 { 1i32 } else { 2i32 };
        cb[cx] = ((i32::from(cba0) + i32::from(cba1) + i32::from(cbb0) + i32::from(cbb1) + bias) >> 2) as i16;
        cr[cx] = ((i32::from(cra0) + i32::from(cra1) + i32::from(crb0) + i32::from(crb1) + bias) >> 2) as i16;
        x += 2;
    }
}

/// Converts a pair of pixel-interleaved RGB rows into two Y rows and one 4:2:0 averaged Cb/Cr row.
#[allow(clippy::too_many_arguments)]
pub(super) fn rgb_interleaved_420_pair(
    backend: SimdBackend,
    row0: &[u8],
    row1: &[u8],
    width: usize,
    y0: &mut [i16],
    y1: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    assert!(
        width > 0
            && row0.len() >= width * 3
            && row1.len() >= width * 3
            && y0.len() >= width
            && y1.len() == y0.len()
            && y0.len().is_multiple_of(2)
            && cb.len() >= y0.len() / 2
            && cr.len() >= y0.len() / 2,
        "interleaved 4:2:0 slice bounds"
    );
    let simd_w = match backend {
        #[cfg(target_arch = "x86_64")]
        SimdBackend::Avx2 => {
            let n = width & !15;
            if n > 0 {
                // SAFETY: AVX2 implies SSSE3 (`pshufb`) and AVX2.
                unsafe { rgb_interleaved_420_pair_avx2(row0, row1, n, y0, y1, cb, cr) };
            }
            n
        }
        #[cfg(target_arch = "x86_64")]
        SimdBackend::Sse2 => {
            let n = width & !7;
            if n > 0 {
                // SAFETY: SSE2 is baseline on x86_64.
                unsafe { rgb_interleaved_420_pair_sse2(row0, row1, n, y0, y1, cb, cr) };
            }
            n
        }
        #[cfg(target_arch = "aarch64")]
        SimdBackend::Neon => {
            let n = width & !15;
            if n > 0 {
                // SAFETY: NEON is baseline on aarch64.
                unsafe { rgb_interleaved_420_pair_neon(row0, row1, n, y0, y1, cb, cr) };
            }
            n
        }
        _ => 0,
    };
    rgb_interleaved_420_pair_tail_scalar(row0, row1, simd_w, width, y0, y1, cb, cr);
}

#[allow(clippy::too_many_arguments)]
fn rgb_interleaved_420_pair_tail_scalar(
    row0: &[u8],
    row1: &[u8],
    start: usize,
    width: usize,
    y0: &mut [i16],
    y1: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    let padded_w = y0.len();
    let last = width - 1;
    let mut x = start;
    while x < padded_w {
        let p0 = x.min(last) * 3;
        let p1 = (x + 1).min(last) * 3;
        let (ya0, cba0, cra0) = rgb_to_ycbcr_scalar(row0[p0], row0[p0 + 1], row0[p0 + 2]);
        let (ya1, cba1, cra1) = rgb_to_ycbcr_scalar(row0[p1], row0[p1 + 1], row0[p1 + 2]);
        let (yb0, cbb0, crb0) = rgb_to_ycbcr_scalar(row1[p0], row1[p0 + 1], row1[p0 + 2]);
        let (yb1, cbb1, crb1) = rgb_to_ycbcr_scalar(row1[p1], row1[p1 + 1], row1[p1 + 2]);
        y0[x] = ya0;
        y0[x + 1] = ya1;
        y1[x] = yb0;
        y1[x + 1] = yb1;
        let cx = x >> 1;
        let bias = if cx & 1 == 0 { 1i32 } else { 2i32 };
        cb[cx] = ((i32::from(cba0) + i32::from(cba1) + i32::from(cbb0) + i32::from(cbb1) + bias) >> 2) as i16;
        cr[cx] = ((i32::from(cra0) + i32::from(cra1) + i32::from(crb0) + i32::from(crb1) + bias) >> 2) as i16;
        x += 2;
    }
}

/// Converts a single RGB row (planar or interleaved) into 4:4:4 level-shifted Y, Cb, Cr rows.
#[allow(clippy::too_many_arguments)]
pub(super) fn rgb_planar_444_row(
    backend: SimdBackend,
    r: &[u8],
    g: &[u8],
    b: &[u8],
    width: usize,
    y: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    assert!(
        width > 0
            && r.len() >= width
            && g.len() >= width
            && b.len() >= width
            && y.len() >= width
            && cb.len() >= y.len()
            && cr.len() >= y.len(),
        "planar 4:4:4 slice bounds"
    );
    let simd_w = match backend {
        #[cfg(target_arch = "x86_64")]
        SimdBackend::Avx2 => {
            let n = width & !15;
            if n > 0 {
                // SAFETY: AVX2 detected by caller.
                unsafe { rgb_planar_444_row_avx2(r, g, b, n, y, cb, cr) };
            }
            n
        }
        #[cfg(target_arch = "aarch64")]
        SimdBackend::Neon => {
            let n = width & !15;
            if n > 0 {
                // SAFETY: NEON is baseline on aarch64.
                unsafe { rgb_planar_444_row_neon(r, g, b, n, y, cb, cr) };
            }
            n
        }
        _ => 0,
    };
    let last = width - 1;
    for x in simd_w..y.len() {
        let sx = x.min(last);
        let (yv, cbv, crv) = rgb_to_ycbcr_scalar(r[sx], g[sx], b[sx]);
        y[x] = yv;
        cb[x] = cbv;
        cr[x] = crv;
    }
}

pub(super) fn rgb_interleaved_444_row(backend: SimdBackend, row: &[u8], width: usize, y: &mut [i16], cb: &mut [i16], cr: &mut [i16]) {
    assert!(
        width > 0 && row.len() >= width * 3 && y.len() >= width && cb.len() >= y.len() && cr.len() >= y.len(),
        "interleaved 4:4:4 slice bounds"
    );
    let simd_w = match backend {
        #[cfg(target_arch = "x86_64")]
        SimdBackend::Avx2 => {
            let n = width & !15;
            if n > 0 {
                // SAFETY: AVX2 detected by caller.
                unsafe { rgb_interleaved_444_row_avx2(row, n, y, cb, cr) };
            }
            n
        }
        #[cfg(target_arch = "aarch64")]
        SimdBackend::Neon => {
            let n = width & !15;
            if n > 0 {
                // SAFETY: NEON is baseline on aarch64.
                unsafe { rgb_interleaved_444_row_neon(row, n, y, cb, cr) };
            }
            n
        }
        _ => 0,
    };
    let last = width - 1;
    for x in simd_w..y.len() {
        let p = x.min(last) * 3;
        let (yv, cbv, crv) = rgb_to_ycbcr_scalar(row[p], row[p + 1], row[p + 2]);
        y[x] = yv;
        cb[x] = cbv;
        cr[x] = crv;
    }
}

/// Forward DCT (`jpeg_fdct_islow`) + quantization of two 8x8 blocks read from `(strip_a, col_a)`
/// and `(strip_b, col_b)` with row strides `stride_a` and `stride_b`, using the same `QuantTable`.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) fn fdct_quant_2blocks(
    backend: SimdBackend,
    strip_a: &[i16],
    stride_a: usize,
    col_a: usize,
    strip_b: &[i16],
    stride_b: usize,
    col_b: usize,
    qt: &QuantTable,
    out_a: &mut [i16; 64],
    out_b: &mut [i16; 64],
) {
    assert!(
        col_a + 8 <= stride_a
            && strip_a.len() >= 7 * stride_a + col_a + 8
            && col_b + 8 <= stride_b
            && strip_b.len() >= 7 * stride_b + col_b + 8,
        "fdct_quant_2blocks strip bounds"
    );
    match backend {
        #[cfg(target_arch = "x86_64")]
        SimdBackend::Avx2 => {
            // SAFETY: AVX2 detected by caller.
            unsafe {
                fdct_quant_2blocks_avx2(strip_a, stride_a, col_a, strip_b, stride_b, col_b, qt, out_a, out_b);
            }
        }
        #[cfg(target_arch = "x86_64")]
        SimdBackend::Sse2 => {
            // SAFETY: SSE2 is baseline on x86_64.
            unsafe {
                fdct_quant_1block_sse2(strip_a, stride_a, col_a, qt, out_a);
                fdct_quant_1block_sse2(strip_b, stride_b, col_b, qt, out_b);
            }
        }
        #[cfg(target_arch = "aarch64")]
        SimdBackend::Neon => {
            // SAFETY: NEON is baseline on aarch64.
            unsafe {
                fdct_quant_1block_neon(strip_a, stride_a, col_a, qt, out_a);
                fdct_quant_1block_neon(strip_b, stride_b, col_b, qt, out_b);
            }
        }
        SimdBackend::Scalar => {
            fdct_quant_1block_scalar(strip_a, stride_a, col_a, qt, out_a);
            fdct_quant_1block_scalar(strip_b, stride_b, col_b, qt, out_b);
        }
    }
}

/// Forward DCT + quantization of a single 8x8 block.
#[inline]
pub(super) fn fdct_quant_1block(backend: SimdBackend, strip: &[i16], stride: usize, col: usize, qt: &QuantTable, out: &mut [i16; 64]) {
    assert!(col + 8 <= stride && strip.len() >= 7 * stride + col + 8, "fdct_quant_1block strip bounds");
    match backend {
        #[cfg(target_arch = "x86_64")]
        SimdBackend::Avx2 | SimdBackend::Sse2 => {
            // SAFETY: SSE2 is baseline on x86_64.
            unsafe { fdct_quant_1block_sse2(strip, stride, col, qt, out) };
        }
        #[cfg(target_arch = "aarch64")]
        SimdBackend::Neon => {
            // SAFETY: NEON is baseline on aarch64.
            unsafe { fdct_quant_1block_neon(strip, stride, col, qt, out) };
        }
        SimdBackend::Scalar => {
            fdct_quant_1block_scalar(strip, stride, col, qt, out);
        }
    }
}

/// Permutes a quantized natural-order block into zigzag order and returns a 64-bit mask where bit
/// `k` is set iff `zz[k] != 0`.
#[inline]
pub(super) fn zigzag_and_mask(backend: SimdBackend, nat: &[i16; 64], zz: &mut [i16; 64]) -> u64 {
    for (dst, &src_idx) in zz.iter_mut().zip(ZIGZAG.iter()) {
        *dst = nat[src_idx];
    }
    match backend {
        #[cfg(target_arch = "x86_64")]
        SimdBackend::Avx2 | SimdBackend::Sse2 => {
            // SAFETY: SSE2 is baseline on x86_64.
            unsafe { nonzero_mask_64_sse2(zz) }
        }
        _ => {
            let mut mask = 0u64;
            for (i, &v) in zz.iter().enumerate() {
                if v != 0 {
                    mask |= 1u64 << i;
                }
            }
            mask
        }
    }
}

/// Scalar `jpeg_fdct_islow` + quantization (reference implementation).
pub(super) fn fdct_quant_1block_scalar(strip: &[i16], stride: usize, col: usize, qt: &QuantTable, out: &mut [i16; 64]) {
    let mut ws = [0i16; 64];

    // Pass 1: rows.
    for r in 0..8 {
        let row = &strip[r * stride + col..r * stride + col + 8];
        let d0 = i32::from(row[0]);
        let d1 = i32::from(row[1]);
        let d2 = i32::from(row[2]);
        let d3 = i32::from(row[3]);
        let d4 = i32::from(row[4]);
        let d5 = i32::from(row[5]);
        let d6 = i32::from(row[6]);
        let d7 = i32::from(row[7]);

        let tmp0 = d0 + d7;
        let tmp7 = d0 - d7;
        let tmp1 = d1 + d6;
        let tmp6 = d1 - d6;
        let tmp2 = d2 + d5;
        let tmp5 = d2 - d5;
        let tmp3 = d3 + d4;
        let tmp4 = d3 - d4;

        let tmp10 = tmp0 + tmp3;
        let tmp13 = tmp0 - tmp3;
        let tmp11 = tmp1 + tmp2;
        let tmp12 = tmp1 - tmp2;

        let base = r * 8;
        ws[base] = ((tmp10 + tmp11) << 2) as i16;
        ws[base + 4] = ((tmp10 - tmp11) << 2) as i16;
        ws[base + 2] = ((tmp12 * 4433 + tmp13 * 10703 + 1024) >> 11) as i16;
        ws[base + 6] = ((tmp12 * -10704 + tmp13 * 4433 + 1024) >> 11) as i16;

        ws[base + 7] = ((tmp4 * -11363 + tmp5 * 9633 + tmp6 * -6436 + tmp7 * 2260 + 1024) >> 11) as i16;
        ws[base + 5] = ((tmp4 * 9633 + tmp5 * 2261 + tmp6 * -11362 + tmp7 * 6437 + 1024) >> 11) as i16;
        ws[base + 3] = ((tmp4 * -6436 + tmp5 * -11362 + tmp6 * -2259 + tmp7 * 9633 + 1024) >> 11) as i16;
        ws[base + 1] = ((tmp4 * 2260 + tmp5 * 6437 + tmp6 * 9633 + tmp7 * 11363 + 1024) >> 11) as i16;
    }

    // Pass 2: columns + quantize.
    for c in 0..8 {
        let d0 = i32::from(ws[c]);
        let d1 = i32::from(ws[8 + c]);
        let d2 = i32::from(ws[16 + c]);
        let d3 = i32::from(ws[24 + c]);
        let d4 = i32::from(ws[32 + c]);
        let d5 = i32::from(ws[40 + c]);
        let d6 = i32::from(ws[48 + c]);
        let d7 = i32::from(ws[56 + c]);

        let tmp0 = d0 + d7;
        let tmp7 = d0 - d7;
        let tmp1 = d1 + d6;
        let tmp6 = d1 - d6;
        let tmp2 = d2 + d5;
        let tmp5 = d2 - d5;
        let tmp3 = d3 + d4;
        let tmp4 = d3 - d4;

        let tmp10 = tmp0 + tmp3;
        let tmp13 = tmp0 - tmp3;
        let tmp11 = tmp1 + tmp2;
        let tmp12 = tmp1 - tmp2;

        let vals = [
            ((tmp10 + tmp11 + 2) >> 2) as i16,
            ((tmp4 * 2260 + tmp5 * 6437 + tmp6 * 9633 + tmp7 * 11363 + 16384) >> 15) as i16,
            ((tmp12 * 4433 + tmp13 * 10703 + 16384) >> 15) as i16,
            ((tmp4 * -6436 + tmp5 * -11362 + tmp6 * -2259 + tmp7 * 9633 + 16384) >> 15) as i16,
            ((tmp10 - tmp11 + 2) >> 2) as i16,
            ((tmp4 * 9633 + tmp5 * 2261 + tmp6 * -11362 + tmp7 * 6437 + 16384) >> 15) as i16,
            ((tmp12 * -10704 + tmp13 * 4433 + 16384) >> 15) as i16,
            ((tmp4 * -11363 + tmp5 * 9633 + tmp6 * -6436 + tmp7 * 2260 + 16384) >> 15) as i16,
        ];

        for (r, &v) in vals.iter().enumerate() {
            let idx = r * 8 + c;
            out[idx] = quantize_scalar(v, qt.q[idx]);
        }
    }
}

#[inline(always)]
pub(super) fn quantize_scalar(v: i16, q: u16) -> i16 {
    let d = i32::from(q) * 8;
    let half = d >> 1;
    let vi = i32::from(v);
    let qv = if vi >= 0 { (vi + half) / d } else { -((-vi + half) / d) };
    qv as i16
}

// ─── x86_64 SSE2 kernels ────────────────────────────────────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn nonzero_mask_64_sse2(zz: &[i16; 64]) -> u64 {
    use std::arch::x86_64::*;
    let ptr = zz.as_ptr().cast::<__m128i>();
    let z = _mm_setzero_si128();
    // SAFETY: `zz` is 64 `i16`s = 8 `__m128i`s; unaligned loads are always valid.
    unsafe {
        let m0 =
            _mm_movemask_epi8(_mm_packs_epi16(_mm_cmpeq_epi16(_mm_loadu_si128(ptr), z), _mm_cmpeq_epi16(_mm_loadu_si128(ptr.add(1)), z)))
                as u16 as u64;
        let m1 = _mm_movemask_epi8(_mm_packs_epi16(
            _mm_cmpeq_epi16(_mm_loadu_si128(ptr.add(2)), z),
            _mm_cmpeq_epi16(_mm_loadu_si128(ptr.add(3)), z),
        )) as u16 as u64;
        let m2 = _mm_movemask_epi8(_mm_packs_epi16(
            _mm_cmpeq_epi16(_mm_loadu_si128(ptr.add(4)), z),
            _mm_cmpeq_epi16(_mm_loadu_si128(ptr.add(5)), z),
        )) as u16 as u64;
        let m3 = _mm_movemask_epi8(_mm_packs_epi16(
            _mm_cmpeq_epi16(_mm_loadu_si128(ptr.add(6)), z),
            _mm_cmpeq_epi16(_mm_loadu_si128(ptr.add(7)), z),
        )) as u16 as u64;
        !(m0 | (m1 << 16) | (m2 << 32) | (m3 << 48))
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[inline]
unsafe fn rgb_to_ycbcr_8_sse2(
    r: std::arch::x86_64::__m128i,
    g: std::arch::x86_64::__m128i,
    b: std::arch::x86_64::__m128i,
) -> (std::arch::x86_64::__m128i, std::arch::x86_64::__m128i, std::arch::x86_64::__m128i) {
    use std::arch::x86_64::*;
    let zero = _mm_setzero_si128();
    let rg_lo = _mm_unpacklo_epi16(r, g);
    let rg_hi = _mm_unpackhi_epi16(r, g);
    let gb_lo = _mm_unpacklo_epi16(g, b);
    let gb_hi = _mm_unpackhi_epi16(g, b);
    let b0_lo = _mm_unpacklo_epi16(b, zero);
    let b0_hi = _mm_unpackhi_epi16(b, zero);
    let r0_lo = _mm_unpacklo_epi16(r, zero);
    let r0_hi = _mm_unpackhi_epi16(r, zero);

    // Y = ((19595*R - 27066*G + 7471*B + 32768) >> 16) + G - 128
    let k_y_rg = _mm_setr_epi16(19595, -27066, 19595, -27066, 19595, -27066, 19595, -27066);
    let k_y_b = _mm_setr_epi16(7471, 0, 7471, 0, 7471, 0, 7471, 0);
    let round_y = _mm_set1_epi32(32768);
    let y_lo = _mm_srai_epi32(_mm_add_epi32(_mm_add_epi32(_mm_madd_epi16(rg_lo, k_y_rg), _mm_madd_epi16(b0_lo, k_y_b)), round_y), 16);
    let y_hi = _mm_srai_epi32(_mm_add_epi32(_mm_add_epi32(_mm_madd_epi16(rg_hi, k_y_rg), _mm_madd_epi16(b0_hi, k_y_b)), round_y), 16);
    let y = _mm_sub_epi16(_mm_add_epi16(_mm_packs_epi32(y_lo, y_hi), g), _mm_set1_epi16(128));

    // Cb = (-11059*R - 21709*G + (B << 15) + 32767) >> 16
    let k_cb_rg = _mm_setr_epi16(-11059, -21709, -11059, -21709, -11059, -21709, -11059, -21709);
    let round_c = _mm_set1_epi32(32767);
    let cb_lo = _mm_srai_epi32(_mm_add_epi32(_mm_add_epi32(_mm_madd_epi16(rg_lo, k_cb_rg), _mm_slli_epi32(b0_lo, 15)), round_c), 16);
    let cb_hi = _mm_srai_epi32(_mm_add_epi32(_mm_add_epi32(_mm_madd_epi16(rg_hi, k_cb_rg), _mm_slli_epi32(b0_hi, 15)), round_c), 16);
    let cb = _mm_packs_epi32(cb_lo, cb_hi);

    // Cr = ((R << 15) - 27439*G - 5329*B + 32767) >> 16
    let k_cr_gb = _mm_setr_epi16(-27439, -5329, -27439, -5329, -27439, -5329, -27439, -5329);
    let cr_lo = _mm_srai_epi32(_mm_add_epi32(_mm_add_epi32(_mm_madd_epi16(gb_lo, k_cr_gb), _mm_slli_epi32(r0_lo, 15)), round_c), 16);
    let cr_hi = _mm_srai_epi32(_mm_add_epi32(_mm_add_epi32(_mm_madd_epi16(gb_hi, k_cr_gb), _mm_slli_epi32(r0_hi, 15)), round_c), 16);
    let cr = _mm_packs_epi32(cr_lo, cr_hi);

    (y, cb, cr)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[allow(clippy::too_many_arguments)]
unsafe fn rgb_planar_420_pair_sse2(
    r0: &[u8],
    g0: &[u8],
    b0: &[u8],
    r1: &[u8],
    g1: &[u8],
    b1: &[u8],
    n: usize,
    y0: &mut [i16],
    y1: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    use std::arch::x86_64::*;
    let zero = _mm_setzero_si128();
    let ones = _mm_set1_epi16(1);
    let bias = _mm_setr_epi32(1, 2, 1, 2);
    let mut x = 0;
    while x < n {
        // SAFETY: `x + 8 <= n <= width`, all slices have length >= width (or width/2 for chroma).
        unsafe {
            let rv0 = _mm_unpacklo_epi8(_mm_loadl_epi64(r0.as_ptr().add(x).cast()), zero);
            let gv0 = _mm_unpacklo_epi8(_mm_loadl_epi64(g0.as_ptr().add(x).cast()), zero);
            let bv0 = _mm_unpacklo_epi8(_mm_loadl_epi64(b0.as_ptr().add(x).cast()), zero);
            let rv1 = _mm_unpacklo_epi8(_mm_loadl_epi64(r1.as_ptr().add(x).cast()), zero);
            let gv1 = _mm_unpacklo_epi8(_mm_loadl_epi64(g1.as_ptr().add(x).cast()), zero);
            let bv1 = _mm_unpacklo_epi8(_mm_loadl_epi64(b1.as_ptr().add(x).cast()), zero);

            let (yv0, cbv0, crv0) = rgb_to_ycbcr_8_sse2(rv0, gv0, bv0);
            let (yv1, cbv1, crv1) = rgb_to_ycbcr_8_sse2(rv1, gv1, bv1);
            _mm_storeu_si128(y0.as_mut_ptr().add(x).cast(), yv0);
            _mm_storeu_si128(y1.as_mut_ptr().add(x).cast(), yv1);

            let cb_sum = _mm_srai_epi32(_mm_add_epi32(_mm_madd_epi16(_mm_add_epi16(cbv0, cbv1), ones), bias), 2);
            let cr_sum = _mm_srai_epi32(_mm_add_epi32(_mm_madd_epi16(_mm_add_epi16(crv0, crv1), ones), bias), 2);
            let cb_pack = _mm_packs_epi32(cb_sum, cb_sum);
            let cr_pack = _mm_packs_epi32(cr_sum, cr_sum);
            _mm_storel_epi64(cb.as_mut_ptr().add(x >> 1).cast(), cb_pack);
            _mm_storel_epi64(cr.as_mut_ptr().add(x >> 1).cast(), cr_pack);
        }
        x += 8;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[allow(clippy::too_many_arguments)]
unsafe fn rgb_interleaved_420_pair_sse2(
    row0: &[u8],
    row1: &[u8],
    n: usize,
    y0: &mut [i16],
    y1: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    use std::arch::x86_64::*;
    let ones = _mm_set1_epi16(1);
    let bias = _mm_setr_epi32(1, 2, 1, 2);
    let mut x = 0;
    while x < n {
        let p0 = &row0[x * 3..x * 3 + 24];
        let p1 = &row1[x * 3..x * 3 + 24];
        let rv0 = _mm_setr_epi16(
            i16::from(p0[0]),
            i16::from(p0[3]),
            i16::from(p0[6]),
            i16::from(p0[9]),
            i16::from(p0[12]),
            i16::from(p0[15]),
            i16::from(p0[18]),
            i16::from(p0[21]),
        );
        let gv0 = _mm_setr_epi16(
            i16::from(p0[1]),
            i16::from(p0[4]),
            i16::from(p0[7]),
            i16::from(p0[10]),
            i16::from(p0[13]),
            i16::from(p0[16]),
            i16::from(p0[19]),
            i16::from(p0[22]),
        );
        let bv0 = _mm_setr_epi16(
            i16::from(p0[2]),
            i16::from(p0[5]),
            i16::from(p0[8]),
            i16::from(p0[11]),
            i16::from(p0[14]),
            i16::from(p0[17]),
            i16::from(p0[20]),
            i16::from(p0[23]),
        );
        let rv1 = _mm_setr_epi16(
            i16::from(p1[0]),
            i16::from(p1[3]),
            i16::from(p1[6]),
            i16::from(p1[9]),
            i16::from(p1[12]),
            i16::from(p1[15]),
            i16::from(p1[18]),
            i16::from(p1[21]),
        );
        let gv1 = _mm_setr_epi16(
            i16::from(p1[1]),
            i16::from(p1[4]),
            i16::from(p1[7]),
            i16::from(p1[10]),
            i16::from(p1[13]),
            i16::from(p1[16]),
            i16::from(p1[19]),
            i16::from(p1[22]),
        );
        let bv1 = _mm_setr_epi16(
            i16::from(p1[2]),
            i16::from(p1[5]),
            i16::from(p1[8]),
            i16::from(p1[11]),
            i16::from(p1[14]),
            i16::from(p1[17]),
            i16::from(p1[20]),
            i16::from(p1[23]),
        );
        // SAFETY: `x + 8 <= n <= width`, output buffers cover `padded_w` (and `padded_w / 2`).
        unsafe {
            let (yv0, cbv0, crv0) = rgb_to_ycbcr_8_sse2(rv0, gv0, bv0);
            let (yv1, cbv1, crv1) = rgb_to_ycbcr_8_sse2(rv1, gv1, bv1);
            _mm_storeu_si128(y0.as_mut_ptr().add(x).cast(), yv0);
            _mm_storeu_si128(y1.as_mut_ptr().add(x).cast(), yv1);

            let cb_sum = _mm_srai_epi32(_mm_add_epi32(_mm_madd_epi16(_mm_add_epi16(cbv0, cbv1), ones), bias), 2);
            let cr_sum = _mm_srai_epi32(_mm_add_epi32(_mm_madd_epi16(_mm_add_epi16(crv0, crv1), ones), bias), 2);
            _mm_storel_epi64(cb.as_mut_ptr().add(x >> 1).cast(), _mm_packs_epi32(cb_sum, cb_sum));
            _mm_storel_epi64(cr.as_mut_ptr().add(x >> 1).cast(), _mm_packs_epi32(cr_sum, cr_sum));
        }
        x += 8;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[inline]
unsafe fn transpose_8x8_sse2(r: &mut [std::arch::x86_64::__m128i; 8]) {
    use std::arch::x86_64::*;
    let t0 = _mm_unpacklo_epi16(r[0], r[1]);
    let t1 = _mm_unpackhi_epi16(r[0], r[1]);
    let t2 = _mm_unpacklo_epi16(r[2], r[3]);
    let t3 = _mm_unpackhi_epi16(r[2], r[3]);
    let t4 = _mm_unpacklo_epi16(r[4], r[5]);
    let t5 = _mm_unpackhi_epi16(r[4], r[5]);
    let t6 = _mm_unpacklo_epi16(r[6], r[7]);
    let t7 = _mm_unpackhi_epi16(r[6], r[7]);

    let s0 = _mm_unpacklo_epi32(t0, t2);
    let s1 = _mm_unpackhi_epi32(t0, t2);
    let s2 = _mm_unpacklo_epi32(t1, t3);
    let s3 = _mm_unpackhi_epi32(t1, t3);
    let s4 = _mm_unpacklo_epi32(t4, t6);
    let s5 = _mm_unpackhi_epi32(t4, t6);
    let s6 = _mm_unpacklo_epi32(t5, t7);
    let s7 = _mm_unpackhi_epi32(t5, t7);

    r[0] = _mm_unpacklo_epi64(s0, s4);
    r[1] = _mm_unpackhi_epi64(s0, s4);
    r[2] = _mm_unpacklo_epi64(s1, s5);
    r[3] = _mm_unpackhi_epi64(s1, s5);
    r[4] = _mm_unpacklo_epi64(s2, s6);
    r[5] = _mm_unpackhi_epi64(s2, s6);
    r[6] = _mm_unpacklo_epi64(s3, s7);
    r[7] = _mm_unpackhi_epi64(s3, s7);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[inline]
unsafe fn fdct_1d_sse2<const PASS2: bool>(v: &mut [std::arch::x86_64::__m128i; 8]) {
    use std::arch::x86_64::*;
    let tmp0 = _mm_add_epi16(v[0], v[7]);
    let tmp7 = _mm_sub_epi16(v[0], v[7]);
    let tmp1 = _mm_add_epi16(v[1], v[6]);
    let tmp6 = _mm_sub_epi16(v[1], v[6]);
    let tmp2 = _mm_add_epi16(v[2], v[5]);
    let tmp5 = _mm_sub_epi16(v[2], v[5]);
    let tmp3 = _mm_add_epi16(v[3], v[4]);
    let tmp4 = _mm_sub_epi16(v[3], v[4]);

    let tmp10 = _mm_add_epi16(tmp0, tmp3);
    let tmp13 = _mm_sub_epi16(tmp0, tmp3);
    let tmp11 = _mm_add_epi16(tmp1, tmp2);
    let tmp12 = _mm_sub_epi16(tmp1, tmp2);

    if PASS2 {
        let two = _mm_set1_epi16(2);
        v[0] = _mm_srai_epi16(_mm_add_epi16(_mm_add_epi16(tmp10, tmp11), two), 2);
        v[4] = _mm_srai_epi16(_mm_add_epi16(_mm_sub_epi16(tmp10, tmp11), two), 2);
    } else {
        v[0] = _mm_slli_epi16(_mm_add_epi16(tmp10, tmp11), 2);
        v[4] = _mm_slli_epi16(_mm_sub_epi16(tmp10, tmp11), 2);
    }

    let round = _mm_set1_epi32(if PASS2 { 16384 } else { 1024 });

    let t12_13_lo = _mm_unpacklo_epi16(tmp12, tmp13);
    let t12_13_hi = _mm_unpackhi_epi16(tmp12, tmp13);
    let k_c2 = _mm_setr_epi16(4433, 10703, 4433, 10703, 4433, 10703, 4433, 10703);
    let k_c6 = _mm_setr_epi16(-10704, 4433, -10704, 4433, -10704, 4433, -10704, 4433);
    macro_rules! descale {
        ($lo:expr, $hi:expr) => {{
            let l = if PASS2 { _mm_srai_epi32(_mm_add_epi32($lo, round), 15) } else { _mm_srai_epi32(_mm_add_epi32($lo, round), 11) };
            let h = if PASS2 { _mm_srai_epi32(_mm_add_epi32($hi, round), 15) } else { _mm_srai_epi32(_mm_add_epi32($hi, round), 11) };
            _mm_packs_epi32(l, h)
        }};
    }
    v[2] = descale!(_mm_madd_epi16(t12_13_lo, k_c2), _mm_madd_epi16(t12_13_hi, k_c2));
    v[6] = descale!(_mm_madd_epi16(t12_13_lo, k_c6), _mm_madd_epi16(t12_13_hi, k_c6));

    let t45_lo = _mm_unpacklo_epi16(tmp4, tmp5);
    let t45_hi = _mm_unpackhi_epi16(tmp4, tmp5);
    let t67_lo = _mm_unpacklo_epi16(tmp6, tmp7);
    let t67_hi = _mm_unpackhi_epi16(tmp6, tmp7);

    macro_rules! odd_out {
        ($a:expr, $b:expr, $c:expr, $d:expr) => {{
            let k45 = _mm_setr_epi16($a, $b, $a, $b, $a, $b, $a, $b);
            let k67 = _mm_setr_epi16($c, $d, $c, $d, $c, $d, $c, $d);
            let lo = _mm_add_epi32(_mm_madd_epi16(t45_lo, k45), _mm_madd_epi16(t67_lo, k67));
            let hi = _mm_add_epi32(_mm_madd_epi16(t45_hi, k45), _mm_madd_epi16(t67_hi, k67));
            descale!(lo, hi)
        }};
    }

    v[7] = odd_out!(-11363, 9633, -6436, 2260);
    v[5] = odd_out!(9633, 2261, -11362, 6437);
    v[3] = odd_out!(-6436, -11362, -2259, 9633);
    v[1] = odd_out!(2260, 6437, 9633, 11363);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn fdct_quant_1block_sse2(strip: &[i16], stride: usize, col: usize, qt: &QuantTable, out: &mut [i16; 64]) {
    use std::arch::x86_64::*;
    let mut rows = [_mm_setzero_si128(); 8];
    for (r, slot) in rows.iter_mut().enumerate() {
        // SAFETY: caller guarantees `strip` has at least `8 * stride` elements and `col + 8 <= stride`.
        *slot = unsafe { _mm_loadu_si128(strip.as_ptr().add(r * stride + col).cast()) };
    }
    // SAFETY: SSE2 is enabled on this function.
    unsafe {
        transpose_8x8_sse2(&mut rows);
        fdct_1d_sse2::<false>(&mut rows);
        transpose_8x8_sse2(&mut rows);
        fdct_1d_sse2::<true>(&mut rows);

        for (r, &v) in rows.iter().enumerate() {
            let off = r * 8;
            let half_d = _mm_loadu_si128(qt.half_d.as_ptr().add(off).cast());
            let recip = _mm_loadu_si128(qt.recip.as_ptr().add(off).cast());
            let shift_mul = _mm_loadu_si128(qt.shift_mul.as_ptr().add(off).cast());
            let sign = _mm_srai_epi16(v, 15);
            let abs_v = _mm_sub_epi16(_mm_xor_si128(v, sign), sign);
            let t = _mm_add_epi16(abs_v, half_d);
            let hi = _mm_mulhi_epu16(t, recip);
            let qabs = _mm_mulhi_epu16(hi, shift_mul);
            let res = _mm_sub_epi16(_mm_xor_si128(qabs, sign), sign);
            _mm_storeu_si128(out.as_mut_ptr().add(off).cast(), res);
        }
    }
}

// ─── x86_64 AVX2 kernels ────────────────────────────────────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn deinterleave_rgb_16_avx2(ptr: *const u8) -> (std::arch::x86_64::__m256i, std::arch::x86_64::__m256i, std::arch::x86_64::__m256i) {
    use std::arch::x86_64::*;
    // Load exactly 48 bytes (16 RGB pixels) as 3 x 16-byte chunks with zero overread.
    // SAFETY: caller guarantees at least 48 readable bytes at `ptr`.
    let (c0, c1, c2) = unsafe { (_mm_loadu_si128(ptr.cast()), _mm_loadu_si128(ptr.add(16).cast()), _mm_loadu_si128(ptr.add(32).cast())) };
    const M: i8 = -1;
    let r0 = _mm_shuffle_epi8(c0, _mm_setr_epi8(0, 3, 6, 9, 12, 15, M, M, M, M, M, M, M, M, M, M));
    let r1 = _mm_shuffle_epi8(c1, _mm_setr_epi8(M, M, M, M, M, M, 2, 5, 8, 11, 14, M, M, M, M, M));
    let r2 = _mm_shuffle_epi8(c2, _mm_setr_epi8(M, M, M, M, M, M, M, M, M, M, M, 1, 4, 7, 10, 13));
    let r = _mm_or_si128(_mm_or_si128(r0, r1), r2);

    let g0 = _mm_shuffle_epi8(c0, _mm_setr_epi8(1, 4, 7, 10, 13, M, M, M, M, M, M, M, M, M, M, M));
    let g1 = _mm_shuffle_epi8(c1, _mm_setr_epi8(M, M, M, M, M, 0, 3, 6, 9, 12, 15, M, M, M, M, M));
    let g2 = _mm_shuffle_epi8(c2, _mm_setr_epi8(M, M, M, M, M, M, M, M, M, M, M, 2, 5, 8, 11, 14));
    let g = _mm_or_si128(_mm_or_si128(g0, g1), g2);

    let b0 = _mm_shuffle_epi8(c0, _mm_setr_epi8(2, 5, 8, 11, 14, M, M, M, M, M, M, M, M, M, M, M));
    let b1 = _mm_shuffle_epi8(c1, _mm_setr_epi8(M, M, M, M, M, 1, 4, 7, 10, 13, M, M, M, M, M, M));
    let b2 = _mm_shuffle_epi8(c2, _mm_setr_epi8(M, M, M, M, M, M, M, M, M, M, 0, 3, 6, 9, 12, 15));
    let b = _mm_or_si128(_mm_or_si128(b0, b1), b2);

    (_mm256_cvtepu8_epi16(r), _mm256_cvtepu8_epi16(g), _mm256_cvtepu8_epi16(b))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn rgb_to_ycbcr_16_avx2(
    r: std::arch::x86_64::__m256i,
    g: std::arch::x86_64::__m256i,
    b: std::arch::x86_64::__m256i,
) -> (std::arch::x86_64::__m256i, std::arch::x86_64::__m256i, std::arch::x86_64::__m256i) {
    use std::arch::x86_64::*;
    let zero = _mm256_setzero_si256();
    let rg_lo = _mm256_unpacklo_epi16(r, g);
    let rg_hi = _mm256_unpackhi_epi16(r, g);
    let gb_lo = _mm256_unpacklo_epi16(g, b);
    let gb_hi = _mm256_unpackhi_epi16(g, b);
    let b0_lo = _mm256_unpacklo_epi16(b, zero);
    let b0_hi = _mm256_unpackhi_epi16(b, zero);
    let r0_lo = _mm256_unpacklo_epi16(r, zero);
    let r0_hi = _mm256_unpackhi_epi16(r, zero);

    let k_y_rg = _mm256_set1_epi32(((-27066i16 as u16 as u32) << 16) as i32 | 19595);
    let k_y_b = _mm256_set1_epi32(7471);
    let round_y = _mm256_set1_epi32(32768);
    let y_lo = _mm256_srai_epi32(
        _mm256_add_epi32(_mm256_add_epi32(_mm256_madd_epi16(rg_lo, k_y_rg), _mm256_madd_epi16(b0_lo, k_y_b)), round_y),
        16,
    );
    let y_hi = _mm256_srai_epi32(
        _mm256_add_epi32(_mm256_add_epi32(_mm256_madd_epi16(rg_hi, k_y_rg), _mm256_madd_epi16(b0_hi, k_y_b)), round_y),
        16,
    );
    let y = _mm256_sub_epi16(_mm256_add_epi16(_mm256_packs_epi32(y_lo, y_hi), g), _mm256_set1_epi16(128));

    let k_cb_rg = _mm256_set1_epi32(((-21709i16 as u16 as u32) << 16 | (-11059i16 as u16 as u32)) as i32);
    let round_c = _mm256_set1_epi32(32767);
    let cb_lo =
        _mm256_srai_epi32(_mm256_add_epi32(_mm256_add_epi32(_mm256_madd_epi16(rg_lo, k_cb_rg), _mm256_slli_epi32(b0_lo, 15)), round_c), 16);
    let cb_hi =
        _mm256_srai_epi32(_mm256_add_epi32(_mm256_add_epi32(_mm256_madd_epi16(rg_hi, k_cb_rg), _mm256_slli_epi32(b0_hi, 15)), round_c), 16);
    let cb = _mm256_packs_epi32(cb_lo, cb_hi);

    let k_cr_gb = _mm256_set1_epi32(((-5329i16 as u16 as u32) << 16 | (-27439i16 as u16 as u32)) as i32);
    let cr_lo =
        _mm256_srai_epi32(_mm256_add_epi32(_mm256_add_epi32(_mm256_madd_epi16(gb_lo, k_cr_gb), _mm256_slli_epi32(r0_lo, 15)), round_c), 16);
    let cr_hi =
        _mm256_srai_epi32(_mm256_add_epi32(_mm256_add_epi32(_mm256_madd_epi16(gb_hi, k_cr_gb), _mm256_slli_epi32(r0_hi, 15)), round_c), 16);
    let cr = _mm256_packs_epi32(cr_lo, cr_hi);

    (y, cb, cr)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn downsample_chroma_16_to_8_avx2(c0: std::arch::x86_64::__m256i, c1: std::arch::x86_64::__m256i) -> std::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    let ones = _mm256_set1_epi16(1);
    let bias = _mm256_setr_epi32(1, 2, 1, 2, 1, 2, 1, 2);
    let sum = _mm256_srai_epi32(_mm256_add_epi32(_mm256_madd_epi16(_mm256_add_epi16(c0, c1), ones), bias), 2);
    let lo = _mm256_castsi256_si128(sum);
    let hi = _mm256_extracti128_si256::<1>(sum);
    _mm_packs_epi32(lo, hi)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn rgb_planar_420_pair_avx2(
    r0: &[u8],
    g0: &[u8],
    b0: &[u8],
    r1: &[u8],
    g1: &[u8],
    b1: &[u8],
    n: usize,
    y0: &mut [i16],
    y1: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    use std::arch::x86_64::*;
    let mut x = 0;
    while x < n {
        // SAFETY: `x + 16 <= n <= width`, output buffers have length >= padded_w (or padded_w/2).
        unsafe {
            let rv0 = _mm256_cvtepu8_epi16(_mm_loadu_si128(r0.as_ptr().add(x).cast()));
            let gv0 = _mm256_cvtepu8_epi16(_mm_loadu_si128(g0.as_ptr().add(x).cast()));
            let bv0 = _mm256_cvtepu8_epi16(_mm_loadu_si128(b0.as_ptr().add(x).cast()));
            let rv1 = _mm256_cvtepu8_epi16(_mm_loadu_si128(r1.as_ptr().add(x).cast()));
            let gv1 = _mm256_cvtepu8_epi16(_mm_loadu_si128(g1.as_ptr().add(x).cast()));
            let bv1 = _mm256_cvtepu8_epi16(_mm_loadu_si128(b1.as_ptr().add(x).cast()));

            let (yv0, cbv0, crv0) = rgb_to_ycbcr_16_avx2(rv0, gv0, bv0);
            let (yv1, cbv1, crv1) = rgb_to_ycbcr_16_avx2(rv1, gv1, bv1);
            _mm256_storeu_si256(y0.as_mut_ptr().add(x).cast(), yv0);
            _mm256_storeu_si256(y1.as_mut_ptr().add(x).cast(), yv1);
            _mm_storeu_si128(cb.as_mut_ptr().add(x >> 1).cast(), downsample_chroma_16_to_8_avx2(cbv0, cbv1));
            _mm_storeu_si128(cr.as_mut_ptr().add(x >> 1).cast(), downsample_chroma_16_to_8_avx2(crv0, crv1));
        }
        x += 16;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn rgb_interleaved_420_pair_avx2(
    row0: &[u8],
    row1: &[u8],
    n: usize,
    y0: &mut [i16],
    y1: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    use std::arch::x86_64::*;
    let mut x = 0;
    while x < n {
        // SAFETY: `x + 16 <= n <= width`, so `(x + 16) * 3 <= row.len()`.
        unsafe {
            let (rv0, gv0, bv0) = deinterleave_rgb_16_avx2(row0.as_ptr().add(x * 3));
            let (rv1, gv1, bv1) = deinterleave_rgb_16_avx2(row1.as_ptr().add(x * 3));
            let (yv0, cbv0, crv0) = rgb_to_ycbcr_16_avx2(rv0, gv0, bv0);
            let (yv1, cbv1, crv1) = rgb_to_ycbcr_16_avx2(rv1, gv1, bv1);
            _mm256_storeu_si256(y0.as_mut_ptr().add(x).cast(), yv0);
            _mm256_storeu_si256(y1.as_mut_ptr().add(x).cast(), yv1);
            _mm_storeu_si128(cb.as_mut_ptr().add(x >> 1).cast(), downsample_chroma_16_to_8_avx2(cbv0, cbv1));
            _mm_storeu_si128(cr.as_mut_ptr().add(x >> 1).cast(), downsample_chroma_16_to_8_avx2(crv0, crv1));
        }
        x += 16;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn rgb_planar_444_row_avx2(r: &[u8], g: &[u8], b: &[u8], n: usize, y: &mut [i16], cb: &mut [i16], cr: &mut [i16]) {
    use std::arch::x86_64::*;
    let mut x = 0;
    while x < n {
        // SAFETY: `x + 16 <= n <= width`.
        unsafe {
            let rv = _mm256_cvtepu8_epi16(_mm_loadu_si128(r.as_ptr().add(x).cast()));
            let gv = _mm256_cvtepu8_epi16(_mm_loadu_si128(g.as_ptr().add(x).cast()));
            let bv = _mm256_cvtepu8_epi16(_mm_loadu_si128(b.as_ptr().add(x).cast()));
            let (yv, cbv, crv) = rgb_to_ycbcr_16_avx2(rv, gv, bv);
            _mm256_storeu_si256(y.as_mut_ptr().add(x).cast(), yv);
            _mm256_storeu_si256(cb.as_mut_ptr().add(x).cast(), cbv);
            _mm256_storeu_si256(cr.as_mut_ptr().add(x).cast(), crv);
        }
        x += 16;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn rgb_interleaved_444_row_avx2(row: &[u8], n: usize, y: &mut [i16], cb: &mut [i16], cr: &mut [i16]) {
    use std::arch::x86_64::*;
    let mut x = 0;
    while x < n {
        // SAFETY: `x + 16 <= n <= width`.
        unsafe {
            let (rv, gv, bv) = deinterleave_rgb_16_avx2(row.as_ptr().add(x * 3));
            let (yv, cbv, crv) = rgb_to_ycbcr_16_avx2(rv, gv, bv);
            _mm256_storeu_si256(y.as_mut_ptr().add(x).cast(), yv);
            _mm256_storeu_si256(cb.as_mut_ptr().add(x).cast(), cbv);
            _mm256_storeu_si256(cr.as_mut_ptr().add(x).cast(), crv);
        }
        x += 16;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn transpose_2x_8x8_avx2(r: &mut [std::arch::x86_64::__m256i; 8]) {
    use std::arch::x86_64::*;
    let t0 = _mm256_unpacklo_epi16(r[0], r[1]);
    let t1 = _mm256_unpackhi_epi16(r[0], r[1]);
    let t2 = _mm256_unpacklo_epi16(r[2], r[3]);
    let t3 = _mm256_unpackhi_epi16(r[2], r[3]);
    let t4 = _mm256_unpacklo_epi16(r[4], r[5]);
    let t5 = _mm256_unpackhi_epi16(r[4], r[5]);
    let t6 = _mm256_unpacklo_epi16(r[6], r[7]);
    let t7 = _mm256_unpackhi_epi16(r[6], r[7]);

    let s0 = _mm256_unpacklo_epi32(t0, t2);
    let s1 = _mm256_unpackhi_epi32(t0, t2);
    let s2 = _mm256_unpacklo_epi32(t1, t3);
    let s3 = _mm256_unpackhi_epi32(t1, t3);
    let s4 = _mm256_unpacklo_epi32(t4, t6);
    let s5 = _mm256_unpackhi_epi32(t4, t6);
    let s6 = _mm256_unpacklo_epi32(t5, t7);
    let s7 = _mm256_unpackhi_epi32(t5, t7);

    r[0] = _mm256_unpacklo_epi64(s0, s4);
    r[1] = _mm256_unpackhi_epi64(s0, s4);
    r[2] = _mm256_unpacklo_epi64(s1, s5);
    r[3] = _mm256_unpackhi_epi64(s1, s5);
    r[4] = _mm256_unpacklo_epi64(s2, s6);
    r[5] = _mm256_unpackhi_epi64(s2, s6);
    r[6] = _mm256_unpacklo_epi64(s3, s7);
    r[7] = _mm256_unpackhi_epi64(s3, s7);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn fdct_1d_2blocks_avx2<const PASS2: bool>(v: &mut [std::arch::x86_64::__m256i; 8]) {
    use std::arch::x86_64::*;
    let tmp0 = _mm256_add_epi16(v[0], v[7]);
    let tmp7 = _mm256_sub_epi16(v[0], v[7]);
    let tmp1 = _mm256_add_epi16(v[1], v[6]);
    let tmp6 = _mm256_sub_epi16(v[1], v[6]);
    let tmp2 = _mm256_add_epi16(v[2], v[5]);
    let tmp5 = _mm256_sub_epi16(v[2], v[5]);
    let tmp3 = _mm256_add_epi16(v[3], v[4]);
    let tmp4 = _mm256_sub_epi16(v[3], v[4]);

    let tmp10 = _mm256_add_epi16(tmp0, tmp3);
    let tmp13 = _mm256_sub_epi16(tmp0, tmp3);
    let tmp11 = _mm256_add_epi16(tmp1, tmp2);
    let tmp12 = _mm256_sub_epi16(tmp1, tmp2);

    if PASS2 {
        let two = _mm256_set1_epi16(2);
        v[0] = _mm256_srai_epi16(_mm256_add_epi16(_mm256_add_epi16(tmp10, tmp11), two), 2);
        v[4] = _mm256_srai_epi16(_mm256_add_epi16(_mm256_sub_epi16(tmp10, tmp11), two), 2);
    } else {
        v[0] = _mm256_slli_epi16(_mm256_add_epi16(tmp10, tmp11), 2);
        v[4] = _mm256_slli_epi16(_mm256_sub_epi16(tmp10, tmp11), 2);
    }

    let round = _mm256_set1_epi32(if PASS2 { 16384 } else { 1024 });

    macro_rules! pair_i16 {
        ($a:expr, $b:expr) => {
            _mm256_set1_epi32((($b as i16 as u16 as u32) << 16 | ($a as i16 as u16 as u32)) as i32)
        };
    }
    macro_rules! descale {
        ($lo:expr, $hi:expr) => {{
            let l = if PASS2 {
                _mm256_srai_epi32(_mm256_add_epi32($lo, round), 15)
            } else {
                _mm256_srai_epi32(_mm256_add_epi32($lo, round), 11)
            };
            let h = if PASS2 {
                _mm256_srai_epi32(_mm256_add_epi32($hi, round), 15)
            } else {
                _mm256_srai_epi32(_mm256_add_epi32($hi, round), 11)
            };
            _mm256_packs_epi32(l, h)
        }};
    }

    let t12_13_lo = _mm256_unpacklo_epi16(tmp12, tmp13);
    let t12_13_hi = _mm256_unpackhi_epi16(tmp12, tmp13);
    let k_c2 = pair_i16!(4433, 10703);
    let k_c6 = pair_i16!(-10704, 4433);
    v[2] = descale!(_mm256_madd_epi16(t12_13_lo, k_c2), _mm256_madd_epi16(t12_13_hi, k_c2));
    v[6] = descale!(_mm256_madd_epi16(t12_13_lo, k_c6), _mm256_madd_epi16(t12_13_hi, k_c6));

    let t45_lo = _mm256_unpacklo_epi16(tmp4, tmp5);
    let t45_hi = _mm256_unpackhi_epi16(tmp4, tmp5);
    let t67_lo = _mm256_unpacklo_epi16(tmp6, tmp7);
    let t67_hi = _mm256_unpackhi_epi16(tmp6, tmp7);

    macro_rules! odd_out {
        ($a:expr, $b:expr, $c:expr, $d:expr) => {{
            let k45 = pair_i16!($a, $b);
            let k67 = pair_i16!($c, $d);
            let lo = _mm256_add_epi32(_mm256_madd_epi16(t45_lo, k45), _mm256_madd_epi16(t67_lo, k67));
            let hi = _mm256_add_epi32(_mm256_madd_epi16(t45_hi, k45), _mm256_madd_epi16(t67_hi, k67));
            descale!(lo, hi)
        }};
    }

    v[7] = odd_out!(-11363, 9633, -6436, 2260);
    v[5] = odd_out!(9633, 2261, -11362, 6437);
    v[3] = odd_out!(-6436, -11362, -2259, 9633);
    v[1] = odd_out!(2260, 6437, 9633, 11363);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn fdct_quant_2blocks_avx2(
    strip_a: &[i16],
    stride_a: usize,
    col_a: usize,
    strip_b: &[i16],
    stride_b: usize,
    col_b: usize,
    qt: &QuantTable,
    out_a: &mut [i16; 64],
    out_b: &mut [i16; 64],
) {
    use std::arch::x86_64::*;
    let mut rows = [_mm256_setzero_si256(); 8];
    let contiguous = std::ptr::eq(strip_a.as_ptr(), strip_b.as_ptr()) && stride_a == stride_b && col_b == col_a + 8;
    // SAFETY: caller guarantees `strip_a` and `strip_b` cover 8 rows of 8 elements at `col_a`/`col_b`.
    unsafe {
        if contiguous {
            for (r, slot) in rows.iter_mut().enumerate() {
                *slot = _mm256_loadu_si256(strip_a.as_ptr().add(r * stride_a + col_a).cast());
            }
        } else {
            for (r, slot) in rows.iter_mut().enumerate() {
                let lo = _mm_loadu_si128(strip_a.as_ptr().add(r * stride_a + col_a).cast());
                let hi = _mm_loadu_si128(strip_b.as_ptr().add(r * stride_b + col_b).cast());
                *slot = _mm256_set_m128i(hi, lo);
            }
        }

        transpose_2x_8x8_avx2(&mut rows);
        fdct_1d_2blocks_avx2::<false>(&mut rows);
        transpose_2x_8x8_avx2(&mut rows);
        fdct_1d_2blocks_avx2::<true>(&mut rows);

        for (r, &v) in rows.iter().enumerate() {
            let off = r * 8;
            let half_d = _mm256_broadcastsi128_si256(_mm_loadu_si128(qt.half_d.as_ptr().add(off).cast()));
            let recip = _mm256_broadcastsi128_si256(_mm_loadu_si128(qt.recip.as_ptr().add(off).cast()));
            let shift_mul = _mm256_broadcastsi128_si256(_mm_loadu_si128(qt.shift_mul.as_ptr().add(off).cast()));
            let sign = _mm256_srai_epi16(v, 15);
            let abs_v = _mm256_abs_epi16(v);
            let t = _mm256_add_epi16(abs_v, half_d);
            let hi = _mm256_mulhi_epu16(t, recip);
            let qabs = _mm256_mulhi_epu16(hi, shift_mul);
            let res = _mm256_sub_epi16(_mm256_xor_si256(qabs, sign), sign);
            _mm_storeu_si128(out_a.as_mut_ptr().add(off).cast(), _mm256_castsi256_si128(res));
            _mm_storeu_si128(out_b.as_mut_ptr().add(off).cast(), _mm256_extracti128_si256::<1>(res));
        }
    }
}

// ─── aarch64 NEON kernels ───────────────────────────────────────────────────────────────────────

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn rgb_to_ycbcr_8_neon(
    r: std::arch::aarch64::int16x8_t,
    g: std::arch::aarch64::int16x8_t,
    b: std::arch::aarch64::int16x8_t,
) -> (std::arch::aarch64::int16x8_t, std::arch::aarch64::int16x8_t, std::arch::aarch64::int16x8_t) {
    use std::arch::aarch64::*;
    let (r_lo, r_hi) = (vget_low_s16(r), vget_high_s16(r));
    let (g_lo, g_hi) = (vget_low_s16(g), vget_high_s16(g));
    let (b_lo, b_hi) = (vget_low_s16(b), vget_high_s16(b));

    let round_y = vdupq_n_s32(32768);
    let round_c = vdupq_n_s32(32767);

    // Y = ((19595*R - 27066*G + 7471*B + 32768) >> 16) + G - 128
    let y_lo = vmlal_n_s16(vmlal_n_s16(vmlal_n_s16(round_y, r_lo, 19595), g_lo, -27066), b_lo, 7471);
    let y_hi = vmlal_n_s16(vmlal_n_s16(vmlal_n_s16(round_y, r_hi, 19595), g_hi, -27066), b_hi, 7471);
    let y = vsubq_s16(vaddq_s16(vcombine_s16(vshrn_n_s32::<16>(y_lo), vshrn_n_s32::<16>(y_hi)), g), vdupq_n_s16(128));

    // Cb = (-11059*R - 21709*G + (B << 15) + 32767) >> 16
    let cb_lo = vaddq_s32(vmlal_n_s16(vmlal_n_s16(round_c, r_lo, -11059), g_lo, -21709), vshlq_n_s32::<15>(vmovl_s16(b_lo)));
    let cb_hi = vaddq_s32(vmlal_n_s16(vmlal_n_s16(round_c, r_hi, -11059), g_hi, -21709), vshlq_n_s32::<15>(vmovl_s16(b_hi)));
    let cb = vcombine_s16(vshrn_n_s32::<16>(cb_lo), vshrn_n_s32::<16>(cb_hi));

    // Cr = ((R << 15) - 27439*G - 5329*B + 32767) >> 16
    let cr_lo = vaddq_s32(vmlal_n_s16(vmlal_n_s16(round_c, g_lo, -27439), b_lo, -5329), vshlq_n_s32::<15>(vmovl_s16(r_lo)));
    let cr_hi = vaddq_s32(vmlal_n_s16(vmlal_n_s16(round_c, g_hi, -27439), b_hi, -5329), vshlq_n_s32::<15>(vmovl_s16(r_hi)));
    let cr = vcombine_s16(vshrn_n_s32::<16>(cr_lo), vshrn_n_s32::<16>(cr_hi));

    (y, cb, cr)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn downsample_chroma_8_to_4_neon(
    c0: std::arch::aarch64::int16x8_t,
    c1: std::arch::aarch64::int16x8_t,
) -> std::arch::aarch64::int16x4_t {
    use std::arch::aarch64::*;
    const BIAS: [i32; 4] = [1, 2, 1, 2];
    let bias = unsafe { vld1q_s32(BIAS.as_ptr()) };
    let pair_sum = vpaddlq_s16(vaddq_s16(c0, c1));
    vshrn_n_s32::<2>(vaddq_s32(pair_sum, bias))
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn rgb_planar_420_pair_neon(
    r0: &[u8],
    g0: &[u8],
    b0: &[u8],
    r1: &[u8],
    g1: &[u8],
    b1: &[u8],
    n: usize,
    y0: &mut [i16],
    y1: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    use std::arch::aarch64::*;
    let mut x = 0;
    while x < n {
        unsafe {
            let rv0 = vld1q_u8(r0.as_ptr().add(x));
            let gv0 = vld1q_u8(g0.as_ptr().add(x));
            let bv0 = vld1q_u8(b0.as_ptr().add(x));
            let rv1 = vld1q_u8(r1.as_ptr().add(x));
            let gv1 = vld1q_u8(g1.as_ptr().add(x));
            let bv1 = vld1q_u8(b1.as_ptr().add(x));

            let (ya_lo, cba_lo, cra_lo) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(rv0))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(gv0))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(bv0))),
            );
            let (ya_hi, cba_hi, cra_hi) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(rv0))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(gv0))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(bv0))),
            );
            let (yb_lo, cbb_lo, crb_lo) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(rv1))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(gv1))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(bv1))),
            );
            let (yb_hi, cbb_hi, crb_hi) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(rv1))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(gv1))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(bv1))),
            );

            vst1q_s16(y0.as_mut_ptr().add(x), ya_lo);
            vst1q_s16(y0.as_mut_ptr().add(x + 8), ya_hi);
            vst1q_s16(y1.as_mut_ptr().add(x), yb_lo);
            vst1q_s16(y1.as_mut_ptr().add(x + 8), yb_hi);

            let cb_out = vcombine_s16(downsample_chroma_8_to_4_neon(cba_lo, cbb_lo), downsample_chroma_8_to_4_neon(cba_hi, cbb_hi));
            let cr_out = vcombine_s16(downsample_chroma_8_to_4_neon(cra_lo, crb_lo), downsample_chroma_8_to_4_neon(cra_hi, crb_hi));
            vst1q_s16(cb.as_mut_ptr().add(x >> 1), cb_out);
            vst1q_s16(cr.as_mut_ptr().add(x >> 1), cr_out);
        }
        x += 16;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn rgb_interleaved_420_pair_neon(
    row0: &[u8],
    row1: &[u8],
    n: usize,
    y0: &mut [i16],
    y1: &mut [i16],
    cb: &mut [i16],
    cr: &mut [i16],
) {
    use std::arch::aarch64::*;
    let mut x = 0;
    while x < n {
        unsafe {
            let p0 = vld3q_u8(row0.as_ptr().add(x * 3));
            let p1 = vld3q_u8(row1.as_ptr().add(x * 3));

            let (ya_lo, cba_lo, cra_lo) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(p0.0))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(p0.1))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(p0.2))),
            );
            let (ya_hi, cba_hi, cra_hi) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(p0.0))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(p0.1))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(p0.2))),
            );
            let (yb_lo, cbb_lo, crb_lo) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(p1.0))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(p1.1))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(p1.2))),
            );
            let (yb_hi, cbb_hi, crb_hi) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(p1.0))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(p1.1))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(p1.2))),
            );

            vst1q_s16(y0.as_mut_ptr().add(x), ya_lo);
            vst1q_s16(y0.as_mut_ptr().add(x + 8), ya_hi);
            vst1q_s16(y1.as_mut_ptr().add(x), yb_lo);
            vst1q_s16(y1.as_mut_ptr().add(x + 8), yb_hi);

            let cb_out = vcombine_s16(downsample_chroma_8_to_4_neon(cba_lo, cbb_lo), downsample_chroma_8_to_4_neon(cba_hi, cbb_hi));
            let cr_out = vcombine_s16(downsample_chroma_8_to_4_neon(cra_lo, crb_lo), downsample_chroma_8_to_4_neon(cra_hi, crb_hi));
            vst1q_s16(cb.as_mut_ptr().add(x >> 1), cb_out);
            vst1q_s16(cr.as_mut_ptr().add(x >> 1), cr_out);
        }
        x += 16;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn rgb_planar_444_row_neon(r: &[u8], g: &[u8], b: &[u8], n: usize, y: &mut [i16], cb: &mut [i16], cr: &mut [i16]) {
    use std::arch::aarch64::*;
    let mut x = 0;
    while x < n {
        unsafe {
            let rv = vld1q_u8(r.as_ptr().add(x));
            let gv = vld1q_u8(g.as_ptr().add(x));
            let bv = vld1q_u8(b.as_ptr().add(x));
            let (y_lo, cb_lo, cr_lo) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(rv))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(gv))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(bv))),
            );
            let (y_hi, cb_hi, cr_hi) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(rv))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(gv))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(bv))),
            );
            vst1q_s16(y.as_mut_ptr().add(x), y_lo);
            vst1q_s16(y.as_mut_ptr().add(x + 8), y_hi);
            vst1q_s16(cb.as_mut_ptr().add(x), cb_lo);
            vst1q_s16(cb.as_mut_ptr().add(x + 8), cb_hi);
            vst1q_s16(cr.as_mut_ptr().add(x), cr_lo);
            vst1q_s16(cr.as_mut_ptr().add(x + 8), cr_hi);
        }
        x += 16;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn rgb_interleaved_444_row_neon(row: &[u8], n: usize, y: &mut [i16], cb: &mut [i16], cr: &mut [i16]) {
    use std::arch::aarch64::*;
    let mut x = 0;
    while x < n {
        unsafe {
            let p = vld3q_u8(row.as_ptr().add(x * 3));
            let (y_lo, cb_lo, cr_lo) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(p.0))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(p.1))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(p.2))),
            );
            let (y_hi, cb_hi, cr_hi) = rgb_to_ycbcr_8_neon(
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(p.0))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(p.1))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(p.2))),
            );
            vst1q_s16(y.as_mut_ptr().add(x), y_lo);
            vst1q_s16(y.as_mut_ptr().add(x + 8), y_hi);
            vst1q_s16(cb.as_mut_ptr().add(x), cb_lo);
            vst1q_s16(cb.as_mut_ptr().add(x + 8), cb_hi);
            vst1q_s16(cr.as_mut_ptr().add(x), cr_lo);
            vst1q_s16(cr.as_mut_ptr().add(x + 8), cr_hi);
        }
        x += 16;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn transpose_8x8_neon(r: &mut [std::arch::aarch64::int16x8_t; 8]) {
    use std::arch::aarch64::*;
    let t0 = vtrn1q_s16(r[0], r[1]);
    let t1 = vtrn2q_s16(r[0], r[1]);
    let t2 = vtrn1q_s16(r[2], r[3]);
    let t3 = vtrn2q_s16(r[2], r[3]);
    let t4 = vtrn1q_s16(r[4], r[5]);
    let t5 = vtrn2q_s16(r[4], r[5]);
    let t6 = vtrn1q_s16(r[6], r[7]);
    let t7 = vtrn2q_s16(r[6], r[7]);

    let s0 = vreinterpretq_s16_s32(vtrn1q_s32(vreinterpretq_s32_s16(t0), vreinterpretq_s32_s16(t2)));
    let s1 = vreinterpretq_s16_s32(vtrn1q_s32(vreinterpretq_s32_s16(t1), vreinterpretq_s32_s16(t3)));
    let s2 = vreinterpretq_s16_s32(vtrn2q_s32(vreinterpretq_s32_s16(t0), vreinterpretq_s32_s16(t2)));
    let s3 = vreinterpretq_s16_s32(vtrn2q_s32(vreinterpretq_s32_s16(t1), vreinterpretq_s32_s16(t3)));
    let s4 = vreinterpretq_s16_s32(vtrn1q_s32(vreinterpretq_s32_s16(t4), vreinterpretq_s32_s16(t6)));
    let s5 = vreinterpretq_s16_s32(vtrn1q_s32(vreinterpretq_s32_s16(t5), vreinterpretq_s32_s16(t7)));
    let s6 = vreinterpretq_s16_s32(vtrn2q_s32(vreinterpretq_s32_s16(t4), vreinterpretq_s32_s16(t6)));
    let s7 = vreinterpretq_s16_s32(vtrn2q_s32(vreinterpretq_s32_s16(t5), vreinterpretq_s32_s16(t7)));

    r[0] = vreinterpretq_s16_s64(vtrn1q_s64(vreinterpretq_s64_s16(s0), vreinterpretq_s64_s16(s4)));
    r[1] = vreinterpretq_s16_s64(vtrn1q_s64(vreinterpretq_s64_s16(s1), vreinterpretq_s64_s16(s5)));
    r[2] = vreinterpretq_s16_s64(vtrn1q_s64(vreinterpretq_s64_s16(s2), vreinterpretq_s64_s16(s6)));
    r[3] = vreinterpretq_s16_s64(vtrn1q_s64(vreinterpretq_s64_s16(s3), vreinterpretq_s64_s16(s7)));
    r[4] = vreinterpretq_s16_s64(vtrn2q_s64(vreinterpretq_s64_s16(s0), vreinterpretq_s64_s16(s4)));
    r[5] = vreinterpretq_s16_s64(vtrn2q_s64(vreinterpretq_s64_s16(s1), vreinterpretq_s64_s16(s5)));
    r[6] = vreinterpretq_s16_s64(vtrn2q_s64(vreinterpretq_s64_s16(s2), vreinterpretq_s64_s16(s6)));
    r[7] = vreinterpretq_s16_s64(vtrn2q_s64(vreinterpretq_s64_s16(s3), vreinterpretq_s64_s16(s7)));
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn fdct_1d_neon<const PASS2: bool>(v: &mut [std::arch::aarch64::int16x8_t; 8]) {
    use std::arch::aarch64::*;
    let tmp0 = vaddq_s16(v[0], v[7]);
    let tmp7 = vsubq_s16(v[0], v[7]);
    let tmp1 = vaddq_s16(v[1], v[6]);
    let tmp6 = vsubq_s16(v[1], v[6]);
    let tmp2 = vaddq_s16(v[2], v[5]);
    let tmp5 = vsubq_s16(v[2], v[5]);
    let tmp3 = vaddq_s16(v[3], v[4]);
    let tmp4 = vsubq_s16(v[3], v[4]);

    let tmp10 = vaddq_s16(tmp0, tmp3);
    let tmp13 = vsubq_s16(tmp0, tmp3);
    let tmp11 = vaddq_s16(tmp1, tmp2);
    let tmp12 = vsubq_s16(tmp1, tmp2);

    if PASS2 {
        let two = vdupq_n_s16(2);
        v[0] = vshrq_n_s16::<2>(vaddq_s16(vaddq_s16(tmp10, tmp11), two));
        v[4] = vshrq_n_s16::<2>(vaddq_s16(vsubq_s16(tmp10, tmp11), two));
    } else {
        v[0] = vshlq_n_s16::<2>(vaddq_s16(tmp10, tmp11));
        v[4] = vshlq_n_s16::<2>(vsubq_s16(tmp10, tmp11));
    }

    let round = vdupq_n_s32(if PASS2 { 16384 } else { 1024 });
    macro_rules! descale {
        ($lo:expr, $hi:expr) => {{
            if PASS2 {
                vcombine_s16(vshrn_n_s32::<15>($lo), vshrn_n_s32::<15>($hi))
            } else {
                vcombine_s16(vshrn_n_s32::<11>($lo), vshrn_n_s32::<11>($hi))
            }
        }};
    }

    let (t12_lo, t12_hi) = (vget_low_s16(tmp12), vget_high_s16(tmp12));
    let (t13_lo, t13_hi) = (vget_low_s16(tmp13), vget_high_s16(tmp13));
    v[2] = descale!(
        vmlal_n_s16(vmlal_n_s16(round, t12_lo, 4433), t13_lo, 10703),
        vmlal_n_s16(vmlal_n_s16(round, t12_hi, 4433), t13_hi, 10703)
    );
    v[6] = descale!(
        vmlal_n_s16(vmlal_n_s16(round, t12_lo, -10704), t13_lo, 4433),
        vmlal_n_s16(vmlal_n_s16(round, t12_hi, -10704), t13_hi, 4433)
    );

    let (t4_lo, t4_hi) = (vget_low_s16(tmp4), vget_high_s16(tmp4));
    let (t5_lo, t5_hi) = (vget_low_s16(tmp5), vget_high_s16(tmp5));
    let (t6_lo, t6_hi) = (vget_low_s16(tmp6), vget_high_s16(tmp6));
    let (t7_lo, t7_hi) = (vget_low_s16(tmp7), vget_high_s16(tmp7));

    macro_rules! odd_out {
        ($a:expr, $b:expr, $c:expr, $d:expr) => {{
            let lo = vmlal_n_s16(vmlal_n_s16(vmlal_n_s16(vmlal_n_s16(round, t4_lo, $a), t5_lo, $b), t6_lo, $c), t7_lo, $d);
            let hi = vmlal_n_s16(vmlal_n_s16(vmlal_n_s16(vmlal_n_s16(round, t4_hi, $a), t5_hi, $b), t6_hi, $c), t7_hi, $d);
            descale!(lo, hi)
        }};
    }

    v[7] = odd_out!(-11363, 9633, -6436, 2260);
    v[5] = odd_out!(9633, 2261, -11362, 6437);
    v[3] = odd_out!(-6436, -11362, -2259, 9633);
    v[1] = odd_out!(2260, 6437, 9633, 11363);
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn fdct_quant_1block_neon(strip: &[i16], stride: usize, col: usize, qt: &QuantTable, out: &mut [i16; 64]) {
    use std::arch::aarch64::*;
    let mut rows = [vdupq_n_s16(0); 8];
    for (r, slot) in rows.iter_mut().enumerate() {
        *slot = unsafe { vld1q_s16(strip.as_ptr().add(r * stride + col)) };
    }
    unsafe {
        transpose_8x8_neon(&mut rows);
        fdct_1d_neon::<false>(&mut rows);
        transpose_8x8_neon(&mut rows);
        fdct_1d_neon::<true>(&mut rows);

        for (r, &v) in rows.iter().enumerate() {
            let off = r * 8;
            let half_d = vld1q_s16(qt.half_d.as_ptr().add(off));
            let recip = vld1q_u16(qt.recip.as_ptr().add(off));
            let shift_mul = vld1q_u16(qt.shift_mul.as_ptr().add(off));
            let sign = vshrq_n_s16::<15>(v);
            let abs_v = vreinterpretq_u16_s16(vabsq_s16(v));
            let t = vaddq_u16(abs_v, vreinterpretq_u16_s16(half_d));
            let hi = vcombine_u16(
                vshrn_n_u32::<16>(vmull_u16(vget_low_u16(t), vget_low_u16(recip))),
                vshrn_n_u32::<16>(vmull_u16(vget_high_u16(t), vget_high_u16(recip))),
            );
            let qabs = vcombine_u16(
                vshrn_n_u32::<16>(vmull_u16(vget_low_u16(hi), vget_low_u16(shift_mul))),
                vshrn_n_u32::<16>(vmull_u16(vget_high_u16(hi), vget_high_u16(shift_mul))),
            );
            let qabs_s = vreinterpretq_s16_u16(qabs);
            let res = vsubq_s16(veorq_s16(qabs_s, sign), sign);
            vst1q_s16(out.as_mut_ptr().add(off), res);
        }
    }
}
