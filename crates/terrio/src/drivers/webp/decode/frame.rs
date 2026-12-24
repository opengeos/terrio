// SPDX-FileCopyrightText: Copyright (c) The image-webp developers
// SPDX-FileCopyrightText: Copyright 2010 Google Inc. All Rights Reserved.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND BSD-3-Clause
//
// Derived from (translated to Rust and modified):
//   image-webp 0.2.5:
//     src/lossy/mod.rs
//   libwebp 1.6.0:
//     src/dec/frame_dec.c
//     src/dec/tree_dec.c
//     src/dec/vp8_dec.c

//! A decoder of VP8 key frames (RFC 6386), the lossy images of WebP, for the speed of the tiles of
//! a raster: it gives the same pixels as `image-webp`, which GDAL's libwebp also gives, and
//! refuses what it does not decode, which is left to `image-webp`.

use webp_rust::decoder::quant::{AC_TABLE, DC_TABLE};
use webp_rust::decoder::tree::{BMODES_PROBA, COEFFS_PROBA0, COEFFS_UPDATE_PROBA};

use super::bits::{Bits, decide};
use super::color::{Converter, Planes};
use super::filter::{self, Chroma, Limits, Luma};
use super::predict::{self, DC, HORIZONTAL, STRIDE, TRUE_MOTION, VERTICAL};
use super::sse2::{Avx2, Baseline, Cpu};
use crate::dataset::fallible::{filled_now, reserve};

/// Probabilities of the coefficient tokens, by plane, band and context.
type CoefficientProbs = [[[[u8; 11]; 3]; 8]; 4];
/// The same of a plane, by the coefficient's place rather than its band (one more after the last),
/// each padded to a power of two.
type PlaceProbs = [[[u8; 16]; 4]; 17];

static DEFAULT_PROBS: CoefficientProbs = COEFFS_PROBA0;
static UPDATE_PROBS: CoefficientProbs = COEFFS_UPDATE_PROBA;
/// Probabilities of a subblock's mode, by the modes above and to the left of it, numbered as
/// libwebp numbers them (RFC 6386 has "down and to the left" before the two it follows there).
static MODE_PROBS: [[[u8; 9]; 10]; 10] = BMODES_PROBA;

/// A luma mode of 16 modes, one a subblock.
const SUBBLOCKS: u8 = 4;

/// The band of each coefficient's probabilities, and one after the last.
const BANDS: [u8; 17] = [0, 1, 2, 3, 6, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7, 0];
const ZIGZAG: [u8; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];

/// Where the luma block starts in its [`predict`] buffer, and the two chroma blocks in theirs.
const Y: usize = STRIDE + 8;
const U: usize = STRIDE + 8;
const V: usize = STRIDE + 24;

/// The quantizer steps of a segment, of the first coefficient and of the others.
#[derive(Clone, Copy, Default)]
struct Steps {
    y: [i32; 2],
    y2: [i32; 2],
    uv: [i32; 2],
}

/// A segment's update of the frame's quantizer index and filter level.
#[derive(Clone, Copy, Default)]
struct Segment {
    quantizer: i32,
    filter: i32,
}

struct Header<'a> {
    width: usize,
    height: usize,
    first: Bits<'a>,
    partitions: Vec<Bits<'a>>,
    /// The probabilities of the tree of a macroblock's segment, when each one tells its own.
    segment_tree: Option<[u8; 3]>,
    steps: [Steps; 4],
    simple_filter: bool,
    /// The thresholds of the edges of a macroblock and inside it, by segment, then whether its
    /// luma is predicted by subblocks.
    limits: [[Option<[Limits; 2]>; 2]; 4],
    probs: Box<[PlaceProbs; 4]>,
    /// The probability that a macroblock has coefficients, when each one tells it.
    skip: Option<u8>,
}

/// Reads the frame's header (section 9 and 19.2), None if it is not one of a key frame to decode.
fn header(data: &[u8]) -> Option<Header<'_>> {
    let (tag, rest) = data.split_first_chunk::<10>()?;
    let bits = u32::from_le_bytes([tag[0], tag[1], tag[2], 0]);
    if bits & 1 != 0 || (bits >> 1) & 7 > 3 || (bits >> 4) & 1 == 0 || tag[3..6] != [0x9d, 0x01, 0x2a] {
        return None;
    }
    let size = |i: usize| usize::from(u16::from_le_bytes([tag[i], tag[i + 1]]) & 0x3fff);
    let (width, height) = (size(6), size(8));
    let (first, mut rest) = rest.split_at_checked((bits >> 5) as usize)?;
    if width == 0 || height == 0 {
        return None;
    }
    let mut b = Bits::new(first)?;
    // The colour space must be 0; whether the samples need clamping changes nothing.
    if b.flag() {
        return None;
    }
    b.flag();

    let segmented = b.flag();
    let (mut segments, mut absolute, mut segment_tree) = ([Segment::default(); 4], true, None);
    if segmented {
        let update_map = b.flag();
        if b.flag() {
            absolute = b.flag();
            segments.iter_mut().for_each(|s| s.quantizer = b.optional_signed(7));
            segments.iter_mut().for_each(|s| s.filter = b.optional_signed(6));
        }
        if update_map {
            segment_tree = Some(std::array::from_fn(|_| if b.flag() { b.literal(8) } else { 255 }));
        }
    }

    let simple_filter = b.flag();
    let level = i32::from(b.literal(6));
    let sharpness = b.literal(3);
    let (mut intra, mut by_subblocks) = (0, 0);
    if b.flag() && b.flag() {
        // The first of 4 references, a key frame's, and of 4 modes, the one of subblocks.
        intra = b.optional_signed(6);
        (0..3).for_each(|_| _ = b.optional_signed(6));
        by_subblocks = b.optional_signed(6);
        (0..3).for_each(|_| _ = b.optional_signed(6));
    }
    let limits = std::array::from_fn(|s| {
        let level = match () {
            _ if !segmented => level,
            _ if absolute => segments[s].filter,
            _ => level + segments[s].filter,
        };
        [0, by_subblocks].map(|by_mode| filter_limits(level.clamp(0, 63) + intra + by_mode, sharpness))
    });
    // The frame's level turns the filter off for every segment.
    let limits = if level == 0 { Default::default() } else { limits };

    let count = 1usize << b.literal(2);
    let (sizes, data) = rest.split_at_checked(3 * (count - 1))?;
    rest = data;
    let mut partitions = Vec::with_capacity(count);
    for size in sizes.as_chunks::<3>().0 {
        let (partition, after) = rest.split_at_checked(u32::from_le_bytes([size[0], size[1], size[2], 0]) as usize)?;
        partitions.push(Bits::new(partition)?);
        rest = after;
    }
    partitions.push(Bits::new(rest)?);

    let index = i32::from(b.literal(7));
    let [y_dc, y2_dc, y2_ac, uv_dc, uv_ac] = std::array::from_fn(|_| b.optional_signed(4));
    let steps = segments.map(|s| {
        let index = match () {
            _ if !segmented => index,
            _ if absolute => s.quantizer,
            _ => index + s.quantizer,
        };
        let dc = |delta: i32| i32::from(DC_TABLE[(index + delta).clamp(0, 127) as usize]);
        let ac = |delta: i32| i32::from(AC_TABLE[(index + delta).clamp(0, 127) as usize]);
        Steps { y: [dc(y_dc), ac(0)], y2: [dc(y2_dc) * 2, (ac(y2_ac) * 155 / 100).max(8)], uv: [dc(uv_dc).min(132), ac(uv_ac)] }
    });

    // Whether the probabilities outlive the frame.
    b.flag();
    let mut probs = DEFAULT_PROBS;
    for (p, update) in probs.as_flattened_mut().iter_mut().zip(UPDATE_PROBS.as_flattened()) {
        for (p, update) in p.as_flattened_mut().iter_mut().zip(update.as_flattened()) {
            if b.get(*update) {
                *p = b.literal(8);
            }
        }
    }
    let mut by_place = Box::new([[[[0; 16]; 4]; 17]; 4]);
    for (places, bands) in by_place.iter_mut().zip(&probs) {
        for (place, band) in places.iter_mut().zip(BANDS) {
            for (to, from) in place.iter_mut().zip(&bands[usize::from(band)]) {
                to[..11].copy_from_slice(from);
            }
        }
    }
    let skip = b.flag().then(|| b.literal(8));
    if b.overrun() {
        return None;
    }
    Some(Header { width, height, first: b, partitions, segment_tree, steps, simple_filter, limits, probs: by_place, skip })
}

/// The thresholds of a filter level, of the edges of a macroblock and of those inside it; None
/// when they are not filtered.
fn filter_limits(level: i32, sharpness: u8) -> Option<[Limits; 2]> {
    let level = level.clamp(0, 63) as u8;
    if level == 0 {
        return None;
    }
    let mut interior = level;
    if sharpness > 0 {
        interior = (interior >> if sharpness > 4 { 2 } else { 1 }).min(9 - sharpness);
    }
    let interior = interior.max(1);
    let high_variance = u8::from(level >= 15) + u8::from(level >= 40);
    Some([level + 2, level].map(|l| Limits { edge: 2 * l + interior, interior, high_variance }))
}

/// What the macroblocks below and to the right need of one.
#[derive(Clone, Copy, Default)]
struct Context {
    /// The modes of the subblocks along the edge.
    modes: [u8; 4],
    /// Whether the blocks along the edge have coefficients: 4 of luma, 2 of each chroma plane,
    /// and the one of luma's first coefficients.
    coded: [u8; 9],
}

struct Macroblock {
    segment: usize,
    /// [`DC`], [`TRUE_MOTION`], [`VERTICAL`], [`HORIZONTAL`] or [`SUBBLOCKS`].
    luma: u8,
    subblocks: [u8; 16],
    chroma: u8,
    skipped: bool,
}

/// Reads a macroblock's header (section 11 and 19.3).
#[inline(always)]
fn macroblock(h: &mut Header, above: &mut Context, left: &mut Context) -> Macroblock {
    let mut b = h.first;
    let segment = h.segment_tree.map_or(0, |p| if b.get(p[0]) { 2 + usize::from(b.get(p[2])) } else { b.get(p[1]).into() });
    let skipped = h.skip.is_some_and(|p| b.get(p));
    let mut subblocks = [0; 16];
    let luma = if b.get(145) {
        let mode = if b.get(156) {
            if b.get(128) { TRUE_MOTION } else { HORIZONTAL }
        } else if b.get(163) {
            VERTICAL
        } else {
            DC
        };
        (above.modes, left.modes) = ([mode; 4], [mode; 4]);
        mode
    } else {
        for (y, left) in left.modes.iter_mut().enumerate() {
            for (x, above) in above.modes.iter_mut().enumerate() {
                let mode = subblock_mode(&mut b, &MODE_PROBS[usize::from(*above)][usize::from(*left)]);
                (*above, *left, subblocks[4 * y + x]) = (mode, mode, mode);
            }
        }
        SUBBLOCKS
    };
    let chroma = match () {
        _ if !b.get(142) => DC,
        _ if !b.get(114) => VERTICAL,
        _ if !b.get(183) => HORIZONTAL,
        _ => TRUE_MOTION,
    };
    h.first = b;
    Macroblock { segment, luma, subblocks, chroma, skipped }
}

#[inline(always)]
fn subblock_mode(b: &mut Bits, p: &[u8; 9]) -> u8 {
    decide!(b, p[0], {}, return DC);
    decide!(b, p[1], {}, return TRUE_MOTION);
    decide!(b, p[2], {}, return VERTICAL);
    decide!(b, p[3], {}, {
        decide!(b, p[4], {}, return HORIZONTAL);
        return decide!(b, p[5], 5, 4);
    });
    decide!(b, p[6], {}, return 6);
    decide!(b, p[7], {}, return 7);
    decide!(b, p[8], 9, 8)
}

/// Reads the coefficients of a block from the `n`th on (section 13), multiplied by the quantizer
/// `steps`, and gives how many there are up to the last coded: `n` when there are none.
#[inline(always)]
fn coefficients<T: TryFrom<i32> + From<i16>>(
    bits: &mut Bits,
    probs: &PlaceProbs,
    context: u8,
    steps: [i32; 2],
    mut n: usize,
    out: &mut [T; 16],
) -> Option<usize> {
    let mut b = *bits;
    let mut p = &probs[n][usize::from(context) & 3];
    let count = 'read: loop {
        if n >= 16 {
            break n;
        }
        decide!(b, p[0], {}, break n);
        loop {
            decide!(b, p[1], break, {
                n += 1;
                if n >= 16 {
                    break 'read 16;
                }
                p = &probs[n][0];
            });
        }
        let step = steps[usize::from(n > 0)];
        let to = &mut out[usize::from(ZIGZAG[n]) & 15];
        n += 1;
        decide!(
            b,
            p[2],
            {
                let v = large(&mut b, p);
                p = &probs[n][2];
                *to = T::try_from(b.signed(v) * step).ok()?;
            },
            {
                p = &probs[n][1];
                // A step is at most 440: 284 * 155 / 100.
                *to = T::from(b.signed(step) as i16);
            }
        );
    };
    *bits = b;
    Some(count)
}

/// The value of a coefficient of 2 or more.
#[inline(always)]
fn large(b: &mut Bits, p: &[u8; 16]) -> i32 {
    decide!(b, p[3], {}, {
        decide!(b, p[4], {}, return 2);
        return 3 + i32::from(b.get(p[5]));
    });
    let extra = |b: &mut Bits, base: i32, probs: &[u8]| base + probs.iter().fold(0, |v, &p| 2 * v + i32::from(b.get(p)));
    decide!(b, p[6], {}, {
        decide!(b, p[7], {}, return extra(b, 5, &[159]));
        return extra(b, 7, &[165, 145]);
    });
    let longer = b.get(p[8]);
    match (longer, b.get(p[9 + usize::from(longer)])) {
        (false, false) => extra(b, 11, &[173, 148, 140]),
        (false, true) => extra(b, 19, &[176, 155, 140, 135]),
        (true, false) => extra(b, 35, &[180, 157, 141, 134, 130]),
        (true, true) => extra(b, 67, &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129]),
    }
}

/// A macroblock's coefficients: 16 blocks of luma, 4 of each chroma plane.
struct Residual {
    blocks: [[i16; 16]; 24],
    /// How each block is added: 0 when it is zero, 1 when only its first coefficient is not.
    kind: [u8; 24],
}

impl Residual {
    /// Reads them; whether any block has coefficients, None if one is out of range.
    #[inline(always)]
    fn read(&mut self, h: &mut Header, partition: usize, m: &Macroblock, above: &mut Context, left: &mut Context) -> Option<bool> {
        let (b, steps, probs) = (&mut h.partitions[partition], h.steps[m.segment], &h.probs);
        let mut any = false;
        let mut firsts = None;
        let (first, plane) = if m.luma == SUBBLOCKS {
            (0, 3)
        } else {
            let mut c = [0i32; 16];
            let n = coefficients(b, &probs[1], above.coded[8] + left.coded[8], steps.y2, 0, &mut c)?;
            (above.coded[8], left.coded[8]) = (u8::from(n > 0), u8::from(n > 0));
            firsts = (n > 0).then(|| predict::walsh(&c));
            (1, 0)
        };
        for i in 0..24 {
            let (x, y, steps, probs, first) = if i < 16 {
                (i % 4, i / 4, steps.y, &probs[plane], first)
            } else {
                // The 2 x 2 blocks of a chroma plane follow luma's 4 in the contexts.
                let at = 4 + (i - 16) / 4 * 2;
                (at + i % 2, at + i / 2 % 2, steps.uv, &probs[2], 0)
            };
            let block = &mut self.blocks[i];
            if self.kind[i] != 0 {
                *block = [0; 16];
            }
            let n = coefficients(b, probs, above.coded[x] + left.coded[y], steps, first, block)?;
            let coded = n > first;
            (above.coded[x], left.coded[y]) = (coded.into(), coded.into());
            if let Some(firsts) = firsts.filter(|_| i < 16) {
                block[0] = firsts[i].try_into().ok()?;
            }
            self.kind[i] = if n > 1 { 2 } else { u8::from(block[0] != 0) };
            any |= coded || block[0] != 0;
        }
        Some(any)
    }

    fn clear(&mut self) {
        for (block, kind) in self.blocks.iter_mut().zip(&mut self.kind) {
            if std::mem::take(kind) != 0 {
                *block = [0; 16];
            }
        }
    }

    #[inline(always)]
    fn add(&self, i: usize, b: &mut [u8], at: usize) {
        match self.kind[i] {
            0 => {}
            1 => predict::add_flat(b, at, self.blocks[i][0]),
            _ => predict::add(b, at, &self.blocks[i]),
        }
    }
}

/// The last rows of the macroblocks above, before they are filtered.
#[derive(Clone, Copy)]
struct Above {
    y: [u8; 16],
    u: [u8; 8],
    v: [u8; 8],
}

/// Decodes a key frame of `width` x `height` pixels into `out`, `S` samples a pixel: RGB, then
/// opaque alpha if `S` is 4. False, with `out` left in any state, when the frame is damaged or of
/// another size, needs numbers beyond the ones kept here, or more memory than the allocator gives.
pub(super) fn decode<const S: usize>(data: &[u8], width: usize, height: usize, out: &mut [u8]) -> bool {
    let Some(buffers) = Buffers::new(width, height) else { return false };
    match Avx2::detect() {
        // SAFETY: the CPU has these instructions.
        Some(cpu) => unsafe { decode_avx2::<S>(cpu, data, width, height, buffers, out) },
        None => decode_frame::<S>(Baseline, data, width, height, buffers, out),
    }
    .is_some()
}

/// What [`decode_frame`] allocates, outside it: with the paths of a refused allocation among its
/// own, it is compiled to slower code.
pub(super) struct Buffers<const S: usize> {
    /// A row of macroblocks and the lines kept above it, of the three planes.
    planes: Vec<u8>,
    converter: Converter<S>,
    // One for each macroblock of a row.
    contexts: Vec<Context>,
    above: Vec<Above>,
    filters: Vec<(Option<[Limits; 2]>, bool)>,
}

impl<const S: usize> Buffers<S> {
    /// `None` when the allocator refuses one.
    pub(super) fn new(width: usize, height: usize) -> Option<Self> {
        const WHAT: &str = "a WebP image";
        let columns = width.div_ceil(16);
        let mut filters = Vec::new();
        reserve(&mut filters, columns, WHAT).ok()?;
        Some(Self {
            planes: filled_now(16 * columns * (16 + KEPT) / 2 * 3, 0u8, WHAT).ok()?,
            converter: Converter::new(width, height)?,
            contexts: filled_now(columns, Context::default(), WHAT).ok()?,
            above: filled_now(columns, Above { y: [127; 16], u: [127; 8], v: [127; 8] }, WHAT).ok()?,
            filters,
        })
    }
}

/// [`decode_frame`] compiled for a newer CPU: decisions take fewer instructions there.
#[target_feature(enable = "avx2,ssse3,bmi1,bmi2,lzcnt")]
fn decode_avx2<const S: usize>(cpu: Avx2, data: &[u8], width: usize, height: usize, buffers: Buffers<S>, out: &mut [u8]) -> Option<()> {
    decode_frame::<S>(cpu, data, width, height, buffers, out)
}

/// How many luma lines above a row of macroblocks are kept with it, and half as many of chroma. The
/// filters of the row's upper edge change up to 3 lines of each plane, from 4: the lines before the
/// last 9 of luma, and the chroma around them, stay as they are.
const KEPT: usize = 10;

#[inline(always)]
pub(super) fn decode_frame<const S: usize>(
    cpu: impl Cpu,
    data: &[u8],
    width: usize,
    height: usize,
    buffers: Buffers<S>,
    out: &mut [u8],
) -> Option<()> {
    let mut h = header(data)?;
    if (h.width, h.height) != (width, height) || out.len() != width.checked_mul(height)?.checked_mul(S)? {
        return None;
    }
    let (columns, rows) = (width.div_ceil(16), height.div_ceil(16));
    let (stride, half) = (16 * columns, 8 * columns);
    let Buffers { mut planes, mut converter, mut contexts, mut above, mut filters } = buffers;
    let (y, uv) = planes.split_at_mut(stride * (16 + KEPT));
    let (u, v) = uv.split_at_mut(half * (16 + KEPT) / 2);
    let mut written = 0;

    let (contexts, above) = (&mut contexts[..columns], &mut above[..columns]);
    let mut residual = Residual { blocks: [[0; 16]; 24], kind: [0; 24] };
    let mut luma = [0u8; STRIDE * 17];
    let mut chroma = [0u8; STRIDE * 9];
    for row in 0..rows {
        let partition = row % h.partitions.len();
        let mut left = Context::default();
        filters.clear();
        // What is left of the first macroblock, and the corner above that.
        (0..17).for_each(|r| luma[r * STRIDE + Y % STRIDE - 1] = 129);
        (0..9).for_each(|r| {
            chroma[r * STRIDE + U % STRIDE - 1] = 129;
            chroma[r * STRIDE + V % STRIDE - 1] = 129;
        });
        if row == 0 {
            luma[Y - STRIDE - 1] = 127;
            chroma[U - STRIDE - 1] = 127;
            chroma[V - STRIDE - 1] = 127;
        }
        for column in 0..columns {
            let context = &mut contexts[column];
            let m = macroblock(&mut h, context, &mut left);
            let coded = if m.skipped {
                // Subblock prediction has no Y2 block, so keep its context (index 8) when clearing.
                let cleared = if m.luma == SUBBLOCKS { 8 } else { 9 };
                context.coded[..cleared].fill(0);
                left.coded[..cleared].fill(0);
                residual.clear();
                false
            } else {
                residual.read(&mut h, partition, &m, context, &mut left)?
            };
            let by_subblocks = m.luma == SUBBLOCKS;
            filters.push((h.limits[m.segment][usize::from(by_subblocks)], by_subblocks || coded));

            // The four pixels right of those above serve the last subblocks of each row.
            let right = match above.get(column + 1) {
                _ if row == 0 => [127; 4],
                Some(next) => *next.y.first_chunk().unwrap(),
                None => [above[column].y[15]; 4],
            };
            let over = &mut above[column];
            luma[Y - STRIDE..][..16].copy_from_slice(&over.y);
            for r in 0..4 {
                luma[Y - STRIDE + 16 + 4 * r * STRIDE..][..4].copy_from_slice(&right);
            }
            chroma[U - STRIDE..][..8].copy_from_slice(&over.u);
            chroma[V - STRIDE..][..8].copy_from_slice(&over.v);

            if by_subblocks {
                for (i, &mode) in m.subblocks.iter().enumerate() {
                    let at = Y + i / 4 * 4 * STRIDE + i % 4 * 4;
                    predict::subblock(&mut luma, at, mode);
                    residual.add(i, &mut luma, at);
                }
            } else {
                predict::block::<16>(&mut luma, Y, m.luma, row > 0, column > 0);
                if coded {
                    (0..16).for_each(|i| residual.add(i, &mut luma, Y + i / 4 * 4 * STRIDE + i % 4 * 4));
                }
            }
            for (first, at) in [(16, U), (20, V)] {
                predict::block::<8>(&mut chroma, at, m.chroma, row > 0, column > 0);
                if coded {
                    (0..4).for_each(|i| residual.add(first + i, &mut chroma, at + i / 2 * 4 * STRIDE + i % 2 * 4));
                }
            }

            let to = &mut y[KEPT * stride + column * 16..][..15 * stride + 16];
            for r in 0..16 {
                to[r * stride..][..16].copy_from_slice(&luma[Y + r * STRIDE..][..16]);
            }
            for (plane, at) in [(&mut *u, U), (&mut *v, V)] {
                let to = &mut plane[KEPT / 2 * half + column * 8..][..7 * half + 8];
                for r in 0..8 {
                    to[r * half..][..8].copy_from_slice(&chroma[at + r * STRIDE..][..8]);
                }
            }
            over.y.copy_from_slice(&luma[Y + 15 * STRIDE..][..16]);
            over.u.copy_from_slice(&chroma[U + 7 * STRIDE..][..8]);
            over.v.copy_from_slice(&chroma[V + 7 * STRIDE..][..8]);
            // The last column, with the pixel above it, is left of the next macroblock.
            for r in 0..17 {
                luma[r * STRIDE + Y % STRIDE - 1] = luma[r * STRIDE + Y % STRIDE + 15];
            }
            for r in 0..9 {
                chroma[r * STRIDE + U % STRIDE - 1] = chroma[r * STRIDE + U % STRIDE + 7];
                chroma[r * STRIDE + V % STRIDE - 1] = chroma[r * STRIDE + V % STRIDE + 7];
            }
        }
        if h.first.overrun() || h.partitions[partition].overrun() {
            return None;
        }
        // The next row is predicted from `above`: this one can be filtered and written while it is in
        // cache.
        for (column, &(limits, inside)) in filters.iter().enumerate() {
            let Some([edges, inner]) = limits else { continue };
            let at = KEPT * stride + column * 16;
            let mut plane = Luma(&mut *y);
            if h.simple_filter {
                if column > 0 {
                    filter::beside_simple(&mut plane, at, stride, edges.edge);
                }
                if inside {
                    for x in [4, 8, 12] {
                        filter::beside_simple(&mut plane, at + x, stride, inner.edge);
                    }
                }
                if row > 0 {
                    filter::below_simple(&mut plane, at, stride, edges.edge);
                }
                if inside {
                    for r in [4, 8, 12] {
                        filter::below_simple(&mut plane, at + r * stride, stride, inner.edge);
                    }
                }
                continue;
            }
            let half_at = KEPT / 2 * half + column * 8;
            let mut planes = Chroma(&mut *u, &mut *v);
            if column > 0 {
                filter::beside::<true>(&mut plane, at, stride, edges);
                filter::beside::<true>(&mut planes, half_at, half, edges);
            }
            if inside {
                for x in [4, 8, 12] {
                    filter::beside::<false>(&mut plane, at + x, stride, inner);
                }
                filter::beside::<false>(&mut planes, half_at + 4, half, inner);
            }
            if row > 0 {
                filter::below::<true>(&mut plane, at, stride, edges);
                filter::below::<true>(&mut planes, half_at, half, edges);
            }
            if inside {
                for r in [4, 8, 12] {
                    filter::below::<false>(&mut plane, at + r * stride, stride, inner);
                }
                filter::below::<false>(&mut planes, half_at + 4 * half, half, inner);
            }
        }
        let end = if row + 1 == rows { height } else { 16 * row + 16 - 9 };
        converter.write(&Planes { y, u, v, stride, top: 16 * row, above: KEPT }, written..end, out, cpu);
        written = end;
        y.copy_within(16 * stride.., 0);
        u.copy_within(8 * half.., 0);
        v.copy_within(8 * half.., 0);
    }
    Some(())
}
