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
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jdsample.c
//     src/jdcolor.c

//! libjpeg's "fancy" chroma upsampling (`jdsample.c`) and YCbCr to RGB conversion (`jdcolor.c`).

use super::*;

/// The image of whole component planes, in the buffer `data`, whose contents are dropped.
pub(super) fn output(width: usize, height: usize, comps: &[Component], color: Color, data: Vec<u8>) -> Result<Image> {
    let mut output = Output::new((width, height), comps, color, data)?;
    output.rows(comps, height);
    Ok(output.finish())
}

/// Upsamples the components to the image size (libjpeg's fancy upsampling) and converts colours,
/// row by row, into the interleaved image.
pub(super) struct Output {
    width: usize,
    pub(super) height: usize,
    color: Color,
    /// The image, up to row `done`; what an earlier one left after it.
    data: Vec<u8>,
    done: usize,
    /// A row of each component at the image's width, when it is not one of its plane's rows.
    bufs: Vec<Vec<u8>>,
    scratch: Vec<u8>,
}

impl Output {
    /// For an image of `(width, height)`, in the buffer `data`, whose contents are dropped.
    pub(super) fn new((width, height): (usize, usize), comps: &[Component], color: Color, mut data: Vec<u8>) -> Result<Self> {
        use crate::dataset::fallible;
        let resource = |e: std::io::Error| DecodeError::Resource(e.to_string());
        let len = fallible::len(&[width, height, comps.len()], "a JPEG image").map_err(resource)?;
        if data.capacity() < len {
            data.clear();
            fallible::reserve(&mut data, len, "a JPEG image").map_err(resource)?;
            crate::hugepage_alloc::populate(&mut data);
        }
        data.truncate(len);
        let bufs = comps.iter().map(|_| zeroed(&[width], "a JPEG component")).collect::<Result<_>>()?;
        Ok(Self { width, height, color, data, done: 0, bufs, scratch: Vec::new() })
    }

    /// Makes the image's rows up to `to`, from planes that hold the rows they take.
    pub(super) fn rows(&mut self, comps: &[Component], to: usize) {
        let (hmax, vmax) = sampling(comps);
        let (n, color) = (comps.len(), self.color);
        for y in self.done..to {
            let rows: Vec<&[u8]> = comps
                .iter()
                .zip(&mut self.bufs)
                .map(|(c, buf)| upsample_row(c, hmax / c.h.max(1), vmax / c.v.max(1), y, buf, &mut self.scratch))
                .collect();
            let (start, end) = (y * self.width * n, (y + 1) * self.width * n);
            if self.data.len() < end {
                self.data.resize(end, 0);
            }
            let out = &mut self.data[start..end];
            match rows[..] {
                [grey] => out.copy_from_slice(grey),
                [a, b, c] if color == Color::Rgb => ycc_row(a, b, c, out),
                [y_row, cb_row, cr_row, k_row] if color == Color::Cmyk => {
                    for (px, (((&y, &cb), &cr), &k)) in
                        out.as_chunks_mut::<4>().0.iter_mut().zip(y_row.iter().zip(cb_row).zip(cr_row).zip(k_row))
                    {
                        *px = ycck_cmyk(y, cb, cr, k);
                    }
                }
                _ => {
                    for (k, row) in rows.iter().enumerate() {
                        for (o, v) in out[k..].iter_mut().step_by(n).zip(row.iter()) {
                            *o = *v;
                        }
                    }
                }
            }
        }
        self.done = self.done.max(to);
    }

    /// The image, once its rows are made.
    pub(super) fn finish(self) -> Image {
        Image { width: self.width, height: self.height, components: self.bufs.len(), data: self.data }
    }
}

/// Row `y` of a component at the image's width, `buf.len()` samples: one of its plane's rows, or
/// that row upsampled by `hs` x `vs` into `buf` as libjpeg does by default (`jdsample.c`: triangle
/// filters for 2x1, 2x2 and 1x2, replication otherwise), its edge rows repeated beyond the image.
/// Samples past the component's (rows past its last, when `vs` does not divide the image's
/// sampling, or columns past `hs` times its width) are 0.
pub(super) fn upsample_row<'a>(c: &'a Component, hs: usize, vs: usize, y: usize, buf: &'a mut [u8], scratch: &mut Vec<u8>) -> &'a [u8] {
    let width = buf.len();
    let stride = c.bw * 8;
    let (w, h) = (c.w, c.hgt);
    let r = y / vs;
    if r >= h {
        buf.fill(0);
        return buf;
    }
    // A row of the component, its index clamped to the rows it holds.
    let row = |r: isize| -> &[u8] {
        let r = r.clamp(0, h as isize - 1) as usize;
        let at = (r - c.first) * stride;
        &c.plane[at..at + w]
    };
    if (hs, vs) == (1, 1) && w >= width {
        return &row(r as isize)[..width];
    }
    // The row upsampled, `w * hs` samples: straight into `buf` when it takes them all.
    let full = w * hs;
    let n = width.min(full);
    buf[n..].fill(0);
    let o: &mut [u8] = if n == full {
        &mut buf[..n]
    } else {
        scratch.clear();
        scratch.resize(full, 0);
        scratch
    };
    let fancy = w > 2;
    match (hs, vs) {
        (1, 1) => o.copy_from_slice(row(r as isize)),
        (2, 1) if fancy => {
            let i = row(r as isize);
            o[0] = i[0];
            o[1] = ((i[0] as u32 * 3 + i[1] as u32 + 2) >> 2) as u8;
            h2v1_pairs(i, &mut o[2..2 * w - 2]);
            o[2 * w - 2] = ((i[w - 1] as u32 * 3 + i[w - 2] as u32 + 1) >> 2) as u8;
            o[2 * w - 1] = i[w - 1];
        }
        (2, 2) if fancy => {
            let i0 = row(r as isize);
            let i1 = row(if y.is_multiple_of(2) { r as isize - 1 } else { r as isize + 1 });
            let sum = |x: usize| i0[x] as u32 * 3 + i1[x] as u32;
            let (first, (last, this)) = (sum(0), (sum(w - 2), sum(w - 1)));
            o[0] = ((first * 4 + 8) >> 4) as u8;
            o[1] = ((first * 3 + sum(1) + 7) >> 4) as u8;
            h2v2_pairs(i0, i1, &mut o[2..2 * w - 2]);
            o[2 * w - 2] = ((this * 3 + last + 8) >> 4) as u8;
            o[2 * w - 1] = ((this * 4 + 7) >> 4) as u8;
        }
        (1, 2) => {
            let i0 = row(r as isize);
            let (i1, bias) = if y.is_multiple_of(2) { (row(r as isize - 1), 1) } else { (row(r as isize + 1), 2) };
            for (o, (a, b)) in o.iter_mut().zip(i0.iter().zip(i1)) {
                *o = ((*a as u32 * 3 + *b as u32 + bias) >> 2) as u8;
            }
        }
        _ => {
            // Replication.
            for (o, v) in o.chunks_exact_mut(hs).zip(row(r as isize)) {
                o.fill(*v);
            }
        }
    }
    if n < full {
        buf[..n].copy_from_slice(&scratch[..n]);
    }
    buf
}

/// The pairs between a row's first and last samples (`2 * (i.len() - 2)` samples of `o`) of
/// libjpeg's fancy 2x1 upsampling: each sample's, from it and its neighbours.
fn h2v1_pairs(i: &[u8], o: &mut [u8]) {
    let done = super::decode_simd::h2v1_prefix(i, o);
    // Iterated, without bounds checks.
    let neighbours = i[done..].iter().zip(&i[done + 1..]).zip(&i[done + 2..]);
    for (o, ((&a, &b), &c)) in o[2 * done..].as_chunks_mut::<2>().0.iter_mut().zip(neighbours) {
        let v = b as u32 * 3;
        *o = [((v + a as u32 + 1) >> 2) as u8, ((v + c as u32 + 2) >> 2) as u8];
    }
}

/// The pairs between a row's first and last samples of libjpeg's fancy 2x2 upsampling, from the
/// nearer row `i0` and the farther `i1`: each column's, from the column sums before, at and after
/// it.
fn h2v2_pairs(i0: &[u8], i1: &[u8], o: &mut [u8]) {
    let done = super::decode_simd::h2v2_prefix(i0, i1, o);
    let sum = |x: usize| i0[x] as u32 * 3 + i1[x] as u32;
    let (mut last, mut this) = (sum(done), sum(done + 1));
    for (o, (&a, &b)) in o[2 * done..].as_chunks_mut::<2>().0.iter_mut().zip(i0[done + 2..].iter().zip(&i1[done + 2..])) {
        let next = a as u32 * 3 + b as u32;
        *o = [((this * 3 + last + 8) >> 4) as u8, ((this * 3 + next + 7) >> 4) as u8];
        (last, this) = (this, next);
    }
}

/// A row of YCbCr samples converted to interleaved RGB, as [`ycc`].
pub(super) fn ycc_row(y: &[u8], cb: &[u8], cr: &[u8], out: &mut [u8]) {
    let done = super::decode_simd::ycc_rgb_prefix(y, cb, cr, out);
    for (px, ((&y, &cb), &cr)) in out[3 * done..].as_chunks_mut::<3>().0.iter_mut().zip(y[done..].iter().zip(&cb[done..]).zip(&cr[done..]))
    {
        *px = ycc(y, cb, cr);
    }
}

/// A YCbCr sample converted to RGB, with libjpeg's fixed-point tables (`jdcolor.c`).
#[inline]
pub(super) fn ycc(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = y as i32;
    let (cb, cr) = (cb as usize, cr as usize);
    let r = y + YCC.cr_r[cr];
    let g = y + ((YCC.cb_g[cb] + YCC.cr_g[cr]) >> 16);
    let b = y + YCC.cb_b[cb];
    [r.clamp(0, 255) as u8, g.clamp(0, 255) as u8, b.clamp(0, 255) as u8]
}

/// A YCCK sample converted to CMYK, with libjpeg's fixed-point tables (`jdcolor.c`
/// `ycck_cmyk_convert`): inverted RGB for C, M and Y, and K unchanged.
#[inline]
pub(super) fn ycck_cmyk(y: u8, cb: u8, cr: u8, k: u8) -> [u8; 4] {
    let [r, g, b] = ycc(y, cb, cr);
    [255 - r, 255 - g, 255 - b, k]
}

/// `jdcolor.c`'s tables, by Cb or Cr sample: the red and blue offsets, and the green one's two
/// terms, `ONE_HALF` included, before their sum is descaled.
pub(super) struct YccTables {
    pub(super) cr_r: [i32; 256],
    pub(super) cb_b: [i32; 256],
    pub(super) cr_g: [i32; 256],
    pub(super) cb_g: [i32; 256],
}

const SCALEBITS: i32 = 16;
pub(super) const ONE_HALF: i32 = 1 << (SCALEBITS - 1);
const fn fix(x: f64) -> i32 {
    (x * (1i64 << SCALEBITS) as f64 + 0.5) as i32
}
pub(super) const FIX_1_40200: i32 = fix(1.40200);
pub(super) const FIX_1_77200: i32 = fix(1.77200);
pub(super) const FIX_0_71414: i32 = fix(0.71414);
pub(super) const FIX_0_34414: i32 = fix(0.34414);

pub(super) static YCC: YccTables = {
    let mut t = YccTables { cr_r: [0; 256], cb_b: [0; 256], cr_g: [0; 256], cb_g: [0; 256] };
    let mut i = 0;
    while i < 256 {
        let x = i as i32 - 128;
        t.cr_r[i] = (FIX_1_40200 * x + ONE_HALF) >> SCALEBITS;
        t.cb_b[i] = (FIX_1_77200 * x + ONE_HALF) >> SCALEBITS;
        t.cr_g[i] = -FIX_0_71414 * x;
        t.cb_g[i] = -FIX_0_34414 * x + ONE_HALF;
        i += 1;
    }
    t
};

/// Upsamples row `gy` of component `cs` from the rolling MCU-row buffers into `buf` (`out_width` samples).
#[allow(clippy::too_many_arguments)]
pub(super) fn upsample_mcu_row(
    cs: &CompScale,
    min_dct: usize,
    my: usize,
    gy: usize,
    out_width: usize,
    prev_last: &[u8],
    curr: &[u8],
    next: &[u8],
    buf: &mut [u8],
    scratch: &mut Vec<u8>,
) {
    let (w, h, hs, vs, stride, rows_per_mcu) = (cs.comp_w, cs.comp_h, cs.hs, cs.vs, cs.stride, cs.rows_per_mcu);
    let r = gy / vs;
    if r >= h {
        buf.fill(0);
        return;
    }
    let base = my * rows_per_mcu;
    let row = |req: isize| -> &[u8] {
        let clamped = req.clamp(0, h as isize - 1) as usize;
        if clamped < base {
            &prev_last[..w]
        } else if clamped >= base + rows_per_mcu {
            &next[..w]
        } else {
            let local = clamped - base;
            &curr[local * stride..local * stride + w]
        }
    };
    if (hs, vs) == (1, 1) && w >= out_width {
        buf.copy_from_slice(&row(r as isize)[..out_width]);
        return;
    }
    let full = w * hs;
    let n = out_width.min(full);
    buf[n..].fill(0);
    let o: &mut [u8] = if n == full {
        &mut buf[..n]
    } else {
        scratch.clear();
        scratch.resize(full, 0);
        scratch
    };
    // libjpeg-turbo (`jdsample.c`) disables fancy upsampling for the entire frame when
    // `min_DCT_scaled_size == 1` (the 1/8 overview).
    let fancy = min_dct > 1 && w > 2;
    match (hs, vs) {
        (1, 1) => o.copy_from_slice(row(r as isize)),
        (2, 1) if fancy => {
            let i = row(r as isize);
            o[0] = i[0];
            o[1] = ((i[0] as u32 * 3 + i[1] as u32 + 2) >> 2) as u8;
            h2v1_pairs(i, &mut o[2..2 * w - 2]);
            o[2 * w - 2] = ((i[w - 1] as u32 * 3 + i[w - 2] as u32 + 1) >> 2) as u8;
            o[2 * w - 1] = i[w - 1];
        }
        (2, 2) if fancy => {
            let i0 = row(r as isize);
            let i1 = row(if gy.is_multiple_of(2) { r as isize - 1 } else { r as isize + 1 });
            let sum = |x: usize| i0[x] as u32 * 3 + i1[x] as u32;
            let (first, (last, this)) = (sum(0), (sum(w - 2), sum(w - 1)));
            o[0] = ((first * 4 + 8) >> 4) as u8;
            o[1] = ((first * 3 + sum(1) + 7) >> 4) as u8;
            h2v2_pairs(i0, i1, &mut o[2..2 * w - 2]);
            o[2 * w - 2] = ((this * 3 + last + 8) >> 4) as u8;
            o[2 * w - 1] = ((this * 4 + 7) >> 4) as u8;
        }
        (1, 2) if min_dct > 1 => {
            let i0 = row(r as isize);
            let (i1, bias) = if gy.is_multiple_of(2) { (row(r as isize - 1), 1) } else { (row(r as isize + 1), 2) };
            for (o, (a, b)) in o.iter_mut().zip(i0.iter().zip(i1)) {
                *o = ((*a as u32 * 3 + *b as u32 + bias) >> 2) as u8;
            }
        }
        _ => {
            for (o, v) in o.chunks_exact_mut(hs).zip(row(r as isize)) {
                o.fill(*v);
            }
        }
    }
    if n < full {
        buf[..n].copy_from_slice(&scratch[..n]);
    }
}
