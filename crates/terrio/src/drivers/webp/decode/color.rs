// SPDX-FileCopyrightText: Copyright (c) The image-webp developers
// SPDX-FileCopyrightText: Copyright 2010 Google Inc. All Rights Reserved.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND BSD-3-Clause
//
// Derived from (translated to Rust and modified):
//   image-webp 0.2.5:
//     src/lossy/yuv.rs
//   libwebp 1.6.0:
//     src/dsp/upsampling_sse2.c
//     src/dsp/yuv_sse2.c

//! Conversion of a decoded frame to RGB(A), with libwebp's "fancy" chroma upsampling.

use std::ops::Range;

use super::sse2::*;
use crate::dataset::fallible::filled_now;

/// Pixels converted at once.
const N: usize = 16;

/// Some lines of a frame's planes: chroma has half the resolution of luma, both ways.
pub(super) struct Planes<'a> {
    pub(super) y: &'a [u8],
    pub(super) u: &'a [u8],
    pub(super) v: &'a [u8],
    /// The samples from a luma line to the next; half as many for chroma.
    pub(super) stride: usize,
    /// The frame's luma line `top` is the `above`th here. Both are even.
    pub(super) top: usize,
    pub(super) above: usize,
}

/// Converts a frame of `width` x `height` pixels to `S` samples each: RGB, then opaque alpha if `S`
/// is 4.
pub(super) struct Converter<const S: usize> {
    width: usize,
    height: usize,
    /// Two lines of each chroma plane at luma's resolution, from one pixel before the frame.
    u: [Vec<u8>; 2],
    v: [Vec<u8>; 2],
}

impl<const S: usize> Converter<S> {
    /// `None` when the allocator refuses the lines.
    pub(super) fn new(width: usize, height: usize) -> Option<Self> {
        let line = || filled_now(2 * width.div_ceil(2).next_multiple_of(N) + 1, 0u8, "a WebP image").ok();
        Some(Self { width, height, u: [line()?, line()?], v: [line()?, line()?] })
    }

    /// Writes the pixels of the frame's `lines` to their place in `out`, which holds the whole frame.
    /// They start at the frame's first line or an odd one, and end after its last or an even one;
    /// `planes` has them, and the chroma lines around them.
    #[inline(always)]
    pub(super) fn write(&mut self, planes: &Planes, lines: Range<usize>, out: &mut [u8], cpu: impl Cpu) {
        let (half, chroma, last) = (planes.stride / 2, self.width.div_ceil(2), self.height.div_ceil(2) - 1);
        let size = self.width * S;
        let mut line = lines.start;
        while line < lines.end {
            // An odd line and the next are between the same two of chroma. The first line, and the
            // last when it is odd, have the nearest one on both sides.
            let near = line / 2;
            let far = if line == 0 { 0 } else { last.min(near + 1) };
            for (plane, to) in [(planes.u, &mut self.u), (planes.v, &mut self.v)] {
                let [near, far] = [near, far].map(|c| &plane[(c + planes.above / 2 - planes.top / 2) * half..][..chroma]);
                upsample(near, far, to);
            }
            let count = if line == 0 { 1 } else { 2.min(lines.end - line) };
            for (k, out) in out[line * size..][..count * size].chunks_exact_mut(size).enumerate() {
                let y = &planes.y[(line + k + planes.above - planes.top) * planes.stride..][..self.width];
                row::<S>(y, &self.u[k][1..], &self.v[k][1..], out, cpu);
            }
            line += count;
        }
    }
}

/// Doubles the lines `near` and `far` of chroma into the two lines between them: each pixel is
/// 9/16, 3/16, 3/16 and 1/16 of the four samples around it. `out` starts one pixel before them.
#[inline(always)]
fn upsample(near: &[u8], far: &[u8], out: &mut [Vec<u8>; 2]) {
    let n = near.len();
    let [out0, out1] = out;
    // The samples beyond the lines' ends are those at them.
    let edge = |a: u8, c: u8| ((3 * u16::from(a) + u16::from(c) + 2) >> 2) as u8;
    (out0[1], out1[1]) = (edge(near[0], far[0]), edge(far[0], near[0]));
    let outs = out0[2..].chunks_mut(2 * N).zip(out1[2..].chunks_mut(2 * N));
    let mut done = 0;
    for (out0, out1) in outs {
        if let (Some(near), Some(far), Ok(out0), Ok(out1)) =
            (near[done..].first_chunk(), far[done..].first_chunk(), out0.try_into(), out1.try_into())
        {
            upsample_block(near, far, out0, out1);
        } else {
            let [near, far] = [near, far].map(|line| std::array::from_fn(|i| line[(done + i).min(n - 1)]));
            let (mut last0, mut last1) = ([0; 2 * N], [0; 2 * N]);
            upsample_block(&near, &far, &mut last0, &mut last1);
            out0.copy_from_slice(&last0[..out0.len()]);
            out1.copy_from_slice(&last1[..out1.len()]);
        }
        done += N;
    }
}

/// The 32 pixels between 17 samples of two lines, on each of the two lines between them.
#[inline(always)]
fn upsample_block(near: &[u8; N + 1], far: &[u8; N + 1], out0: &mut [u8; 2 * N], out1: &mut [u8; 2 * N]) {
    let one = _mm_set1_epi8(1);
    let [a, c] = [near, far].map(|line| load(line.first_chunk().unwrap()));
    let [b, d] = [near, far].map(|line| load(line.last_chunk().unwrap()));
    // Averages of 8 bits round up: the bits below tell when that is one too many.
    let (ad, bc) = (_mm_avg_epu8(a, d), _mm_avg_epu8(b, c));
    let (odd_ad, odd_bc, odd) = (_mm_xor_si128(a, d), _mm_xor_si128(b, c), _mm_xor_si128(ad, bc));
    // (a + b + c + d) / 4.
    let up = _mm_and_si128(_mm_or_si128(_mm_or_si128(odd_ad, odd_bc), odd), one);
    let all = _mm_sub_epi8(_mm_avg_epu8(ad, bc), up);
    // The average of that and of a pair's: 3 of each of the pair and 1 of the others, over 8.
    let diagonal = |pair, odd_pair| {
        let up = _mm_and_si128(_mm_or_si128(_mm_and_si128(odd_pair, odd), _mm_xor_si128(all, pair)), one);
        _mm_sub_epi8(_mm_avg_epu8(all, pair), up)
    };
    let (falling, rising) = (diagonal(ad, odd_ad), diagonal(bc, odd_bc));
    for (out, left, right) in
        [(out0, _mm_avg_epu8(a, rising), _mm_avg_epu8(b, falling)), (out1, _mm_avg_epu8(c, falling), _mm_avg_epu8(d, rising))]
    {
        let [first, last] = out.as_chunks_mut::<N>().0 else { unreachable!() };
        store(first, _mm_unpacklo_epi8(left, right));
        store(last, _mm_unpackhi_epi8(left, right));
    }
}

#[inline(always)]
fn row<const S: usize>(y: &[u8], u: &[u8], v: &[u8], out: &mut [u8], cpu: impl Cpu) {
    let mut done = 0;
    // Four pixels are written as 16 bytes, the next over the last of them when there are 3 samples:
    // whole blocks need two more pixels after them.
    while done + N + 1 < y.len() {
        let rgba = convert(y[done..].first_chunk().unwrap(), u[done..].first_chunk().unwrap(), v[done..].first_chunk().unwrap());
        let to: &mut [u8] = &mut out[done * S..][..12 * S + 16];
        for (k, four) in rgba.into_iter().enumerate() {
            let to = to[4 * S * k..].first_chunk_mut().unwrap();
            if S == 4 { store(to, four) } else { cpu.store_rgb(to, four) }
        }
        done += N;
    }
    while done < y.len() {
        let mut last = [0u8; N];
        let left = (y.len() - done).min(N);
        last[..left].copy_from_slice(&y[done..][..left]);
        let rgba = convert(&last, u[done..].first_chunk().unwrap(), v[done..].first_chunk().unwrap());
        let mut pixels = [0u8; 4 * N];
        pixels.as_chunks_mut().0.iter_mut().zip(rgba).for_each(|(to, four)| store(to, four));
        for (to, p) in out[done * S..].as_chunks_mut::<S>().0.iter_mut().zip(pixels.as_chunks::<4>().0) {
            to.copy_from_slice(&p[..S]);
        }
        done += N;
    }
}

/// The pixels as RGBA, opaque, four at a time.
#[inline(always)]
fn convert(y: &[u8; N], u: &[u8; N], v: &[u8; N]) -> [__m128i; 4] {
    let zero = _mm_setzero_si128();
    let word = |v: i32| _mm_set1_epi16(v as i16);
    let (y, u, v) = (load(y), load(u), load(v));
    // The low, then the high half of the pixels, a sample's 8 bits moved up.
    let half = |y, u, v| {
        // The high half of the product: sample * k >> 8.
        let part = |s, k| _mm_mulhi_epu16(s, word(k));
        let luma = part(y, 19077);
        let red = _mm_add_epi16(_mm_sub_epi16(luma, word(14234)), part(v, 26149));
        let green = _mm_sub_epi16(_mm_add_epi16(luma, word(8708)), _mm_add_epi16(part(u, 6419), part(v, 13320)));
        // Up to 51,923, unsigned.
        let blue = _mm_subs_epu16(_mm_add_epi16(luma, part(u, 33050)), word(17685));
        [_mm_srai_epi16::<6>(red), _mm_srai_epi16::<6>(green), _mm_srli_epi16::<6>(blue)]
    };
    let low = half(_mm_unpacklo_epi8(zero, y), _mm_unpacklo_epi8(zero, u), _mm_unpacklo_epi8(zero, v));
    let high = half(_mm_unpackhi_epi8(zero, y), _mm_unpackhi_epi8(zero, u), _mm_unpackhi_epi8(zero, v));
    let [r, g, b]: [__m128i; 3] = std::array::from_fn(|i| _mm_packus_epi16(low[i], high[i]));
    let opaque = _mm_set1_epi8(-1);
    let (rg0, ba0) = (_mm_unpacklo_epi8(r, g), _mm_unpacklo_epi8(b, opaque));
    let (rg1, ba1) = (_mm_unpackhi_epi8(r, g), _mm_unpackhi_epi8(b, opaque));
    [_mm_unpacklo_epi16(rg0, ba0), _mm_unpackhi_epi16(rg0, ba0), _mm_unpacklo_epi16(rg1, ba1), _mm_unpackhi_epi16(rg1, ba1)]
}
