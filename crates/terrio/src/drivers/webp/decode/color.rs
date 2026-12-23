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

use super::sse2::*;

/// Pixels converted at once.
const N: usize = 16;

/// The planes of a frame: chroma has half the resolution of luma, both ways.
pub(super) struct Planes<'a> {
    pub(super) y: &'a [u8],
    pub(super) u: &'a [u8],
    pub(super) v: &'a [u8],
    /// The samples from a luma row to the next; half as many for chroma.
    pub(super) stride: usize,
}

/// Writes the frame's first `width` x `height` pixels as `S` samples each: RGB, then opaque alpha
/// if `S` is 4.
pub(super) fn to_rgb<const S: usize>(planes: &Planes, width: usize, height: usize, out: &mut [u8]) {
    let (half, chroma, last) = (planes.stride / 2, width.div_ceil(2), height.div_ceil(2) - 1);
    // One more pixel than the row at its start, and up to a block of them at its end.
    let size = (width + 1).next_multiple_of(N) + 2 * N;
    let (mut u, mut v) = (vec![0u8; size], vec![0u8; size]);
    for (r, out) in out.chunks_exact_mut(width * S).take(height).enumerate() {
        let near = r / 2;
        let far = if r % 2 == 0 { near.saturating_sub(1) } else { last.min(near + 1) };
        for (plane, row) in [(planes.u, &mut u), (planes.v, &mut v)] {
            upsample(&plane[near * half..][..chroma], &plane[far * half..][..chroma], row);
        }
        row::<S>(&planes.y[r * planes.stride..][..width], &u[1..], &v[1..], out);
    }
}

/// Doubles a row of chroma from the row `near` it and the next nearest, `far`, each pixel 9/16,
/// 3/16, 3/16 and 1/16 of the four samples around it. `out` starts one pixel before the row.
fn upsample(near: &[u8], far: &[u8], out: &mut [u8]) {
    let n = near.len();
    // The samples beyond the row's ends are those at them.
    let edge = |a: u8, c: u8| ((3 * u16::from(a) + u16::from(c) + 2) >> 2) as u8;
    out[1] = edge(near[0], far[0]);
    out[2 * n] = edge(near[n - 1], far[n - 1]);
    let pairs = near.windows(9).zip(far.windows(9)).step_by(8).zip(out[2..].as_chunks_mut::<16>().0);
    let mut done = 0;
    for ((near, far), out) in pairs {
        let [a, c] = [near, far].map(|s| load_wide(s.first_chunk().unwrap()));
        let [b, d] = [near, far].map(|s| load_wide(s.last_chunk().unwrap()));
        let (sides, ends) = (_mm_add_epi16(b, c), _mm_add_epi16(a, d));
        let sum = _mm_add_epi16(_mm_add_epi16(sides, ends), _mm_set1_epi16(8));
        // 9 of the nearest, 3 of each beside it and 1 of the last: one of each, 8 and 2 more.
        let of = |nearest, sides| {
            let more = _mm_add_epi16(_mm_slli_epi16::<3>(nearest), _mm_add_epi16(sides, sides));
            _mm_srli_epi16::<4>(_mm_add_epi16(sum, more))
        };
        store(out, _mm_or_si128(of(a, sides), _mm_slli_epi16::<8>(of(b, ends))));
        done += 8;
    }
    for i in done..n - 1 {
        let of = |a: u8, b: u8, c: u8, d: u8| {
            let [a, b, c, d] = [a, b, c, d].map(u16::from);
            ((9 * a + 3 * (b + c) + d + 8) >> 4) as u8
        };
        out[2 + 2 * i] = of(near[i], near[i + 1], far[i], far[i + 1]);
        out[3 + 2 * i] = of(near[i + 1], near[i], far[i + 1], far[i]);
    }
}

fn row<const S: usize>(y: &[u8], u: &[u8], v: &[u8], out: &mut [u8]) {
    let mut done = 0;
    // Each pixel is written as 4 bytes, the next over the last of them when there are 3 samples:
    // whole blocks need one more pixel after them.
    while done + N < y.len() {
        let rgb = convert(y[done..].first_chunk().unwrap(), u[done..].first_chunk().unwrap(), v[done..].first_chunk().unwrap());
        let to = &mut out[done * S..];
        if S == 4 {
            to[..4 * N].copy_from_slice(rgb.as_flattened());
        } else {
            let to: &mut [u8; 3 * N + 1] = to.first_chunk_mut().unwrap();
            for (k, p) in rgb.iter().enumerate() {
                to[3 * k..][..4].copy_from_slice(p);
            }
        }
        done += N;
    }
    let mut last = [0u8; N];
    let left = y.len() - done;
    last[..left].copy_from_slice(&y[done..]);
    let rgb = convert(&last, u[done..].first_chunk().unwrap(), v[done..].first_chunk().unwrap());
    for (to, p) in out[done * S..].as_chunks_mut::<S>().0.iter_mut().zip(&rgb) {
        to.copy_from_slice(&p[..S]);
    }
}

/// The pixels as RGBA, opaque.
#[inline(always)]
fn convert(y: &[u8; N], u: &[u8; N], v: &[u8; N]) -> [[u8; 4]; N] {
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
    let mut out = [[0u8; 4]; N];
    let quarters = out.as_flattened_mut().as_chunks_mut::<16>().0;
    let (rg, ba) = (_mm_unpacklo_epi8(r, g), _mm_unpacklo_epi8(b, opaque));
    store(&mut quarters[0], _mm_unpacklo_epi16(rg, ba));
    store(&mut quarters[1], _mm_unpackhi_epi16(rg, ba));
    let (rg, ba) = (_mm_unpackhi_epi8(r, g), _mm_unpackhi_epi8(b, opaque));
    store(&mut quarters[2], _mm_unpacklo_epi16(rg, ba));
    store(&mut quarters[3], _mm_unpackhi_epi16(rg, ba));
    out
}
