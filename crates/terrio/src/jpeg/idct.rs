// SPDX-FileCopyrightText: Copyright (C) 1991-1998, Thomas G. Lane.
// SPDX-FileCopyrightText: Modification developed 2002-2018 by Guido Vollbeding.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2020, 2022, 2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 1994-1998, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2022, 2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jidctint.c
//     src/jidctred.c

//! libjpeg's integer IDCTs: the full 8x8 "islow" (`jidctint.c`) and the DCT-scaled 4x4, 2x2 and
//! 1x1 ones (`jidctred.c`), with libjpeg's output range limiting.

/// libjpeg's slow-but-accurate integer IDCT (`jpeg_idct_islow`), with its output range limiting:
/// with AVX2, eight columns or rows at a time ([`super::decode_simd::try_idct_islow`]), when the quantizers (8-bit)
/// and coefficients fit its lanes, otherwise in 64-bit arithmetic, one column or row at a time.
pub(super) fn idct_islow(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
    if !super::decode_simd::try_idct_islow(coef, q, out, stride) {
        idct_islow_scalar(coef, q, out, stride);
    }
}

/// [`idct_islow`] in 64-bit arithmetic, for any coefficients.
#[inline(never)]
pub(super) fn idct_islow_scalar(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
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
        // A column without AC terms, as libjpeg shortcuts it: the butterfly gives its DC term
        // times 2^PASS1_BITS on every row.
        if x[1..].iter().all(|v| *v == 0) {
            let dc = (x[0] << PASS1_BITS) as i32 as i64;
            for r in 0..8 {
                ws[r * 8 + col] = dc;
            }
            continue;
        }
        let y = butterfly(x);
        for r in 0..8 {
            ws[r * 8 + col] = descale(y[r], CONST_BITS - PASS1_BITS) as i32 as i64;
        }
    }
    for row in 0..8 {
        let x: [i64; 8] = std::array::from_fn(|c| ws[row * 8 + c]);
        let o = &mut out[row * stride..row * stride + 8];
        // A row without AC terms: one value, as the butterfly gives it.
        if x[1..].iter().all(|v| *v == 0) {
            o.fill(range_limit(descale(x[0], PASS1_BITS + 3) as i32));
            continue;
        }
        let y = butterfly(x);
        for c in 0..8 {
            o[c] = range_limit(descale(y[c], CONST_BITS + PASS1_BITS + 3) as i32);
        }
    }
}

/// libjpeg's post-IDCT range limiting: the sample centred on 128 and clamped, its value taken
/// modulo 1024 first, as the lookup table is indexed. Written as arithmetic and a select rather
/// than a branch on the sample's range, so that it can compile to conditional moves: samples fall
/// on either side of 0, so a branch on the sign would be mispredicted about half the time.
pub(super) fn range_limit(v: i32) -> u8 {
    // Centred, modulo 1024: 0 to 255 are samples, 256 to 639 too bright, 640 to 1023 too dark.
    let i = v.wrapping_add(128) & 1023;
    if i >= 640 { 0 } else { i.min(255) as u8 }
}

/// libjpeg's reduced 4x4 integer IDCT (`jpeg_idct_4x4` in `jidctred.c`).
pub(super) fn idct_4x4(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
    const CONST_BITS: i32 = 13;
    const PASS1_BITS: i32 = 2;
    const F_0_211164243: i64 = 1730;
    const F_0_509795579: i64 = 4176;
    const F_0_601344887: i64 = 4926;
    const F_0_765366865: i64 = 6270;
    const F_0_899976223: i64 = 7373;
    const F_1_061594337: i64 = 8697;
    const F_1_451774981: i64 = 11893;
    const F_1_847759065: i64 = 15137;
    const F_2_172734803: i64 = 17799;
    const F_2_562915447: i64 = 20995;
    let descale = |x: i64, n: i32| (x + (1i64 << (n - 1))) >> n;

    let mut ws = [0i64; 32]; // 4 rows x 8 cols (col 4 unused in row pass)
    for col in [0usize, 1, 2, 3, 5, 6, 7] {
        let x0 = coef[col] as i64 * q[col] as i64;
        let x1 = coef[8 + col] as i64 * q[8 + col] as i64;
        let x2 = coef[16 + col] as i64 * q[16 + col] as i64;
        let x3 = coef[24 + col] as i64 * q[24 + col] as i64;
        let x5 = coef[40 + col] as i64 * q[40 + col] as i64;
        let x6 = coef[48 + col] as i64 * q[48 + col] as i64;
        let x7 = coef[56 + col] as i64 * q[56 + col] as i64;
        if (x1 | x2 | x3 | x5 | x6 | x7) == 0 {
            let dc = (x0 << PASS1_BITS) as i32 as i64;
            ws[col] = dc;
            ws[8 + col] = dc;
            ws[16 + col] = dc;
            ws[24 + col] = dc;
            continue;
        }
        let tmp0 = x0 << (CONST_BITS + 1);
        let tmp2 = x2 * F_1_847759065 + x6 * -F_0_765366865;
        let tmp10 = tmp0 + tmp2;
        let tmp12 = tmp0 - tmp2;
        let odd0 = x7 * -F_0_211164243 + x5 * F_1_451774981 + x3 * -F_2_172734803 + x1 * F_1_061594337;
        let odd2 = x7 * -F_0_509795579 + x5 * -F_0_601344887 + x3 * F_0_899976223 + x1 * F_2_562915447;
        ws[col] = descale(tmp10 + odd2, CONST_BITS - PASS1_BITS + 1) as i32 as i64;
        ws[24 + col] = descale(tmp10 - odd2, CONST_BITS - PASS1_BITS + 1) as i32 as i64;
        ws[8 + col] = descale(tmp12 + odd0, CONST_BITS - PASS1_BITS + 1) as i32 as i64;
        ws[16 + col] = descale(tmp12 - odd0, CONST_BITS - PASS1_BITS + 1) as i32 as i64;
    }
    for row in 0..4 {
        let base = row * 8;
        let x0 = ws[base];
        let x1 = ws[base + 1];
        let x2 = ws[base + 2];
        let x3 = ws[base + 3];
        let x5 = ws[base + 5];
        let x6 = ws[base + 6];
        let x7 = ws[base + 7];
        let o = &mut out[row * stride..row * stride + 4];
        if (x1 | x2 | x3 | x5 | x6 | x7) == 0 {
            o.fill(range_limit(descale(x0, PASS1_BITS + 3) as i32));
            continue;
        }
        let tmp0 = x0 << (CONST_BITS + 1);
        let tmp2 = x2 * F_1_847759065 + x6 * -F_0_765366865;
        let tmp10 = tmp0 + tmp2;
        let tmp12 = tmp0 - tmp2;
        let odd0 = x7 * -F_0_211164243 + x5 * F_1_451774981 + x3 * -F_2_172734803 + x1 * F_1_061594337;
        let odd2 = x7 * -F_0_509795579 + x5 * -F_0_601344887 + x3 * F_0_899976223 + x1 * F_2_562915447;
        o[0] = range_limit(descale(tmp10 + odd2, CONST_BITS + PASS1_BITS + 3 + 1) as i32);
        o[3] = range_limit(descale(tmp10 - odd2, CONST_BITS + PASS1_BITS + 3 + 1) as i32);
        o[1] = range_limit(descale(tmp12 + odd0, CONST_BITS + PASS1_BITS + 3 + 1) as i32);
        o[2] = range_limit(descale(tmp12 - odd0, CONST_BITS + PASS1_BITS + 3 + 1) as i32);
    }
}

/// libjpeg's reduced 2x2 integer IDCT (`jpeg_idct_2x2` in `jidctred.c`).
pub(super) fn idct_2x2(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
    const CONST_BITS: i32 = 13;
    const PASS1_BITS: i32 = 2;
    const F_0_720959822: i64 = 5906;
    const F_0_850430095: i64 = 6967;
    const F_1_272758580: i64 = 10426;
    const F_3_624509785: i64 = 29692;
    let descale = |x: i64, n: i32| (x + (1i64 << (n - 1))) >> n;

    let mut ws = [0i64; 16]; // 2 rows x 8 cols (cols 2, 4, 6 unused in row pass)
    for col in [0usize, 1, 3, 5, 7] {
        let x0 = coef[col] as i64 * q[col] as i64;
        let x1 = coef[8 + col] as i64 * q[8 + col] as i64;
        let x3 = coef[24 + col] as i64 * q[24 + col] as i64;
        let x5 = coef[40 + col] as i64 * q[40 + col] as i64;
        let x7 = coef[56 + col] as i64 * q[56 + col] as i64;
        if (x1 | x3 | x5 | x7) == 0 {
            let dc = (x0 << PASS1_BITS) as i32 as i64;
            ws[col] = dc;
            ws[8 + col] = dc;
            continue;
        }
        let tmp10 = x0 << (CONST_BITS + 2);
        let tmp0 = x7 * -F_0_720959822 + x5 * F_0_850430095 + x3 * -F_1_272758580 + x1 * F_3_624509785;
        ws[col] = descale(tmp10 + tmp0, CONST_BITS - PASS1_BITS + 2) as i32 as i64;
        ws[8 + col] = descale(tmp10 - tmp0, CONST_BITS - PASS1_BITS + 2) as i32 as i64;
    }
    for row in 0..2 {
        let base = row * 8;
        let x0 = ws[base];
        let x1 = ws[base + 1];
        let x3 = ws[base + 3];
        let x5 = ws[base + 5];
        let x7 = ws[base + 7];
        let o = &mut out[row * stride..row * stride + 2];
        if (x1 | x3 | x5 | x7) == 0 {
            o.fill(range_limit(descale(x0, PASS1_BITS + 3) as i32));
            continue;
        }
        let tmp10 = x0 << (CONST_BITS + 2);
        let tmp0 = x7 * -F_0_720959822 + x5 * F_0_850430095 + x3 * -F_1_272758580 + x1 * F_3_624509785;
        o[0] = range_limit(descale(tmp10 + tmp0, CONST_BITS + PASS1_BITS + 3 + 2) as i32);
        o[1] = range_limit(descale(tmp10 - tmp0, CONST_BITS + PASS1_BITS + 3 + 2) as i32);
    }
}

/// libjpeg's reduced 1x1 DC-only integer IDCT (`jpeg_idct_1x1` in `jidctred.c`).
pub(super) fn idct_1x1(coef: &[i32; 64], q: &[u16; 64], out: &mut [u8]) {
    let dc = (coef[0] as i64 * q[0] as i64 + 4) >> 3;
    out[0] = range_limit(dc as i32);
}

pub(super) fn idct_scaled(dct: usize, coef: &[i32; 64], q: &[u16; 64], out: &mut [u8], stride: usize) {
    match dct {
        8 => idct_islow(coef, q, out, stride),
        4 => idct_4x4(coef, q, out, stride),
        2 => idct_2x2(coef, q, out, stride),
        1 => idct_1x1(coef, q, out),
        _ => unreachable!("DCT size is 1, 2, 4, or 8"),
    }
}
