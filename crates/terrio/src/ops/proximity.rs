// SPDX-FileCopyrightText: Copyright (c) 2008, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2009-2010, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     alg/gdalproximity.cpp

//! Distance to target pixels: an equivalent of `gdal_proximity.py` (GDAL's
//! `GDALComputeProximity()`).
//!
//! As in GDAL, the band is read as 32-bit integers; target pixels are the non-zero ones or those
//! with given values. In pixel units and on north-up square-pixel grids in georeferenced units,
//! distances propagate in two passes (down then up, each sweeping left and right) from the nearest
//! target found so far, and are rounded through the output type between the passes when that type
//! is a signed integer, matching GDAL 3.13.3. In georeferenced units on non-square or rotated
//! grids with orthogonal axes, an exact separable Euclidean distance transform computes true
//! georeferenced distances across both axes rather than scaling by pixel width alone (a deliberate
//! improvement over GDAL 3.13.3, which warns and scales only by `|gt[1]|`); sheared grids use the
//! two-pass sweep with the full affine metric.

use super::{Grid, build_raster};
use crate::raster::DataType;
use crate::{Error, RasterDataset, Result};

/// Options for [`proximity`], named after `gdal_proximity.py`'s.
#[derive(Debug, Clone)]
pub struct ProximityOptions {
    /// The source band, from 1 (`-srcband`).
    pub band: usize,
    /// The target pixel values (`-values`). Non-zero pixels by default.
    pub values: Vec<i32>,
    /// Distances in georeferenced units (using the full geotransform across both axes) rather than
    /// pixels (`-distunits GEO`).
    pub geo_units: bool,
    /// The largest distance computed; pixels farther get `nodata` (`-maxdist`). Negative values
    /// fill all non-target pixels.
    pub max_distance: Option<f64>,
    /// The value of pixels beyond `max_distance` or without target (`-nodata`); 65535 by
    /// default. It is not declared as the output's nodata value, as in GDAL.
    pub nodata: Option<f64>,
    /// Keep the source's nodata pixels as `nodata` (`-use_input_nodata YES`).
    pub use_input_nodata: bool,
    /// Give pixels within `max_distance` this value rather than their distance
    /// (`-fixed-buf-val`).
    pub fixed_value: Option<f64>,
    /// The output type (`-ot`), Float32 by default.
    pub output_type: DataType,
}

impl Default for ProximityOptions {
    fn default() -> Self {
        Self {
            band: 1,
            values: Vec::new(),
            geo_units: false,
            max_distance: None,
            nodata: None,
            use_input_nodata: false,
            fixed_value: None,
            output_type: DataType::F32,
        }
    }
}

/// Parses `gdal_proximity.py`'s `-values` list, `1,2,3`.
pub fn parse_values(s: &str) -> Vec<i32> {
    s.split(',').filter(|t| !t.is_empty()).map(super::dem::atoi).collect()
}

/// GDAL's conversion of a value to an integer type (`GDALCopyWords`): NaN becomes 0, others are
/// rounded half away from zero and clamped.
pub(crate) fn float_to_int(v: f64, dt: DataType) -> f64 {
    if v.is_nan() {
        return 0.0;
    }
    let (lo, hi) = super::type_range(dt);
    let unsigned = matches!(dt, DataType::U8 | DataType::U16 | DataType::U32 | DataType::U64);
    let r = if unsigned || v > 0.0 { v + 0.5 } else { v - 0.5 };
    r.clamp(lo, hi).trunc()
}

/// A `Float32` value as stored in a band of type `dt`, rounded in single precision as GDAL does.
pub(crate) fn store(v: f32, dt: DataType) -> f64 {
    match dt {
        DataType::F32 | DataType::F64 => v as f64,
        _ if v.is_nan() => 0.0,
        _ => {
            let (lo, hi) = super::type_range(dt);
            let unsigned = matches!(dt, DataType::U8 | DataType::U16 | DataType::U32 | DataType::U64);
            let r = if unsigned || v > 0.0 { v + 0.5 } else { v - 0.5 };
            (r as f64).clamp(lo, hi).trunc()
        }
    }
}

/// Reads a band as GDAL reads it into integers of type `dt` (`Float32` values are rounded in
/// single precision).
pub(crate) fn read_ints(ds: &RasterDataset, band: usize, dt: DataType) -> Vec<f64> {
    let single = ds.raster.data_type == DataType::F32;
    super::band_f64(&ds.raster, band - 1).into_iter().map(|v| if single { store(v as f32, dt) } else { float_to_int(v, dt) }).collect()
}

#[allow(clippy::too_many_arguments)]
fn process_line(
    src: &[i32],
    near_x: &mut [i32],
    near_y: &mut [i32],
    forward: bool,
    line: i32,
    max_dist: f64,
    prox: &mut [f32],
    src_nodata: Option<f64>,
    targets: &[i32],
) {
    let n = src.len() as i32;
    let (start, end, step) = if forward { (0, n, 1) } else { (n - 1, -1, -1) };
    let sq = |x1: f64, x2: f64, y1: f64, y2: f64| (x1 - x2) * (x1 - x2) + (y1 - y2) * (y1 - y2);
    let mut i = start;
    while i != end {
        let p = i as usize;
        let is_target = if targets.is_empty() { src[p] != 0 } else { targets.contains(&src[p]) };
        if is_target {
            prox[p] = 0.0;
            near_x[p] = i;
            near_y[p] = line;
            i += step;
            continue;
        }
        let m = max_dist.max(n as f64);
        let mut near = m * m * 2.0;
        if near_x[p] != -1 {
            let d = sq(near_x[p] as f64, i as f64, near_y[p] as f64, line as f64);
            if d < near {
                near = d;
            } else {
                near_x[p] = -1;
                near_y[p] = -1;
            }
        }
        let last = i - step;
        if i != start && near_x[last as usize] != -1 {
            let l = last as usize;
            let d = sq(near_x[l] as f64, i as f64, near_y[l] as f64, line as f64);
            if d < near {
                near = d;
                near_x[p] = near_x[l];
                near_y[p] = near_y[l];
            }
        }
        let tr = i + step;
        if tr != end && near_x[tr as usize] != -1 {
            let t = tr as usize;
            let d = sq(near_x[t] as f64, i as f64, near_y[t] as f64, line as f64);
            if d < near {
                near = d;
                near_x[p] = near_x[t];
                near_y[p] = near_y[t];
            }
        }
        if near_x[p] != -1
            && src_nodata.is_none_or(|nd| src[p] as f64 != nd)
            && max_dist >= 0.0
            && near <= max_dist * max_dist
            && (prox[p] < 0.0 || near < (prox[p] as f64) * (prox[p] as f64))
        {
            prox[p] = near.sqrt() as f32;
        }
        i += step;
    }
}

#[inline]
fn is_target_pixel(value: i32, targets: &[i32]) -> bool {
    if targets.is_empty() { value != 0 } else { targets.contains(&value) }
}

/// Converts a final georeferenced distance or fill value to the output band's representation.
fn store_final(v: f64, dt: DataType) -> f64 {
    match dt {
        DataType::F64 => v,
        DataType::F32 => (v as f32) as f64,
        _ => float_to_int(v, dt),
    }
}

/// Formats one output pixel for the general georeferenced proximity paths.
#[inline]
fn format_geo_pixel(src_val: i32, dist: Option<f64>, o: &ProximityOptions, src_nodata: Option<f64>, fill: f64) -> f64 {
    if is_target_pixel(src_val, &o.values) {
        return 0.0;
    }
    if src_nodata.is_some_and(|nd| src_val as f64 == nd) {
        return store_final(fill, o.output_type);
    }
    match dist {
        Some(d) if d.is_finite() && o.max_distance.is_none_or(|m| m >= 0.0 && d <= m) => {
            if d > 0.0 {
                match o.fixed_value {
                    Some(f) => store_final(f, o.output_type),
                    None => store_final(d, o.output_type),
                }
            } else {
                0.0
            }
        }
        _ => store_final(fill, o.output_type),
    }
}

/// Exact 1D distance transform along a boolean mask with uniform spacing `step > 0`.
fn distance_1d(has_target: &[bool], step: f64) -> Vec<Option<f64>> {
    let n = has_target.len();
    let mut dist = vec![None; n];
    let mut last: Option<usize> = None;
    for (i, &t) in has_target.iter().enumerate() {
        if t {
            last = Some(i);
            dist[i] = Some(0.0);
        } else if let Some(prev) = last {
            dist[i] = Some((i - prev) as f64 * step);
        }
    }
    last = None;
    for (i, &t) in has_target.iter().enumerate().rev() {
        if t {
            last = Some(i);
        } else if let Some(next) = last {
            let d = (next - i) as f64 * step;
            if dist[i].is_none_or(|cur| d < cur) {
                dist[i] = Some(d);
            }
        }
    }
    dist
}

/// Exact separable Euclidean distance transform for georeferenced grids with orthogonal axes
/// (`gt[1]*gt[2] + gt[4]*gt[5] == 0`), covering non-square axis-aligned rasters and rotated
/// rasters. Uses the 1D lower envelope of parabolas (Felzenszwalb & Huttenlocher, 2012) along
/// rows after a two-pass vertical scan along columns.
fn proximity_orthogonal_geo(w: usize, h: usize, src: &[i32], sx: f64, sy: f64, o: &ProximityOptions, src_nodata: Option<f64>) -> Vec<f64> {
    let fill = o.nodata.unwrap_or(65535.0);
    if w == 0 || h == 0 {
        return Vec::new();
    }
    // Degenerate zero-scale axes: handle without dividing by zero.
    if sx == 0.0 && sy == 0.0 {
        let any_target = src.iter().any(|&v| is_target_pixel(v, &o.values));
        let d = any_target.then_some(0.0);
        return src.iter().map(|&v| format_geo_pixel(v, d, o, src_nodata, fill)).collect();
    }
    if sx == 0.0 {
        let row_has_target: Vec<bool> = (0..h).map(|r| src[r * w..(r + 1) * w].iter().any(|&v| is_target_pixel(v, &o.values))).collect();
        let row_dist = distance_1d(&row_has_target, sy);
        let mut out = vec![0f64; w * h];
        for (r, &d) in row_dist.iter().enumerate() {
            for c in 0..w {
                let idx = r * w + c;
                out[idx] = format_geo_pixel(src[idx], d, o, src_nodata, fill);
            }
        }
        return out;
    }
    if sy == 0.0 {
        let mut col_has_target = vec![false; w];
        for r in 0..h {
            let row = &src[r * w..(r + 1) * w];
            for (c, &v) in row.iter().enumerate() {
                if !col_has_target[c] && is_target_pixel(v, &o.values) {
                    col_has_target[c] = true;
                }
            }
        }
        let col_dist = distance_1d(&col_has_target, sx);
        let mut out = vec![0f64; w * h];
        for r in 0..h {
            for (c, &d) in col_dist.iter().enumerate() {
                let idx = r * w + c;
                out[idx] = format_geo_pixel(src[idx], d, o, src_nodata, fill);
            }
        }
        return out;
    }

    // Pass 1 (top-down): vertical pixel distance from nearest target at or above each pixel.
    let mut first_dy = vec![u32::MAX; w * h];
    let mut above = vec![u32::MAX; w];
    for r in 0..h {
        let row_src = &src[r * w..(r + 1) * w];
        let row_dy = &mut first_dy[r * w..(r + 1) * w];
        for ((&s, ab), fdy) in row_src.iter().zip(&mut above).zip(row_dy) {
            if is_target_pixel(s, &o.values) {
                *ab = r as u32;
                *fdy = 0;
            } else if *ab != u32::MAX {
                *fdy = r as u32 - *ab;
            }
        }
    }

    // Pass 2 (bottom-up): combine with nearest target below, then compute the exact 1D lower
    // envelope of scaled parabolas along each row.
    let mut below = vec![u32::MAX; w];
    let mut col_dy = vec![u32::MAX; w];
    let mut v = vec![0usize; w];
    let mut z = vec![0f64; w + 1];
    let mut out = vec![0f64; w * h];
    let ratio = sy / sx;
    let ratio_sq = ratio * ratio;

    for r in (0..h).rev() {
        let row_start = r * w;
        let row_src = &src[row_start..row_start + w];
        let row_first = &first_dy[row_start..row_start + w];
        for (((&s, &up), bl), cdy) in row_src.iter().zip(row_first).zip(&mut below).zip(&mut col_dy) {
            if is_target_pixel(s, &o.values) {
                *bl = r as u32;
                *cdy = 0;
            } else {
                let down = if *bl != u32::MAX { *bl - r as u32 } else { u32::MAX };
                *cdy = up.min(down);
            }
        }

        let mut count: usize = 0;
        for (q, &dy_q_u32) in col_dy.iter().enumerate() {
            if dy_q_u32 == u32::MAX {
                continue;
            }
            let dy_q = dy_q_u32 as f64;
            while count > 0 {
                let vk = v[count - 1];
                let dy_vk = col_dy[vk] as f64;
                let s = if dy_q_u32 == col_dy[vk] {
                    0.5 * (q + vk) as f64
                } else if ratio_sq.is_finite() {
                    let diff_sq = (dy_q - dy_vk) * (dy_q + dy_vk) * ratio_sq;
                    diff_sq / (2.0 * (q - vk) as f64) + 0.5 * (q + vk) as f64
                } else if dy_q_u32 < col_dy[vk] {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                };
                if s <= z[count - 1] {
                    count -= 1;
                } else {
                    if s.is_finite() {
                        v[count] = q;
                        z[count] = s;
                        z[count + 1] = f64::INFINITY;
                        count += 1;
                    } else {
                        z[count] = f64::INFINITY;
                    }
                    break;
                }
            }
            if count == 0 {
                v[0] = q;
                z[0] = f64::NEG_INFINITY;
                z[1] = f64::INFINITY;
                count = 1;
            }
        }

        if count == 0 {
            for c in 0..w {
                let idx = row_start + c;
                out[idx] = format_geo_pixel(src[idx], None, o, src_nodata, fill);
            }
        } else {
            let mut env = 0usize;
            for p in 0..w {
                while z[env + 1] < p as f64 {
                    env += 1;
                }
                let q = v[env];
                let d = ((p as f64 - q as f64) * sx).hypot(col_dy[q] as f64 * sy);
                let idx = row_start + p;
                out[idx] = format_geo_pixel(src[idx], Some(d), o, src_nodata, fill);
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn process_line_affine(
    src: &[i32],
    near_x: &mut [i32],
    near_y: &mut [i32],
    forward: bool,
    line: i32,
    max_dist_sq: f64,
    near_init: f64,
    prox_sq: &mut [f64],
    src_nodata: Option<f64>,
    targets: &[i32],
    gt: [f64; 6],
) {
    let n = src.len() as i32;
    let (start, end, step) = if forward { (0, n, 1) } else { (n - 1, -1, -1) };
    let (g1, g2, g4, g5) = (gt[1], gt[2], gt[4], gt[5]);
    let sq = |x1: i32, x2: i32, y1: i32, y2: i32| {
        let dx = (x1 - x2) as f64;
        let dy = (y1 - y2) as f64;
        let gx = dx * g1 + dy * g2;
        let gy = dx * g4 + dy * g5;
        gx * gx + gy * gy
    };
    let mut i = start;
    while i != end {
        let p = i as usize;
        if is_target_pixel(src[p], targets) {
            prox_sq[p] = 0.0;
            near_x[p] = i;
            near_y[p] = line;
            i += step;
            continue;
        }
        let mut near = near_init;
        if near_x[p] != -1 {
            let d = sq(near_x[p], i, near_y[p], line);
            if d < near {
                near = d;
            } else {
                near_x[p] = -1;
                near_y[p] = -1;
            }
        }
        let last = i - step;
        if i != start && near_x[last as usize] != -1 {
            let l = last as usize;
            let d = sq(near_x[l], i, near_y[l], line);
            if d < near {
                near = d;
                near_x[p] = near_x[l];
                near_y[p] = near_y[l];
            }
        }
        let tr = i + step;
        if tr != end && near_x[tr as usize] != -1 {
            let t = tr as usize;
            let d = sq(near_x[t], i, near_y[t], line);
            if d < near {
                near = d;
                near_x[p] = near_x[t];
                near_y[p] = near_y[t];
            }
        }
        if near_x[p] != -1
            && src_nodata.is_none_or(|nd| src[p] as f64 != nd)
            && near <= max_dist_sq
            && (prox_sq[p] < 0.0 || near < prox_sq[p])
        {
            prox_sq[p] = near;
        }
        i += step;
    }
}

/// Two-pass Euclidean proximity sweep using the full affine geotransform metric, used for sheared
/// (non-orthogonal) grids where distances do not separate across row and column axes.
fn proximity_affine_geo(w: usize, h: usize, src: &[i32], gt: [f64; 6], o: &ProximityOptions, src_nodata: Option<f64>) -> Vec<f64> {
    let fill = o.nodata.unwrap_or(65535.0);
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let (g1, g2, g4, g5) = (gt[1], gt[2], gt[4], gt[5]);
    let d1 = (w as f64 * g1 + h as f64 * g2).hypot(w as f64 * g4 + h as f64 * g5);
    let d2 = (w as f64 * g1 - h as f64 * g2).hypot(w as f64 * g4 - h as f64 * g5);
    let max_diag = d1.max(d2);
    let near_init = max_diag * max_diag * 2.0 + 1.0;
    let max_dist_sq = match o.max_distance {
        Some(d) if d < 0.0 || d.is_nan() => -1.0,
        Some(d) => d * d,
        None => f64::INFINITY,
    };

    let mut first = vec![-1.0f64; w * h];
    let (mut near_x, mut near_y) = (vec![-1i32; w], vec![-1i32; w]);
    let mut prox_sq = vec![-1.0f64; w];
    for line in 0..h {
        let s = &src[line * w..(line + 1) * w];
        prox_sq.fill(-1.0);
        process_line_affine(
            s,
            &mut near_x,
            &mut near_y,
            true,
            line as i32,
            max_dist_sq,
            near_init,
            &mut prox_sq,
            src_nodata,
            &o.values,
            gt,
        );
        process_line_affine(
            s,
            &mut near_x,
            &mut near_y,
            false,
            line as i32,
            max_dist_sq,
            near_init,
            &mut prox_sq,
            src_nodata,
            &o.values,
            gt,
        );
        first[line * w..(line + 1) * w].copy_from_slice(&prox_sq);
    }
    near_x.fill(-1);
    near_y.fill(-1);
    let mut out = vec![0f64; w * h];
    for line in (0..h).rev() {
        let s = &src[line * w..(line + 1) * w];
        prox_sq.copy_from_slice(&first[line * w..(line + 1) * w]);
        process_line_affine(
            s,
            &mut near_x,
            &mut near_y,
            false,
            line as i32,
            max_dist_sq,
            near_init,
            &mut prox_sq,
            src_nodata,
            &o.values,
            gt,
        );
        process_line_affine(
            s,
            &mut near_x,
            &mut near_y,
            true,
            line as i32,
            max_dist_sq,
            near_init,
            &mut prox_sq,
            src_nodata,
            &o.values,
            gt,
        );
        for (c, (&src_val, &psq)) in s.iter().zip(&prox_sq).enumerate() {
            let dist = (psq >= 0.0).then(|| psq.sqrt());
            out[line * w + c] = format_geo_pixel(src_val, dist, o, src_nodata, fill);
        }
    }
    out
}

/// Computes the distance of every pixel to the nearest target pixel, as `gdal_proximity.py`
/// does. The output has the source's size and georeferencing, and no nodata value.
///
/// In `geo_units` mode on non-square or rotated orthogonal grids (including rotated square grids),
/// an exact separable Euclidean distance transform computes true georeferenced distances across
/// both axes rather than scaling pixel distances by `|gt[1]|` alone; sheared grids use the
/// two-pass three-neighbour heuristic with the full affine metric.
pub fn proximity(ds: &RasterDataset, o: &ProximityOptions) -> Result<RasterDataset> {
    if o.band == 0 || o.band > ds.raster.bands {
        return Err(Error::InvalidArgument(format!("the raster has no band {}", o.band)));
    }
    let (w, h) = (ds.raster.cols, ds.raster.rows);
    let gt = ds.geo_transform();
    let src_nodata = if o.use_input_nodata { ds.band_nodata(o.band) } else { None };
    let src: Vec<i32> = read_ints(ds, o.band, DataType::I32).into_iter().map(|v| v as i32).collect();

    let is_square_axis_aligned = gt[2] == 0.0 && gt[4] == 0.0 && gt[1].abs() == gt[5].abs() && gt[1] != 0.0 && gt[1].is_finite();
    let out = if !o.geo_units || is_square_axis_aligned {
        // Exact GDAL 3.13.3 two-pass path for pixel units and square axis-aligned georeferenced grids.
        let dist_mult = if o.geo_units { gt[1].abs() } else { 1.0 };
        let max_dist = match o.max_distance {
            Some(d) => d / dist_mult,
            None => (w + h) as f64,
        };
        let fill = o.nodata.unwrap_or(65535.0) as f32;
        // GDAL keeps the first pass in the output band when its type is signed, in a temporary
        // Float32 band otherwise.
        let work_type = match o.output_type {
            DataType::U8 | DataType::U16 | DataType::U32 | DataType::U64 => DataType::F32,
            t => t,
        };
        let mut first = vec![0f32; w * h];
        let (mut near_x, mut near_y) = (vec![-1i32; w], vec![-1i32; w]);
        let mut prox = vec![0f32; w];
        for line in 0..h {
            let s = &src[line * w..(line + 1) * w];
            prox.iter_mut().for_each(|p| *p = -1.0);
            process_line(s, &mut near_x, &mut near_y, true, line as i32, max_dist, &mut prox, src_nodata, &o.values);
            process_line(s, &mut near_x, &mut near_y, false, line as i32, max_dist, &mut prox, src_nodata, &o.values);
            for (f, p) in first[line * w..(line + 1) * w].iter_mut().zip(&prox) {
                *f = store(*p, work_type) as f32;
            }
        }
        near_x.iter_mut().for_each(|v| *v = -1);
        near_y.iter_mut().for_each(|v| *v = -1);
        let mut out = vec![0f64; w * h];
        for line in (0..h).rev() {
            let s = &src[line * w..(line + 1) * w];
            prox.copy_from_slice(&first[line * w..(line + 1) * w]);
            process_line(s, &mut near_x, &mut near_y, false, line as i32, max_dist, &mut prox, src_nodata, &o.values);
            process_line(s, &mut near_x, &mut near_y, true, line as i32, max_dist, &mut prox, src_nodata, &o.values);
            for (dst, p) in out[line * w..(line + 1) * w].iter_mut().zip(&prox) {
                let v = if *p < 0.0 {
                    fill
                } else if *p > 0.0 {
                    match o.fixed_value {
                        Some(f) => f as f32,
                        None => *p * dist_mult as f32,
                    }
                } else {
                    *p
                };
                *dst = store(v, o.output_type);
            }
        }
        out
    } else {
        let (g1, g2, g4, g5) = (gt[1], gt[2], gt[4], gt[5]);
        let sx = g1.hypot(g4);
        let sy = g2.hypot(g5);
        if !(sx.is_finite() && sy.is_finite()) {
            return Err(Error::InvalidArgument("geotransform contains non-finite values".into()));
        }
        let dot = g1 * g2 + g4 * g5;
        if dot.abs() <= 1e-12 * sx * sy {
            proximity_orthogonal_geo(w, h, &src, sx, sy, o, src_nodata)
        } else {
            proximity_affine_geo(w, h, &src, gt, o, src_nodata)
        }
    };
    if ds.affine.is_none() && ds.raster.cell_size_x > 0.0 && ds.raster.cell_size_y > 0.0 {
        Ok(build_raster(Grid::of(&ds.raster), vec![out], o.output_type, None, &ds.crs(), |v, _| v)?.unreferenced_as(ds))
    } else {
        let data = super::bands_data(&[out], w * h, o.output_type, |v, _| v);
        let mut derived = super::derived(ds, data, 1)?;
        derived.raster.nodata = super::default_nodata(o.output_type);
        Ok(derived)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ds_with_gt(values: Vec<f64>, w: usize, h: usize, geo_transform: [f64; 6], nodata: Option<f64>) -> RasterDataset {
        let cfg = crate::RasterConfig {
            cols: w,
            rows: h,
            bands: 1,
            data_type: DataType::U8,
            nodata: nodata.unwrap_or(0.0),
            ..Default::default()
        };
        let mut r = RasterDataset::new(crate::Raster::from_data(cfg, values).unwrap(), nodata.is_some());
        r.set_geo_transform(geo_transform);
        r
    }

    fn ds(values: Vec<f64>, w: usize, h: usize) -> RasterDataset {
        ds_with_gt(values, w, h, [0.0, 10.0, 0.0, h as f64 * 10.0, 0.0, -10.0], None)
    }

    fn brute_force_geo(values: &[f64], w: usize, h: usize, gt: [f64; 6]) -> Vec<f64> {
        let targets: Vec<(usize, usize)> =
            (0..h).flat_map(|r| (0..w).filter_map(move |c| (values[r * w + c] != 0.0).then_some((c, r)))).collect();
        let mut out = vec![f64::INFINITY; w * h];
        for r in 0..h {
            for c in 0..w {
                let mut best = f64::INFINITY;
                for &(tc, tr) in &targets {
                    let dx = c as f64 - tc as f64;
                    let dy = r as f64 - tr as f64;
                    let gx = dx * gt[1] + dy * gt[2];
                    let gy = dx * gt[4] + dy * gt[5];
                    best = best.min(gx.hypot(gy));
                }
                out[r * w + c] = best;
            }
        }
        out
    }

    #[test]
    fn distances() {
        let mut v = vec![0.0; 25];
        v[12] = 1.0;
        let src = ds(v, 5, 5);
        let out = proximity(&src, &ProximityOptions::default()).unwrap();
        assert_eq!(out.raster.get(0, 2, 2), 0.0);
        assert_eq!(out.raster.get(0, 2, 4), 2.0);
        assert!((out.raster.get(0, 0, 0) - 8f64.sqrt()).abs() < 1e-6);
        assert_eq!(out.nodata(), None);
        let geo =
            proximity(&src, &ProximityOptions { geo_units: true, max_distance: Some(15.0), nodata: Some(-1.0), ..Default::default() })
                .unwrap();
        assert_eq!(geo.raster.get(0, 2, 3), 10.0);
        assert_eq!(geo.raster.get(0, 0, 0), -1.0);
        let fixed = proximity(&src, &ProximityOptions { fixed_value: Some(5.0), output_type: DataType::U8, ..Default::default() }).unwrap();
        assert_eq!(fixed.raster.get(0, 0, 0), 5.0);
        assert_eq!(fixed.raster.get(0, 2, 2), 0.0);
        let none = proximity(&src, &ProximityOptions { values: parse_values("7,8"), ..Default::default() }).unwrap();
        assert_eq!(none.raster.get(0, 2, 2), 65535.0);
    }

    #[test]
    fn non_square_geo_distances_match_exact_euclidean() {
        // Multi-target grids across several aspect ratios: exact match against brute-force Euclidean.
        let (w, h) = (17, 13);
        let mut v = vec![0.0; w * h];
        for (r, c) in [(0, 1), (2, 14), (5, 7), (6, 2), (11, 10), (12, 16)] {
            v[r * w + c] = 1.0;
        }
        for (dx, dy) in [(10.0, 20.0), (20.0, 10.0), (5.0, 50.0), (50.0, 5.0)] {
            let gt = [100.0, dx, 0.0, 1000.0, 0.0, -dy];
            let src = ds_with_gt(v.clone(), w, h, gt, None);
            let expected = brute_force_geo(&v, w, h, gt);

            let out_f32 = proximity(&src, &ProximityOptions { geo_units: true, ..Default::default() }).unwrap();
            let out_f64 = proximity(&src, &ProximityOptions { geo_units: true, output_type: DataType::F64, ..Default::default() }).unwrap();
            for r in 0..h {
                for c in 0..w {
                    let want = expected[r * w + c];
                    assert_eq!(out_f32.raster.get(0, r as isize, c as isize), (want as f32) as f64, "f32 ({dx}x{dy}) at ({r},{c})");
                    assert!((out_f64.raster.get(0, r as isize, c as isize) - want).abs() <= 1e-12, "f64 ({dx}x{dy}) at ({r},{c})");
                }
            }

            // PIXEL mode ignores the non-square pixel spacing.
            let out_px = proximity(&src, &ProximityOptions::default()).unwrap();
            let expected_px = brute_force_geo(&v, w, h, [0.0, 1.0, 0.0, 0.0, 0.0, -1.0]);
            assert!((out_px.raster.get(0, 2, 1) - expected_px[2 * w + 1]).abs() < 1e-5);
        }

        // Nearest target can change in GEO mode vs PIXEL mode on non-square pixels:
        // At (2, 0), target A at (2, 3) is 3 cols = 30 m away; target B at (0, 0) is 2 rows = 40 m away.
        let mut two = vec![0.0; 25];
        two[2 * 5 + 3] = 1.0;
        two[0] = 1.0;
        let src = ds_with_gt(two, 5, 5, [0.0, 10.0, 0.0, 100.0, 0.0, -20.0], None);
        let px = proximity(&src, &ProximityOptions::default()).unwrap();
        let geo = proximity(&src, &ProximityOptions { geo_units: true, ..Default::default() }).unwrap();
        assert_eq!(px.raster.get(0, 2, 0), 2.0);
        assert_eq!(geo.raster.get(0, 2, 0), 30.0);
    }

    #[test]
    fn non_square_geo_options_and_types() {
        let mut v = vec![0.0; 25];
        v[2 * 5 + 2] = 1.0; // target
        v[2 * 5 + 3] = 9.0; // input nodata pixel adjacent horizontally (10 m)
        let src = ds_with_gt(v, 5, 5, [0.0, 10.0, 0.0, 100.0, 0.0, -20.0], Some(9.0));

        // max_distance = 20 m: (2, 1) is 10 m, (3, 2) is 20 m (included), (3, 3) is 22.36 m (excluded).
        let clipped = proximity(
            &src,
            &ProximityOptions {
                values: vec![1],
                geo_units: true,
                max_distance: Some(20.0),
                nodata: Some(-5.0),
                use_input_nodata: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(clipped.raster.get(0, 2, 2), 0.0);
        assert_eq!(clipped.raster.get(0, 2, 1), 10.0);
        assert_eq!(clipped.raster.get(0, 3, 2), 20.0);
        assert_eq!(clipped.raster.get(0, 2, 3), -5.0);
        assert_eq!(clipped.raster.get(0, 3, 3), -5.0);

        // fixed_value applies only to non-target pixels within max_distance.
        let fixed = proximity(
            &src,
            &ProximityOptions {
                values: vec![1],
                geo_units: true,
                max_distance: Some(20.0),
                nodata: Some(0.0),
                fixed_value: Some(7.0),
                output_type: DataType::U16,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fixed.raster.get(0, 2, 2), 0.0);
        assert_eq!(fixed.raster.get(0, 2, 1), 7.0);
        assert_eq!(fixed.raster.get(0, 3, 2), 7.0);
        assert_eq!(fixed.raster.get(0, 3, 3), 0.0);

        // Signed integer output (I16) rounds accurate georeferenced distances without premature truncation.
        let i16_out =
            proximity(&src, &ProximityOptions { values: vec![1], geo_units: true, output_type: DataType::I16, ..Default::default() })
                .unwrap();
        assert_eq!(i16_out.raster.get(0, 3, 2), 20.0);
        assert_eq!(i16_out.raster.get(0, 3, 3), 22.0); // hypot(10, 20) = 22.36 -> 22
        assert_eq!(i16_out.raster.get(0, 0, 0), 45.0); // hypot(20, 40) = 44.72 -> 45

        // No targets -> every pixel gets nodata fill.
        let empty =
            proximity(&src, &ProximityOptions { values: vec![99], geo_units: true, nodata: Some(-1.0), ..Default::default() }).unwrap();
        assert_eq!(empty.raster.get(0, 2, 2), -1.0);

        // Zero and negative max_distance keep target at 0 and fill all non-targets uniformly on
        // both square and non-square grids.
        let src_sq = ds_with_gt(vec![0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0], 3, 3, [0.0, 10.0, 0.0, 30.0, 0.0, -10.0], None);
        for md in [0.0, -10.0] {
            let zero_md = proximity(
                &src,
                &ProximityOptions { values: vec![1], geo_units: true, max_distance: Some(md), nodata: Some(-2.0), ..Default::default() },
            )
            .unwrap();
            assert_eq!(zero_md.raster.get(0, 2, 2), 0.0);
            assert_eq!(zero_md.raster.get(0, 2, 1), -2.0);
            let sq_md = proximity(
                &src_sq,
                &ProximityOptions { values: vec![1], geo_units: true, max_distance: Some(md), nodata: Some(-2.0), ..Default::default() },
            )
            .unwrap();
            assert_eq!(sq_md.raster.get(0, 1, 1), 0.0);
            assert_eq!(sq_md.raster.get(0, 1, 0), -2.0);
        }
    }

    #[test]
    fn rotated_sheared_and_degenerate_geo_distances() {
        // Rotated 30° with non-square 10 m x 20 m pixels (orthogonal basis vectors -> exact).
        let (w, h) = (9, 7);
        let mut v = vec![0.0; w * h];
        v[2 * w + 3] = 1.0;
        v[5 * w + 7] = 1.0;
        let theta = std::f64::consts::FRAC_PI_6;
        let gt_rot = [0.0, 10.0 * theta.cos(), 20.0 * theta.sin(), 0.0, 10.0 * theta.sin(), -20.0 * theta.cos()];
        let src_rot = ds_with_gt(v.clone(), w, h, gt_rot, Some(-99.0));
        let expected_rot = brute_force_geo(&v, w, h, gt_rot);
        let out_rot = proximity(&src_rot, &ProximityOptions { geo_units: true, ..Default::default() }).unwrap();
        assert_eq!(out_rot.geo_transform(), gt_rot);
        assert_eq!(out_rot.nodata(), None);
        assert_eq!(out_rot.raster.nodata, -9999.0);
        for r in 0..h {
            for c in 0..w {
                let got = out_rot.raster.get(0, r as isize, c as isize);
                let want = expected_rot[r * w + c];
                let tol = 1e-6_f64.max(1e-5 * want.abs());
                assert!((got - want).abs() <= tol, "rotated at ({r},{c}): got {got}, want {want}");
            }
        }

        // PIXEL mode on a rotated raster computes pixel-grid distances while keeping the affine geotransform.
        let out_rot_px = proximity(&src_rot, &ProximityOptions::default()).unwrap();
        let expected_rot_px = brute_force_geo(&v, w, h, [0.0, 1.0, 0.0, 0.0, 0.0, -1.0]);
        assert_eq!(out_rot_px.geo_transform(), gt_rot);
        assert_eq!(out_rot_px.nodata(), None);
        assert_eq!(out_rot_px.raster.nodata, -9999.0);
        for r in 0..h {
            for c in 0..w {
                let got = out_rot_px.raster.get(0, r as isize, c as isize);
                let want = expected_rot_px[r * w + c];
                let tol = 1e-6_f64.max(1e-5 * want.abs());
                assert!((got - want).abs() <= tol, "rotated pixel mode at ({r},{c}): got {got}, want {want}");
            }
        }

        // Sheared grid with a single target: exact affine displacement d = hypot(dx*g1 + dy*g2, dx*g4 + dy*g5).
        let mut single = vec![0.0; 25];
        single[2 * 5 + 2] = 1.0;
        let gt_shear = [0.0, 10.0, 5.0, 100.0, 0.0, -20.0];
        let src_shear = ds_with_gt(single.clone(), 5, 5, gt_shear, None);
        let expected_shear = brute_force_geo(&single, 5, 5, gt_shear);
        let out_shear = proximity(&src_shear, &ProximityOptions { geo_units: true, ..Default::default() }).unwrap();
        for r in 0..5usize {
            for c in 0..5usize {
                assert_eq!(
                    out_shear.raster.get(0, r as isize, c as isize),
                    (expected_shear[r * 5 + c] as f32) as f64,
                    "sheared at ({r},{c})"
                );
            }
        }

        // Degenerate zero-scale geotransforms do not divide by zero or produce NaN/Inf.
        for gt in [[0.0, 0.0, 0.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 100.0, 0.0, -20.0], [0.0, 10.0, 0.0, 0.0, 0.0, 0.0]] {
            let src_deg = ds_with_gt(single.clone(), 5, 5, gt, None);
            let out_deg = proximity(
                &src_deg,
                &ProximityOptions { geo_units: true, max_distance: Some(25.0), nodata: Some(-1.0), ..Default::default() },
            )
            .unwrap();
            for r in 0..5 {
                for c in 0..5 {
                    assert!(out_deg.raster.get(0, r, c).is_finite());
                }
            }
        }

        // Extreme aspect ratios where (sy / sx)^2 overflows f64 do not leave stale envelope bounds.
        let mut multi = vec![0.0; 25];
        multi[0] = 1.0;
        multi[2 * 5 + 1] = 1.0;
        multi[4 * 5 + 4] = 1.0;
        let src_extreme = ds_with_gt(multi, 5, 5, [0.0, 1e-100, 0.0, 5e100, 0.0, -1e100], None);
        let out_extreme =
            proximity(&src_extreme, &ProximityOptions { geo_units: true, output_type: DataType::F64, ..Default::default() }).unwrap();
        assert_eq!(out_extreme.raster.get(0, 0, 0), 0.0);
        assert_eq!(out_extreme.raster.get(0, 2, 1), 0.0);
        assert_eq!(out_extreme.raster.get(0, 0, 1), 1e-100);
        assert_eq!(out_extreme.raster.get(0, 1, 0), 1e100);
    }
}
