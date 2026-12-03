// SPDX-FileCopyrightText: Copyright (c) 2023.
// SPDX-FileCopyrightText: Copyright (c) zune-image developers
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
// Adapted from zune-jpegxl 0.5.2, src/color_convert.rs; see README.md in this directory.

//! Color conversion routines
//!
//! This module provides two functions
//!
//! - `RGB[a]` -> `YCoCg[a]`
//!
//! - `Luma[A]` to  `Luma[A]`
//!
//! - (terrio) gray or RGB, as `YCoCg`, then extra channels
//!
//! For both 8 bit and 16 bit images
//!
//! 16 bit images are treated as `&[u8]` bytes in **native endian**

use core::ops::{Add, Shr, Sub};

fn convert_rgb_to_ycocg<T>(r: T, g: T, b: T, y: &mut T, co: &mut T, cg: &mut T)
where
    T: Add<Output = T> + Sub<Output = T> + Shr<u8, Output = T> + Copy,
{
    *co = r - b;
    let tmp = b + (*co >> 1);
    *cg = g - tmp;
    *y = tmp + (*cg >> 1);
}

pub fn fill_row_g8<T>(pixels: &[u8], oxs: usize, luma: &mut [T])
where
    T: From<u8>,
{
    for (rg, lm) in pixels.iter().zip(luma).take(oxs) {
        *lm = T::from(*rg);
    }
}

pub fn fill_row_g16<T>(pixels: &[u8], oxs: usize, luma: &mut [T])
where
    T: TryFrom<u16>,
{
    for (rg, lm) in pixels.chunks_exact(2).zip(luma).take(oxs) {
        let value = u16::from_ne_bytes([rg[0], rg[1]]);
        if let Ok(c) = T::try_from(value) {
            // ps, this should always be true,
            // since this is called using i32 Pixel
            // But traits are hard...
            *lm = c;
        } else {
            debug_assert!(false, "Conversion failed")
        }
    }
}

pub fn fill_row_rgb8<T>(pixels: &[u8], oxs: usize, y: &mut [T], co: &mut [T], cg: &mut [T])
where
    T: Add<Output = T> + Sub<Output = T> + Shr<u8, Output = T> + Copy + From<u8>,
{
    for (((rgb, y), co), cg) in pixels.chunks_exact(3).take(oxs).zip(y).zip(co).zip(cg) {
        let r = rgb[0].into();
        let g = rgb[1].into();
        let b = rgb[2].into();

        convert_rgb_to_ycocg(r, g, b, y, co, cg);
    }
}

pub fn fill_row_rgb16<T>(pixels: &[u8], oxs: usize, y: &mut [T], co: &mut [T], cg: &mut [T])
where
    T: Add<Output = T> + Sub<Output = T> + Shr<u8, Output = T> + Copy + Into<i32> + TryFrom<i32> + Default,
{
    for (((rgb, y), co), cg) in pixels.chunks_exact(6).take(oxs).zip(y).zip(co).zip(cg) {
        let r = u16::from_ne_bytes([rgb[0], rgb[1]]).into();
        let g = u16::from_ne_bytes([rgb[2], rgb[3]]).into();
        let b = u16::from_ne_bytes([rgb[4], rgb[5]]).into();

        let mut y_x = (*y).into();
        let mut co_x = (*co).into();
        let mut cg_x = (*cg).into();

        convert_rgb_to_ycocg::<i32>(r, g, b, &mut y_x, &mut co_x, &mut cg_x);

        *y = T::try_from(y_x).unwrap_or_default();
        *co = T::try_from(co_x).unwrap_or_default();
        *cg = T::try_from(cg_x).unwrap_or_default();
    }
}

pub fn fill_row_rgba8<T>(pixels: &[u8], oxs: usize, y: &mut [T], co: &mut [T], cg: &mut [T], alpha: &mut [T])
where
    T: Add<Output = T> + Sub<Output = T> + Shr<u8, Output = T> + Copy + From<u8>,
{
    for ((((rgb, y), co), cg), a) in pixels.chunks_exact(4).take(oxs).zip(y).zip(co).zip(cg).zip(alpha) {
        let r = rgb[0].into();
        let g = rgb[1].into();
        let b = rgb[2].into();

        convert_rgb_to_ycocg(r, g, b, y, co, cg);
        *a = rgb[3].into();
    }
}

pub fn fill_row_rgba16<T>(pixels: &[u8], oxs: usize, y: &mut [T], co: &mut [T], cg: &mut [T], alpha: &mut [T])
where
    T: Add<Output = T> + Sub<Output = T> + Shr<u8, Output = T> + Copy + Into<i32> + TryFrom<i32> + Default,
{
    for ((((rgb, y), co), cg), ca) in pixels.chunks_exact(8).take(oxs).zip(y).zip(co).zip(cg).zip(alpha) {
        let r = u16::from_ne_bytes([rgb[0], rgb[1]]).into();
        let g = u16::from_ne_bytes([rgb[2], rgb[3]]).into();
        let b = u16::from_ne_bytes([rgb[4], rgb[5]]).into();
        let a = u16::from_ne_bytes([rgb[6], rgb[7]]).into();

        let mut y_x = (*y).into();
        let mut co_x = (*co).into();
        let mut cg_x = (*cg).into();

        convert_rgb_to_ycocg::<i32>(r, g, b, &mut y_x, &mut co_x, &mut cg_x);

        *y = T::try_from(y_x).unwrap_or_default();
        *co = T::try_from(co_x).unwrap_or_default();
        *cg = T::try_from(cg_x).unwrap_or_default();
        *ca = T::try_from(a).unwrap_or_default();
    }
}

/// Fills one row per channel of `rows` from `oxs` pixels of `pixels`, each of `rows.len()`
/// interleaved samples of `bytes` bytes (1, or 2 in native endian, unsigned): the first three as
/// `YCoCg` when `ycocg`, the others as they are (terrio).
pub fn fill_row_channels<T>(pixels: &[u8], oxs: usize, bytes: usize, ycocg: bool, rows: &mut [&mut [T]])
where
    T: Copy + TryFrom<i32> + Default,
{
    let channels = rows.len();
    for (x, px) in pixels.chunks_exact(channels * bytes).take(oxs).enumerate() {
        let sample = |c: usize| if bytes == 1 { i32::from(px[c]) } else { i32::from(u16::from_ne_bytes([px[2 * c], px[2 * c + 1]])) };
        let first = if ycocg {
            let (mut y, mut co, mut cg) = (0, 0, 0);
            convert_rgb_to_ycocg::<i32>(sample(0), sample(1), sample(2), &mut y, &mut co, &mut cg);
            rows[0][x] = T::try_from(y).unwrap_or_default();
            rows[1][x] = T::try_from(co).unwrap_or_default();
            rows[2][x] = T::try_from(cg).unwrap_or_default();
            3
        } else {
            0
        };
        for (c, row) in rows.iter_mut().enumerate().skip(first) {
            row[x] = T::try_from(sample(c)).unwrap_or_default();
        }
    }
}
