// SPDX-FileCopyrightText: Copyright (c) The image-webp developers
// SPDX-FileCopyrightText: Copyright 2010 Google Inc. All Rights Reserved.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND BSD-3-Clause
//
// Derived from (translated to Rust and modified):
//   image-webp 0.2.5:
//     src/lossy/prediction.rs
//     src/lossy/transform.rs
//   libwebp 1.6.0:
//     src/dsp/dec_sse2.c

//! Intra prediction and residuals (sections 12 and 14 of RFC 6386), in a block of [`STRIDE`]
//! samples a row which holds the pixels above and left of the one predicted.

use super::sse2::*;

pub(super) const STRIDE: usize = 32;

/// The modes of a 16x16 or 8x8 block, numbered as the 4x4 modes that stand for them.
pub(super) const DC: u8 = 0;
pub(super) const TRUE_MOTION: u8 = 1;
pub(super) const VERTICAL: u8 = 2;
pub(super) const HORIZONTAL: u8 = 3;

/// Predicts `S` x `S` samples from `at` on.
pub(super) fn block<const S: usize>(b: &mut [u8], at: usize, mode: u8, above: bool, left: bool) {
    let top: [u8; S] = *b[at - STRIDE..].first_chunk().unwrap();
    match mode {
        VERTICAL => (0..S).for_each(|y| b[at + y * STRIDE..][..S].copy_from_slice(&top)),
        HORIZONTAL => {
            for y in 0..S {
                let row = &mut b[at + y * STRIDE - 1..][..S + 1];
                let v = row[0];
                row[1..].fill(v);
            }
        }
        TRUE_MOTION => true_motion::<S>(b, at),
        _ => {
            let mut sum = 0;
            if above {
                sum += top.iter().map(|&v| u32::from(v)).sum::<u32>();
            }
            if left {
                sum += (0..S).map(|y| u32::from(b[at + y * STRIDE - 1])).sum::<u32>();
            }
            let n = S as u32 * (u32::from(above) + u32::from(left));
            let v = (sum + n / 2).checked_div(n).unwrap_or(128) as u8;
            (0..S).for_each(|y| b[at + y * STRIDE..][..S].fill(v));
        }
    }
}

/// The pixel above plus the one on the left, less the one above that.
#[inline(always)]
fn true_motion<const S: usize>(b: &mut [u8], at: usize) {
    let corner = i16::from(b[at - STRIDE - 1]);
    let top: [i16; S] = b[at - STRIDE..].first_chunk::<S>().unwrap().map(|v| i16::from(v) - corner);
    for y in 0..S {
        let left = i16::from(b[at + y * STRIDE - 1]);
        let row: &mut [u8; S] = b[at + y * STRIDE..].first_chunk_mut().unwrap();
        *row = top.map(|v| (v + left).clamp(0, 255) as u8);
    }
}

/// Predicts the 4x4 samples from `at` on.
#[inline(always)]
pub(super) fn subblock(b: &mut [u8], at: usize, mode: u8) {
    let a: [u8; 8] = *b[at - STRIDE..].first_chunk().unwrap();
    let p = b[at - STRIDE - 1];
    let l: [u8; 4] = std::array::from_fn(|y| b[at + y * STRIDE - 1]);
    let two = |x: u8, y: u8| ((u16::from(x) + u16::from(y) + 1) >> 1) as u8;
    let three = |x: u8, y: u8, z: u8| ((u16::from(x) + 2 * u16::from(y) + u16::from(z) + 2) >> 2) as u8;
    // The pixels around the corner, from the bottom left to the top right.
    let e = [l[3], l[2], l[1], l[0], p, a[0], a[1], a[2], a[3]];
    let e2 = |i: usize| two(e[i], e[i + 1]);
    let e3 = |i: usize| three(e[i], e[i + 1], e[i + 2]);
    let a2 = |i: usize| two(a[i], a[i + 1]);
    let a3 = |i: usize| three(a[i], a[i + 1], a[i + 2]);
    let rows: [[u8; 4]; 4] = match mode {
        DC => {
            let sum: u16 = a[..4].iter().chain(&l).map(|&v| u16::from(v)).sum();
            [[((sum + 4) >> 3) as u8; 4]; 4]
        }
        TRUE_MOTION => return true_motion::<4>(b, at),
        VERTICAL => [[three(p, a[0], a[1]), a3(0), a3(1), a3(2)]; 4],
        HORIZONTAL => [[three(p, l[0], l[1]); 4], [e3(1); 4], [e3(0); 4], [three(l[2], l[3], l[3]); 4]],
        // Down and to the left.
        6 => {
            let d = [a3(0), a3(1), a3(2), a3(3), a3(4), a3(5), three(a[6], a[7], a[7])];
            std::array::from_fn(|y| [d[y], d[y + 1], d[y + 2], d[y + 3]])
        }
        // Down and to the right.
        4 => {
            let d: [u8; 7] = std::array::from_fn(e3);
            std::array::from_fn(|y| [d[3 - y], d[4 - y], d[5 - y], d[6 - y]])
        }
        // Vertical to the right.
        5 => {
            let (r0, r1) = ([e2(4), e2(5), e2(6), e2(7)], [e3(3), e3(4), e3(5), e3(6)]);
            [r0, r1, [e3(2), r0[0], r0[1], r0[2]], [e3(1), r1[0], r1[1], r1[2]]]
        }
        // Vertical to the left.
        7 => [[a2(0), a2(1), a2(2), a2(3)], [a3(0), a3(1), a3(2), a3(3)], [a2(1), a2(2), a2(3), a3(4)], [a3(1), a3(2), a3(3), a3(5)]],
        // Horizontal, downwards.
        8 => [[e2(3), e3(3), e3(4), e3(5)], [e2(2), e3(2), e2(3), e3(3)], [e2(1), e3(1), e2(2), e3(2)], [e2(0), e3(0), e2(1), e3(1)]],
        // Horizontal, upwards.
        _ => {
            let (x, y) = (two(l[2], l[3]), three(l[2], l[3], l[3]));
            let (u, v) = (two(l[1], l[2]), three(l[1], l[2], l[3]));
            [[two(l[0], l[1]), three(l[0], l[1], l[2]), u, v], [u, v, x, y], [x, y, l[3], l[3]], [l[3]; 4]]
        }
    };
    let to = &mut b[at..][..3 * STRIDE + 4];
    for (y, row) in rows.iter().enumerate() {
        to[y * STRIDE..][..4].copy_from_slice(row);
    }
}

/// The largest coefficient, in magnitude, whose block [`add`] transforms in 16 bits: each of the
/// two passes multiplies the largest value by at most 2 + 1.3066 + 0.5412.
const NARROW_MAX: i16 = 2048;

/// Adds a block's residual, the inverse transform of `c`, to the 4x4 samples from `at` on.
#[inline(always)]
pub(super) fn add(b: &mut [u8], at: usize, c: &[i16; 16]) {
    let word = |v: i32| _mm_set1_epi16(v as i16);
    let rows: [__m128i; 4] = std::array::from_fn(|y| load4(c[4 * y..].first_chunk().unwrap()));
    // From -NARROW_MAX to NARROW_MAX, moved up to start at 0.
    let max = i32::from(NARROW_MAX);
    let over = |v| _mm_subs_epu16(_mm_add_epi16(v, word(max)), word(2 * max));
    let over = [_mm_unpacklo_epi64(rows[0], rows[1]), _mm_unpacklo_epi64(rows[2], rows[3])].map(over);
    if _mm_movemask_epi8(_mm_cmpeq_epi16(_mm_or_si128(over[0], over[1]), word(0))) != 0xffff {
        return add_wide(b, at, c);
    }
    // x (1 + 20091 / 65536) and x 35468 / 65536, whose factor is above 16 bits by one x.
    let cos = |x| _mm_add_epi16(x, _mm_mulhi_epi16(x, word(20091)));
    let sin = |x| _mm_add_epi16(x, _mm_mulhi_epi16(x, word(35468 - 65536)));
    // Transforms the columns and makes rows of them.
    let pass = |[r0, r1, r2, r3]: [__m128i; 4]| -> [__m128i; 4] {
        let (sum, difference) = (_mm_add_epi16(r0, r2), _mm_sub_epi16(r0, r2));
        let odd = _mm_sub_epi16(sin(r1), cos(r3));
        let even = _mm_add_epi16(cos(r1), sin(r3));
        let first = _mm_unpacklo_epi16(_mm_add_epi16(sum, even), _mm_add_epi16(difference, odd));
        let last = _mm_unpacklo_epi16(_mm_sub_epi16(difference, odd), _mm_sub_epi16(sum, even));
        let (a, b) = (_mm_unpacklo_epi32(first, last), _mm_unpackhi_epi32(first, last));
        [a, _mm_unpackhi_epi64(a, a), b, _mm_unpackhi_epi64(b, b)]
    };
    let [first, rest @ ..] = pass(rows);
    let rows = pass([_mm_add_epi16(first, word(4)), rest[0], rest[1], rest[2]]);
    add_rows(b, at, rows.map(_mm_srai_epi16::<3>));
}

/// Adds the first four 16-bit numbers of each row to the 4x4 samples from `at` on.
#[inline(always)]
fn add_rows(b: &mut [u8], at: usize, rows: [__m128i; 4]) {
    let to = &mut b[at..][..3 * STRIDE + 4];
    for (y, row) in rows.into_iter().enumerate() {
        let to: &mut [u8; 4] = to[y * STRIDE..].first_chunk_mut().unwrap();
        let v = _mm_unpacklo_epi8(_mm_cvtsi32_si128(i32::from_le_bytes(*to)), _mm_setzero_si128());
        let v = _mm_add_epi16(v, row);
        *to = _mm_cvtsi128_si32(_mm_packus_epi16(v, v)).to_le_bytes();
    }
}

/// [`add`] for a block of only a first coefficient.
#[inline(always)]
pub(super) fn add_flat(b: &mut [u8], at: usize, c: i16) {
    add_rows(b, at, [_mm_set1_epi16(((i32::from(c) + 4) >> 3) as i16); 4]);
}

/// [`add`] whatever the coefficients.
#[cold]
#[inline(never)]
fn add_wide(b: &mut [u8], at: usize, c: &[i16; 16]) {
    let mut t = c.map(i64::from);
    let (cos, sin) = (|x: i64| x + ((x * 20091) >> 16), |x: i64| (x * 35468) >> 16);
    // Down the columns, then along the rows.
    for (next, step) in [(1, 4), (4, 1)] {
        for i in (0..4).map(|i| i * next) {
            let [x0, x1, x2, x3] = [t[i], t[i + step], t[i + 2 * step], t[i + 3 * step]];
            let (sum, difference) = (x0 + x2, x0 - x2);
            let (odd, even) = (sin(x1) - cos(x3), cos(x1) + sin(x3));
            t[i] = sum + even;
            t[i + step] = difference + odd;
            t[i + 2 * step] = difference - odd;
            t[i + 3 * step] = sum - even;
        }
    }
    for y in 0..4 {
        for x in 0..4 {
            let p = &mut b[at + y * STRIDE + x];
            *p = (i64::from(*p) + ((t[4 * y + x] + 4) >> 3)).clamp(0, 255) as u8;
        }
    }
}

/// The first coefficients of the 16 luma blocks, from those of their own transform.
pub(super) fn walsh(c: &[i32; 16]) -> [i32; 16] {
    let mut t = *c;
    for (next, step, round) in [(1, 4, 0), (4, 1, 3)] {
        for i in (0..4).map(|i| i * next) {
            let (a, d) = (t[i] + t[i + 3 * step], t[i] - t[i + 3 * step]);
            let (b, c) = (t[i + step] + t[i + 2 * step], t[i + step] - t[i + 2 * step]);
            for (k, v) in [a + b, c + d, a - b, d - c].into_iter().enumerate() {
                t[i + k * step] = (v + round) >> round;
            }
        }
    }
    t
}
