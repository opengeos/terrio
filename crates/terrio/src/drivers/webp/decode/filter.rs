// SPDX-FileCopyrightText: Copyright (c) The image-webp developers
// SPDX-FileCopyrightText: Copyright 2010 Google Inc. All Rights Reserved.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND BSD-3-Clause
//
// Derived from (translated to Rust and modified):
//   image-webp 0.2.5:
//     src/lossy/loop_filter.rs
//   libwebp 1.6.0:
//     src/dsp/dec_sse2.c

//! VP8's loop filters (section 15 of RFC 6386), 16 pixels along an edge at a time.

use super::sse2::*;

/// The thresholds of an edge.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub(super) edge: u8,
    pub(super) interior: u8,
    pub(super) high_variance: u8,
}

/// Where an edge of 16 pixels lies: one of the luma plane, or one of 8 in each chroma plane.
pub(super) trait Pixels {
    /// The `N` lines around a horizontal edge, `N / 2` on each side.
    fn rows<const N: usize>(&self, at: usize, stride: usize) -> [__m128i; N];
    fn set_rows<const N: usize>(&mut self, at: usize, stride: usize, lines: &[__m128i; N]);
    /// The 8 pixels around a vertical edge in each of the 16 rows that cross it, two rows a line.
    fn across(&self, at: usize, stride: usize) -> [__m128i; 8];
    fn set_across(&mut self, at: usize, stride: usize, lines: &[__m128i; 8]);
}

pub(super) struct Luma<'a>(pub(super) &'a mut [u8]);

pub(super) struct Chroma<'a>(pub(super) &'a mut [u8], pub(super) &'a mut [u8]);

/// Two rows of 8 pixels from `at` on, as a line.
#[inline(always)]
fn pair(from: &[u8], at: usize, stride: usize) -> __m128i {
    load2(from[at..].first_chunk().unwrap(), from[at + stride..].first_chunk().unwrap())
}

#[inline(always)]
fn set_pair(to: &mut [u8], at: usize, stride: usize, line: __m128i) {
    let [a, b] = halves(line);
    to[at..][..8].copy_from_slice(&a);
    to[at + stride..][..8].copy_from_slice(&b);
}

impl Pixels for Luma<'_> {
    #[inline(always)]
    fn rows<const N: usize>(&self, at: usize, stride: usize) -> [__m128i; N] {
        let from = &self.0[at - N / 2 * stride..][..(N - 1) * stride + 16];
        std::array::from_fn(|i| load(from[i * stride..].first_chunk().unwrap()))
    }

    #[inline(always)]
    fn set_rows<const N: usize>(&mut self, at: usize, stride: usize, lines: &[__m128i; N]) {
        let to = &mut self.0[at - N / 2 * stride..][..(N - 1) * stride + 16];
        for (i, &line) in lines.iter().enumerate() {
            store(to[i * stride..].first_chunk_mut().unwrap(), line);
        }
    }

    #[inline(always)]
    fn across(&self, at: usize, stride: usize) -> [__m128i; 8] {
        let from = &self.0[at - 4..][..15 * stride + 8];
        std::array::from_fn(|i| pair(from, 2 * i * stride, stride))
    }

    #[inline(always)]
    fn set_across(&mut self, at: usize, stride: usize, lines: &[__m128i; 8]) {
        let to = &mut self.0[at - 4..][..15 * stride + 8];
        for (i, &line) in lines.iter().enumerate() {
            set_pair(to, 2 * i * stride, stride, line);
        }
    }
}

impl Pixels for Chroma<'_> {
    #[inline(always)]
    fn rows<const N: usize>(&self, at: usize, stride: usize) -> [__m128i; N] {
        let [u, v] = [&*self.0, &*self.1].map(|p| &p[at - N / 2 * stride..][..(N - 1) * stride + 8]);
        std::array::from_fn(|i| load2(u[i * stride..].first_chunk().unwrap(), v[i * stride..].first_chunk().unwrap()))
    }

    #[inline(always)]
    fn set_rows<const N: usize>(&mut self, at: usize, stride: usize, lines: &[__m128i; N]) {
        let [u, v] = [&mut *self.0, &mut *self.1].map(|p| &mut p[at - N / 2 * stride..][..(N - 1) * stride + 8]);
        for (i, &line) in lines.iter().enumerate() {
            let [a, b] = halves(line);
            u[i * stride..][..8].copy_from_slice(&a);
            v[i * stride..][..8].copy_from_slice(&b);
        }
    }

    #[inline(always)]
    fn across(&self, at: usize, stride: usize) -> [__m128i; 8] {
        let planes = [&*self.0, &*self.1].map(|p| &p[at - 4..][..7 * stride + 8]);
        std::array::from_fn(|i| pair(planes[i / 4], i % 4 * 2 * stride, stride))
    }

    #[inline(always)]
    fn set_across(&mut self, at: usize, stride: usize, lines: &[__m128i; 8]) {
        let planes = [&mut *self.0, &mut *self.1].map(|p| &mut p[at - 4..][..7 * stride + 8]);
        for (i, &line) in lines.iter().enumerate() {
            set_pair(planes[i / 4], i % 4 * 2 * stride, stride, line);
        }
    }
}

/// Rotates the 7 bits of each pixel's position (3 of its line, 4 of its place there) by one:
/// 4 times turn [`Pixels::across`] into the 8 columns of 16 pixels, and 3 more turn them back.
#[inline(always)]
fn rotate<const TIMES: usize>(mut l: [__m128i; 8]) -> [__m128i; 8] {
    for _ in 0..TIMES {
        l = std::array::from_fn(|i| {
            let (a, b) = (l[i / 2], l[i / 2 + 4]);
            if i % 2 == 0 { _mm_unpacklo_epi8(a, b) } else { _mm_unpackhi_epi8(a, b) }
        });
    }
    l
}

#[inline(always)]
fn splat(v: u8) -> __m128i {
    _mm_set1_epi8(v as i8)
}

/// Between a pixel and the signed number the filters compute with.
#[inline(always)]
fn flip(v: __m128i) -> __m128i {
    _mm_xor_si128(v, splat(0x80))
}

#[inline(always)]
fn difference(a: __m128i, b: __m128i) -> __m128i {
    _mm_or_si128(_mm_subs_epu8(a, b), _mm_subs_epu8(b, a))
}

/// All ones in the lanes where the unsigned `v` is at most `limit`.
#[inline(always)]
fn within(v: __m128i, limit: u8) -> __m128i {
    _mm_cmpeq_epi8(_mm_subs_epu8(v, splat(limit)), _mm_setzero_si128())
}

/// All ones in the lanes where 2|p0 - q0| + |p1 - q1| / 2 is within the edge's limit.
#[inline(always)]
fn smooth([p1, p0, q0, q1]: [__m128i; 4], limit: u8) -> __m128i {
    let near = difference(p0, q0);
    // The lowest bit of each lane would move into the next.
    let far = _mm_srli_epi16::<1>(_mm_and_si128(difference(p1, q1), splat(0xfe)));
    within(_mm_adds_epu8(_mm_adds_epu8(near, near), far), limit)
}

/// The base adjustment: clamp(clamp(p1 - q1) + 3 (q0 - p0)), without the first term where `outer`
/// is 0.
#[inline(always)]
fn adjustment([p1, p0, q0, q1]: [__m128i; 4], outer: __m128i) -> __m128i {
    let step = _mm_subs_epi8(q0, p0);
    let taps = _mm_and_si128(_mm_subs_epi8(p1, q1), outer);
    _mm_adds_epi8(_mm_adds_epi8(_mm_adds_epi8(taps, step), step), step)
}

/// `v >> 3` of signed lanes.
#[inline(always)]
fn eighth(v: __m128i) -> __m128i {
    _mm_sub_epi8(_mm_and_si128(_mm_srli_epi16::<3>(flip(v)), splat(0x1f)), splat(0x10))
}

/// Moves the two pixels next to the edge by about an eighth of `a`; how far the second moved.
#[inline(always)]
fn adjust(p0: &mut __m128i, q0: &mut __m128i, a: __m128i) -> __m128i {
    let down = eighth(_mm_adds_epi8(a, splat(4)));
    *p0 = _mm_adds_epi8(*p0, eighth(_mm_adds_epi8(a, splat(3))));
    *q0 = _mm_subs_epi8(*q0, down);
    down
}

/// The simple filter of the 2 pixels on each side of an edge; false when no lane needs it.
#[inline(always)]
fn simple(l: &mut [__m128i; 4], limit: u8) -> bool {
    let mask = smooth(*l, limit);
    if _mm_movemask_epi8(mask) == 0 {
        return false;
    }
    let [p1, mut p0, mut q0, q1] = l.map(flip);
    let a = adjustment([p1, p0, q0, q1], splat(0xff));
    adjust(&mut p0, &mut q0, _mm_and_si128(a, mask));
    (l[1], l[2]) = (flip(p0), flip(q0));
    true
}

/// The normal filter of the 4 pixels on each side of an edge, of a macroblock or of the subblocks
/// inside one; false when no lane needs it.
#[inline(always)]
fn normal<const MACROBLOCK: bool>(l: &mut [__m128i; 8], limits: Limits) -> bool {
    let steps = |a: usize, b: usize| difference(l[a], l[b]);
    let inner = _mm_max_epu8(steps(2, 3), steps(5, 4));
    let outer = _mm_max_epu8(_mm_max_epu8(steps(0, 1), steps(1, 2)), _mm_max_epu8(steps(7, 6), steps(6, 5)));
    let middle = [l[2], l[3], l[4], l[5]];
    let mask = _mm_and_si128(within(_mm_max_epu8(inner, outer), limits.interior), smooth(middle, limits.edge));
    if _mm_movemask_epi8(mask) == 0 {
        return false;
    }
    let even = within(inner, limits.high_variance);
    let [mut p1, mut p0, mut q0, mut q1] = middle.map(flip);
    if MACROBLOCK {
        let a = _mm_and_si128(adjustment([p1, p0, q0, q1], splat(0xff)), mask);
        adjust(&mut p0, &mut q0, _mm_andnot_si128(even, a));
        // 27, 18 and 9 times the adjustment, over 128, from 9 times it: a lane's 8 bits moved up,
        // times 9 << 8, over 1 << 16.
        let a = _mm_and_si128(a, even);
        let nine = [_mm_unpacklo_epi8(splat(0), a), _mm_unpackhi_epi8(splat(0), a)].map(|a| _mm_mulhi_epi16(a, _mm_set1_epi16(9 << 8)));
        let mut sum = [_mm_set1_epi16(63); 2];
        let [mut p2, mut q2] = [l[1], l[6]].map(flip);
        for (p, q) in [(&mut p2, &mut q2), (&mut p1, &mut q1), (&mut p0, &mut q0)] {
            sum = [_mm_add_epi16(sum[0], nine[0]), _mm_add_epi16(sum[1], nine[1])];
            let a = _mm_packs_epi16(_mm_srai_epi16::<7>(sum[0]), _mm_srai_epi16::<7>(sum[1]));
            *p = _mm_adds_epi8(*p, a);
            *q = _mm_subs_epi8(*q, a);
        }
        (l[1], l[6]) = (flip(p2), flip(q2));
    } else {
        let outer = _mm_andnot_si128(even, splat(0xff));
        let a = _mm_and_si128(adjustment([p1, p0, q0, q1], outer), mask);
        let a = adjust(&mut p0, &mut q0, a);
        // (a + 1) >> 1, from the rounded average of a + 128 and 128.
        let a = _mm_and_si128(flip(_mm_avg_epu8(flip(a), splat(0x80))), even);
        p1 = _mm_adds_epi8(p1, a);
        q1 = _mm_subs_epi8(q1, a);
    }
    (l[2], l[3], l[4], l[5]) = (flip(p1), flip(p0), flip(q0), flip(q1));
    true
}

/// Filters the 16 pixels from `at` on, the first below a horizontal edge.
pub(super) fn below<const MACROBLOCK: bool>(plane: &mut impl Pixels, at: usize, stride: usize, limits: Limits) {
    let mut l = plane.rows::<8>(at, stride);
    if normal::<MACROBLOCK>(&mut l, limits) {
        let [_, inner @ .., _] = l;
        plane.set_rows::<6>(at, stride, &inner);
    }
}

/// Filters 16 rows from `at` on, the first pixel right of a vertical edge.
pub(super) fn beside<const MACROBLOCK: bool>(plane: &mut impl Pixels, at: usize, stride: usize, limits: Limits) {
    let mut l = rotate::<4>(plane.across(at, stride));
    if normal::<MACROBLOCK>(&mut l, limits) {
        plane.set_across(at, stride, &rotate::<3>(l));
    }
}

/// [`below`], with the simple filter.
pub(super) fn below_simple(plane: &mut Luma, at: usize, stride: usize, limit: u8) {
    let mut l = plane.rows::<4>(at, stride);
    if simple(&mut l, limit) {
        plane.set_rows::<4>(at, stride, &l);
    }
}

/// [`beside`], with the simple filter.
pub(super) fn beside_simple(plane: &mut Luma, at: usize, stride: usize, limit: u8) {
    let mut l = rotate::<4>(plane.across(at, stride));
    let mut middle = [l[2], l[3], l[4], l[5]];
    if simple(&mut middle, limit) {
        l[2..6].copy_from_slice(&middle);
        plane.set_across(at, stride, &rotate::<3>(l));
    }
}
