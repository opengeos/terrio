// SPDX-FileCopyrightText: Copyright (c) 2003, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2008-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2025, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.12.2 (checked against v3.13.3):
//     frmts/vrt/vrtfilters.cpp
//     apps/gdalalg_raster_neighbors.cpp

//! Focal statistics and convolution kernels: an equivalent of `gdal raster neighbors` (GDAL 3.12).
//!
//! Each output band is one kernel applied to one input band (every band by default, or the one
//! selected), in GDAL's order: for each input band, each kernel. Values are combined as GDAL's
//! `VRTKernelFilteredSource` combines them (the VRT kernel sources of [`super::vrt`] share this
//! implementation): source values are read as `Float32`, each neighbour is weighted by its kernel
//! coefficient, nodata and NaN neighbours (with a nodata value) and zero coefficients are left
//! out, and pixels equal to the nodata value stay nodata. Past the edges of the raster, the edge
//! pixels are repeated. Results are `Float32` values, converted to the output type as GDAL's
//! `GDALCopyWords` converts them.
//!
//! Built-in kernels are GDAL's: `u` and `v` (horizontal and vertical derivatives, halved),
//! `edge1`, `edge2`, `sharpen`, `gaussian` (3x3 or 5x5, normalized), `unsharp-masking` (5x5) and
//! `equal` (any odd size); explicit matrices are written `[[a,b,c],[d,e,f],[g,h,i]]`, row by row.

use super::Grid;
use super::window::avx2_rows;
use crate::raster::DataType;
use crate::raster::RasterData;
use crate::{Error, LazyRaster, RasterDataset, Result, Window, WindowOptions};

/// How the weighted neighbours of a pixel are combined (`--method`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeighborMethod {
    /// The sum of the weighted values (the default for kernels whose coefficients sum to 0).
    Sum,
    /// The weighted mean: the sum divided by the sum of the coefficients of the valid
    /// neighbours (the default for other kernels).
    Mean,
    /// The smallest weighted value.
    Min,
    /// The largest weighted value.
    Max,
    /// The population standard deviation of the weighted values.
    StdDev,
    /// The median of the weighted values (the mean of the two middle ones for an even count).
    Median,
    /// The most frequent weighted value (the first to reach the highest count on ties).
    Mode,
}

impl NeighborMethod {
    /// Parses a method name as GDAL names it: `sum`, `mean`, `min`, `max`, `stddev`, `median`
    /// or `mode`.
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "sum" => Self::Sum,
            "mean" => Self::Mean,
            "min" => Self::Min,
            "max" => Self::Max,
            "stddev" => Self::StdDev,
            "median" => Self::Median,
            "mode" => Self::Mode,
            _ => return Err(Error::InvalidArgument(format!("unknown method '{s}': sum, mean, min, max, stddev, median or mode"))),
        })
    }

    /// The function of a VRT kernel source (`<Function>`): `None` for sums and means.
    pub(crate) fn function(self) -> Option<Self> {
        (!matches!(self, Self::Sum | Self::Mean)).then_some(self)
    }
}

/// The output nodata tag (`--nodata`). Finite source nodata samples keep the
/// source value; changing or removing this tag does not rewrite those samples.
/// NaN nodata centres follow GDAL's neighborhood interpolation behavior.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum NeighborsNodata {
    /// The input band's nodata value, when it has one (the default).
    #[default]
    Source,
    /// No nodata value (`--nodata none`).
    None,
    /// This value.
    Value(f64),
}

impl NeighborsNodata {
    /// Parse the CLI/Python/JavaScript string form: a number, nan, inf, -inf or none.
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "none" => Self::None,
            "nan" => Self::Value(f64::NAN),
            "inf" => Self::Value(f64::INFINITY),
            "-inf" => Self::Value(f64::NEG_INFINITY),
            value => Self::Value(value.parse().map_err(|_| Error::InvalidArgument(format!("invalid nodata value '{s}'")))?),
        })
    }
}

/// Options for [`neighbors`], named after `gdal raster neighbors`'.
#[derive(Debug, Clone)]
pub struct NeighborsOptions {
    /// The band to filter, from 1; `None` filters every band (`-b`).
    pub band: Option<usize>,
    /// The kernels (`--kernel`, at least one): `u`, `v`, `edge1`, `edge2`, `sharpen`,
    /// `gaussian`, `unsharp-masking`, `equal`, or a matrix such as `[[1,0,1],[0,1,0],[1,0,1]]`.
    pub kernels: Vec<String>,
    /// The methods (`--method`): none for each kernel's default, one for every kernel, or one per
    /// kernel.
    pub methods: Vec<NeighborMethod>,
    /// The kernel size (`--size`, odd, 3 to 99); `None` for each kernel's default (3, or 5 for
    /// `unsharp-masking`, or the matrix's).
    pub size: Option<usize>,
    /// The output data type (`--ot`, `Float64` by default).
    pub output_type: DataType,
    /// The output nodata value.
    pub nodata: NeighborsNodata,
}

impl Default for NeighborsOptions {
    fn default() -> Self {
        Self {
            band: None,
            kernels: vec!["equal".into()],
            methods: Vec::new(),
            size: None,
            output_type: DataType::F64,
            nodata: NeighborsNodata::Source,
        }
    }
}

/// A square kernel and how its weighted values are combined.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Kernel {
    /// The width and height (odd).
    pub size: usize,
    /// `size * size` coefficients row by row, or `size` for a separable kernel (applied
    /// vertically, then horizontally).
    pub coefs: Vec<f64>,
    /// Whether sums are divided by the sum of the coefficients of the valid neighbours.
    pub normalized: bool,
    /// The function combining the weighted values (min, max, stddev, median, mode) instead of
    /// summing them.
    pub function: Option<NeighborMethod>,
}

/// GDAL's built-in kernels (`gdalalg_raster_neighbors.cpp`): size and integer coefficients.
fn builtin(name: &str) -> Option<(usize, &'static [i32])> {
    #[rustfmt::skip]
    const TABLE: &[(&str, usize, &[i32])] = &[
        ("u", 3, &[0, 0, 0, -1, 0, 1, 0, 0, 0]),
        ("v", 3, &[0, -1, 0, 0, 0, 0, 0, 1, 0]),
        ("edge1", 3, &[0, -1, 0, -1, 4, -1, 0, -1, 0]),
        ("edge2", 3, &[-1, -1, -1, -1, 8, -1, -1, -1, -1]),
        ("sharpen", 3, &[0, -1, 0, -1, 5, -1, 0, -1, 0]),
        ("gaussian-3x3", 3, &[1, 2, 1, 2, 4, 2, 1, 2, 1]),
        ("gaussian-5x5", 5, &[
            1, 4, 6, 4, 1,
            4, 16, 24, 16, 4,
            6, 24, 36, 24, 6,
            4, 16, 24, 16, 4,
            1, 4, 6, 4, 1,
        ]),
        ("unsharp-masking-5x5", 5, &[
            1, 4, 6, 4, 1,
            4, 16, 24, 16, 4,
            6, 24, -476, 24, 6,
            4, 16, 24, 16, 4,
            1, 4, 6, 4, 1,
        ]),
    ];
    TABLE.iter().find(|(n, _, _)| *n == name).map(|(_, s, c)| (*s, *c))
}

/// The coefficients of a built-in kernel: divided by their sum (`normalize`), or multiplied by
/// `weight` (GDAL's `GetKernelDef`).
fn builtin_coefs(name: &str, normalize: bool, weight: f64) -> (usize, Vec<f64>) {
    let (size, values) = builtin(name).expect("a built-in kernel");
    let sum: i32 = values.iter().sum();
    let w = if normalize { 1.0 / (sum as f64 + f64::MIN_POSITIVE) } else { weight };
    (size, values.iter().map(|v| *v as f64 * w).collect())
}

const NAMES: [&str; 8] = ["u", "v", "equal", "edge1", "edge2", "sharpen", "gaussian", "unsharp-masking"];

/// The values of a matrix kernel (`[[a,b],[c,d]]`), split on brackets, commas and spaces as GDAL
/// splits them.
fn matrix_values(kernel: &str) -> Result<Vec<f64>> {
    let values = kernel
        .split(['[', ']', ',', ' '])
        .filter(|t| !t.is_empty())
        .map(|t| t.parse::<f64>().map_err(|_| Error::InvalidArgument("non-numeric value found in the kernel".into())))
        .collect::<Result<Vec<_>>>()?;
    let side = ((values.len() as f64).sqrt() + 0.5) as usize;
    if values.len() % 2 != 1 || side * side != values.len() {
        return Err(Error::InvalidArgument("the number of values of a kernel matrix must be an odd square number".into()));
    }
    if values.iter().any(|v| !v.is_finite()) {
        return Err(Error::InvalidArgument("kernel coefficients must be finite".into()));
    }
    Ok(values)
}

/// The kernels of `o`, as GDAL builds them (`GDALRasterNeighborsAlgorithm::RunStep`).
pub(crate) fn kernels(o: &NeighborsOptions) -> Result<Vec<Kernel>> {
    if o.kernels.is_empty() {
        return Err(Error::InvalidArgument("at least one kernel is needed".into()));
    }
    if o.methods.len() > 1 && o.methods.len() != o.kernels.len() {
        return Err(Error::InvalidArgument("give one method, or exactly one per kernel".into()));
    }
    if let Some(size) = o.size
        && (!(3..=99).contains(&size) || size % 2 != 1)
    {
        return Err(Error::InvalidArgument("the kernel size must be an odd number from 3 to 99".into()));
    }
    let mut matrices = Vec::with_capacity(o.kernels.len());
    for k in &o.kernels {
        let k = k.trim();
        if k.starts_with('[') && k.ends_with(']') {
            matrices.push(Some(matrix_values(k)?));
        } else if NAMES.contains(&k) {
            matrices.push(None);
        } else {
            return Err(Error::InvalidArgument(format!(
                "unknown kernel '{k}': {} or a matrix [[v00,v10,...],...,[v0N,...,vNN]]",
                NAMES.join(", ")
            )));
        }
    }
    if let Some(size) = o.size {
        for (k, m) in o.kernels.iter().zip(&matrices) {
            let k = k.trim();
            let ok = match (k, m) {
                (_, Some(m)) => ((m.len() as f64).sqrt() + 0.5) as usize == size,
                ("gaussian", _) => size == 3 || size == 5,
                ("unsharp-masking", _) => size == 5,
                ("equal", _) => true,
                _ => size == 3,
            };
            if !ok {
                return Err(Error::InvalidArgument(format!("size {size} is not supported for kernel '{k}'")));
            }
        }
    }
    let zero_sum: Vec<bool> = matrices.iter().map(|m| m.as_ref().is_some_and(|m| m.iter().sum::<f64>().abs() < 1e-10)).collect();
    let methods: Vec<NeighborMethod> = match o.methods.as_slice() {
        [] => o
            .kernels
            .iter()
            .zip(&zero_sum)
            .map(|(k, z)| if *z || matches!(k.trim(), "u" | "v" | "edge1" | "edge2") { NeighborMethod::Sum } else { NeighborMethod::Mean })
            .collect(),
        [m] => vec![*m; o.kernels.len()],
        m => m.to_vec(),
    };
    for (zero, method) in zero_sum.iter().zip(&methods) {
        if *zero && *method == NeighborMethod::Mean {
            return Err(Error::InvalidArgument(
                "method 'mean' is not allowed for a kernel whose coefficients sum to zero: use 'sum'".into(),
            ));
        }
    }
    o.kernels
        .iter()
        .zip(matrices)
        .zip(methods)
        .map(|((k, m), method)| {
            let k = k.trim();
            let (size, coefs) = match (k, m) {
                (_, Some(m)) => (((m.len() as f64).sqrt() + 0.5) as usize, m),
                ("edge1" | "edge2" | "sharpen", _) => builtin_coefs(k, false, 1.0),
                ("u" | "v", _) => builtin_coefs(k, false, 0.5),
                ("equal", _) => {
                    let size = o.size.unwrap_or(3);
                    let n = size * size;
                    let w = if method == NeighborMethod::Mean { 1.0 / (n as f64 + f64::MIN_POSITIVE) } else { 1.0 };
                    (size, vec![w; n])
                }
                ("gaussian", _) => builtin_coefs(if o.size == Some(5) { "gaussian-5x5" } else { "gaussian-3x3" }, true, 0.0),
                _ => builtin_coefs("unsharp-masking-5x5", true, 0.0),
            };
            Ok(Kernel { size, coefs, normalized: method != NeighborMethod::Sum, function: method.function() })
        })
        .collect()
}

/// Applies a kernel to a `width` x `height` grid of `Float32` values, as GDAL's
/// `VRTKernelFilteredSource::FilterData` does, past its edges repeating the edge values.
/// `nodata` is the source nodata value (as `Float32`).
///
/// Away from the edges, rows are computed whole ([`taps_row`]), and the windows holding nodata or
/// NaN (with a nodata value) recomputed with [`pixel_value`]: the same values, as each pixel's
/// arithmetic keeps its order. Medians over more than 24 taps, modes over more than 121, rows
/// reaching speckled nodata ([`super::window::is_dense`]) and, in a pass across columns, grids
/// narrower than the kernel are computed one pixel at a time.
// Arithmetic and axis ordering follow GDAL's VRTKernelFilteredSource::FilterData
// (frmts/vrt/vrtfilters.cpp, MIT; attribution in NOTICE).
pub(crate) fn filter(input: &[f32], width: usize, height: usize, k: &Kernel, nodata: Option<f32>) -> Vec<f32> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let mut input = std::borrow::Cow::Borrowed(input);
    for axis in 0..if separable(k) { 2 } else { 1 } {
        let pass = Pass::new(&input, width, height, k, nodata, axis);
        let median = uniform_positive_median_coef(&pass);
        if let Some(c) = median.filter(|_| k.size > 3)
            && let Some(output) = filter_median_tiled(&pass, c)
        {
            input = std::borrow::Cow::Owned(output);
            continue;
        }
        // A 3x3 median's rows go through sorted columns ([`median3x3_row`]), its windows with NaN
        // one pixel at a time, as windows with nodata go; without nodata, only while NaN is rare:
        // else the rows that keep NaN in their windows are quicker (measured).
        let median3 = median.filter(|_| {
            k.size == 3
                && (nodata.is_some() || {
                    let counts = sampled_counts(&pass);
                    (counts.nan as u64) * 32 <= counts.samples as u64
                })
        });
        let (src, ry, rx) = (pass.src, pass.ry, pass.rx);
        // Ranks and counts grow with the square of the taps: past these, one pixel at a time is
        // faster (measured; a full 5x5 median already is).
        let rows = match k.function {
            Some(NeighborMethod::Median) => pass.taps.len() <= 24,
            Some(NeighborMethod::Mode) => pass.taps.len() <= 121,
            _ => true,
        };
        // Each row's runs of the values a window leaves out (or a 3x3 median's rows cannot sort).
        let runs: Vec<Vec<(usize, usize)>> = match nodata {
            Some(nd) if rows => crate::par::map_range(height, |y| {
                super::window::dirty_runs(&src[y * width..(y + 1) * width], |v: f32| v == nd || v.is_nan())
            }),
            None if median3.is_some() => {
                crate::par::map_range(height, |y| super::window::dirty_runs(&src[y * width..(y + 1) * width], f32::is_nan))
            }
            _ => Vec::new(),
        };
        let mut output = vec![0f32; width * height];
        crate::par::chunks_mut(&mut output, width.max(1), |y, row| {
            let mut scratch = Scratch::default();
            let mut pixel = |x: usize| pixel_value(&pass, x, y, &mut scratch);
            // Rows of speckled nodata go one pixel at a time (`window::dirty_runs`).
            let dense = || runs[y - ry..=y + ry].iter().any(|r| super::window::is_dense(r, width));
            if rows && y >= ry && y + ry < height && width > 2 * rx && (runs.is_empty() || !dense()) {
                match median3 {
                    Some(c) => median3x3_row(src, width, y, c, &mut row[rx..width - rx]),
                    None => taps_row(&pass, y, &mut row[rx..width - rx]),
                }
                let windows = match runs.is_empty() {
                    true => Vec::new(),
                    false => super::window::dirty_windows(runs[y - ry..=y + ry].iter().map(|r| &r[..]), rx, width),
                };
                // The edge columns, then the windows with nodata.
                for (from, to) in [(0, rx), (width - rx, width)].into_iter().chain(windows) {
                    for (x, v) in row.iter_mut().enumerate().take(to).skip(from) {
                        *v = pixel(x);
                    }
                }
            } else {
                for (x, v) in row.iter_mut().enumerate() {
                    *v = pixel(x);
                }
            }
        });
        input = std::borrow::Cow::Owned(output);
    }
    input.into_owned()
}

/// Whether `k` is applied as two passes, down columns then along rows. A 1x1 kernel is a full
/// kernel applied once (GDAL 3.13.3), not two separable passes.
fn separable(k: &Kernel) -> bool {
    k.coefs.len() == k.size && k.size != 1
}

/// One pass of [`filter`] over `src`: the whole window, or a separable kernel's column (`axis` 0)
/// or row (`axis` 1).
struct Pass<'a> {
    src: &'a [f32],
    width: usize,
    height: usize,
    k: &'a Kernel,
    nodata: Option<f32>,
    separable: bool,
    axis: usize,
    /// The window's reach above and below a pixel, and to each side.
    ry: usize,
    rx: usize,
    /// The taps `(dy, dx, coefficient)` in the order a pixel visits them, zeros left out.
    taps: Vec<(isize, isize, f64)>,
}

impl<'a> Pass<'a> {
    fn new(src: &'a [f32], width: usize, height: usize, k: &'a Kernel, nodata: Option<f32>, axis: usize) -> Self {
        let separable = separable(k);
        let radius = (k.size / 2) as isize;
        let (ry, rx) = match (separable, axis) {
            (false, _) => (radius, radius),
            (true, 0) => (radius, 0),
            _ => (0, radius),
        };
        let taps = (-ry..=ry)
            .flat_map(|dy| (-rx..=rx).map(move |dx| (dy, dx)))
            .enumerate()
            .map(|(i, (dy, dx))| (dy, dx, if separable { k.coefs[(dy + dx + radius) as usize] } else { k.coefs[i] }))
            .filter(|t| t.2 != 0.0)
            .collect();
        Pass { src, width, height, k, nodata, separable, axis, ry: ry as usize, rx: rx as usize, taps }
    }
}

/// The buffers of [`pixel_value`], kept from one pixel to the next.
#[derive(Default)]
struct Scratch {
    values: Vec<f64>,
    counts: std::collections::HashMap<u64, usize>,
}

/// The filtered value of pixel `(x, y)` in a [`Pass`] of [`filter`].
fn pixel_value(pass: &Pass<'_>, x: usize, y: usize, scratch: &mut Scratch) -> f32 {
    let Pass { src, width, height, k, nodata, separable, axis, .. } = *pass;
    let radius = (k.size / 2) as isize;
    let Scratch { values, counts } = scratch;
    let center = src[y * width + x];
    if nodata == Some(center) {
        return center;
    }
    let (rows, cols) = match (separable, axis) {
        (false, _) => (-radius..=radius, -radius..=radius),
        (true, 0) => (-radius..=radius, 0..=0),
        _ => (0..=0, -radius..=radius),
    };
    let (mut sum, mut weight, mut valid) = (0.0f64, 0.0f64, 0usize);
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut mean, mut m2) = (0.0f64, 0.0f64);
    let (mut mode, mut best) = (f64::NAN, 0usize);
    values.clear();
    if !counts.is_empty() {
        counts.clear();
    }
    let mut i = 0;
    for dy in rows {
        for dx in cols.clone() {
            let c = if separable { k.coefs[(dy + dx + radius) as usize] } else { k.coefs[i] };
            i += 1;
            let yy = (y as isize + dy).clamp(0, height as isize - 1) as usize;
            let xx = (x as isize + dx).clamp(0, width as isize - 1) as usize;
            let v = src[yy * width + xx];
            if nodata.is_some() && (nodata == Some(v) || v.is_nan()) {
                continue;
            }
            if c == 0.0 {
                continue;
            }
            let v = f64::from(v) * c;
            valid += 1;
            match k.function {
                Some(NeighborMethod::Max) => max = max.max(v),
                Some(NeighborMethod::Min) => min = min.min(v),
                Some(NeighborMethod::StdDev) => {
                    let delta = v - mean;
                    mean += delta / valid as f64;
                    m2 += delta * (v - mean);
                }
                Some(NeighborMethod::Median) => values.push(v),
                Some(NeighborMethod::Mode) => {
                    // GDAL counts values in a std::map: equal values (0 and -0
                    // too, merged by adding 0) share a count, and the first to
                    // exceed the best wins.
                    let n = if v.is_nan() {
                        // Preserve the VRT counter: NaNs compare equal to no sample.
                        0
                    } else {
                        let count = counts.entry((v + 0.0).to_bits()).or_insert(0);
                        *count += 1;
                        *count
                    };
                    if n > best {
                        best = n;
                        mode = v;
                    }
                }
                _ => {
                    sum += v;
                    weight += c;
                }
            }
        }
    }
    let empty = nodata.unwrap_or(0.0);
    if valid == 0 && k.function.is_some() {
        return empty;
    }
    match k.function {
        Some(NeighborMethod::Max) => max as f32,
        Some(NeighborMethod::Min) => min as f32,
        Some(NeighborMethod::Mode) => mode as f32,
        Some(NeighborMethod::StdDev) => (m2 / valid as f64).sqrt() as f32,
        Some(_) => median_of(values) as f32,
        None if !k.normalized => sum as f32,
        None if valid == 0 || weight == 0.0 => empty,
        None => (sum / weight) as f32,
    }
}

/// The median of `values` (not empty) in `f64::total_cmp`'s order, the mean of the two middle
/// values for an even count: what sorting them gives, found in linear time (values that compare
/// equal have the same bits).
fn median_of(values: &mut [f64]) -> f64 {
    let n = values.len();
    let (below, mid, _) = values.select_nth_unstable_by(n / 2, f64::total_cmp);
    let mid = *mid;
    if n % 2 == 1 { mid } else { (below.iter().copied().max_by(f64::total_cmp).unwrap_or(mid) + mid) / 2.0 }
}

avx2_rows! {
    /// [`pixel_value`] for the pixels `rx..width - rx` of row `y` (`out`), whose windows are inside
    /// the grid and hold no nodata: sums, means, minimums, maximums and standard deviations taken tap
    /// after tap over the whole row, so each pixel's arithmetic is in its own order; medians and modes
    /// from the ranks and counts of the taps ([`order_row`]).
    fn taps_row[](pass: &Pass<'_>, y: usize, out: &mut [f32]) {
        let (src, width, rx, taps, k) = (pass.src, pass.width, pass.rx, &pass.taps[..], pass.k);
        let empty = pass.nodata.unwrap_or(0.0);
        if matches!(k.function, Some(NeighborMethod::Median | NeighborMethod::Mode)) {
            return order_row(pass, y, k.function == Some(NeighborMethod::Median), out);
        }
        let n = out.len();
        if k.function == Some(NeighborMethod::StdDev) {
            // Welford's running mean and sum of squares, every tap valid.
            let (mut mean, mut m2) = (vec![0.0f64; n], vec![0.0f64; n]);
            for (t, &(dy, dx, c)) in taps.iter().enumerate() {
                let from = (y as isize + dy) as usize * width + (rx as isize + dx) as usize;
                let valid = (t + 1) as f64;
                for ((mean, m2), v) in mean.iter_mut().zip(m2.iter_mut()).zip(&src[from..from + n]) {
                    let v = f64::from(*v) * c;
                    let delta = v - *mean;
                    *mean += delta / valid;
                    *m2 += delta * (v - *mean);
                }
            }
            let count = taps.len() as f64;
            for (o, m2) in out.iter_mut().zip(&m2) {
                *o = if taps.is_empty() { empty } else { (m2 / count).sqrt() as f32 };
            }
            return;
        }
        let start = match k.function {
            Some(NeighborMethod::Max) => f64::NEG_INFINITY,
            Some(NeighborMethod::Min) => f64::INFINITY,
            _ => 0.0,
        };
        let mut acc = vec![start; n];
        for &(dy, dx, c) in taps {
            let from = (y as isize + dy) as usize * width + (rx as isize + dx) as usize;
            let s = &src[from..from + n];
            match k.function {
                Some(NeighborMethod::Max) => acc.iter_mut().zip(s).for_each(|(a, v)| *a = a.max(f64::from(*v) * c)),
                Some(NeighborMethod::Min) => acc.iter_mut().zip(s).for_each(|(a, v)| *a = a.min(f64::from(*v) * c)),
                _ => acc.iter_mut().zip(s).for_each(|(a, v)| *a += f64::from(*v) * c),
            }
        }
        // `pixel_value`'s results; `taps` empty is a window without a valid neighbour.
        let weight = taps.iter().fold(0.0, |w, t| w + t.2);
        let none = taps.is_empty() && (k.function.is_some() || k.normalized);
        for (o, a) in out.iter_mut().zip(&acc) {
            *o = match k.function {
                _ if none => empty,
                None if k.normalized && weight == 0.0 => empty,
                None if k.normalized => (*a / weight) as f32,
                _ => *a as f32,
            };
        }
    }
}

/// The median (`median`) or the mode of the taps of the pixels of `out`, as [`pixel_value`] gives
/// them, a few pixels at a time: a tap's rank in `f64::total_cmp`'s order (ties by tap order)
/// picks the median; a tap's count among the taps up to it (equal after adding 0, NaN never)
/// picks the mode, the first tap whose count exceeds those before.
#[inline(always)]
fn order_row(pass: &Pass<'_>, y: usize, median: bool, out: &mut [f32]) {
    let (src, width, rx, taps) = (pass.src, pass.width, pass.rx, &pass.taps[..]);
    let empty = pass.nodata.unwrap_or(0.0);
    const LANES: usize = 32;
    let nt = taps.len();
    if nt == 0 {
        out.fill(empty);
        return;
    }
    // `f64::total_cmp`'s key: integers in the same order.
    let total_key = |v: f64| {
        let b = v.to_bits() as i64;
        b ^ ((((b >> 63) as u64) >> 1) as i64)
    };
    let (mut vals, mut keys) = (vec![[0.0f64; LANES]; nt], vec![[0i64; LANES]; nt]);
    for x0 in (0..out.len()).step_by(LANES) {
        let m = LANES.min(out.len() - x0);
        for (t, &(dy, dx, c)) in taps.iter().enumerate() {
            let from = (y as isize + dy) as usize * width + (rx as isize + dx) as usize + x0;
            for l in 0..m {
                let v = f64::from(src[from + l]) * c;
                vals[t][l] = v;
                // The mode's equality merges 0 and -0; NaNs take a key no value has.
                keys[t][l] = if median { total_key(v) } else { (v + 0.0).to_bits() as i64 };
            }
        }
        let mut res = [0.0f64; LANES];
        if median {
            let (lo_rank, hi_rank) = ((nt - 1) / 2, nt / 2);
            let (mut lo, mut hi) = ([0.0f64; LANES], [0.0f64; LANES]);
            for i in 0..nt {
                let mut rank = [0usize; LANES];
                for (j, kj) in keys.iter().enumerate() {
                    for l in 0..LANES {
                        let ki = keys[i][l];
                        rank[l] += usize::from(kj[l] < ki || (j < i && kj[l] == ki));
                    }
                }
                for l in 0..LANES {
                    lo[l] = if rank[l] == lo_rank { vals[i][l] } else { lo[l] };
                    hi[l] = if rank[l] == hi_rank { vals[i][l] } else { hi[l] };
                }
            }
            for l in 0..LANES {
                res[l] = if nt % 2 == 1 { hi[l] } else { (lo[l] + hi[l]) / 2.0 };
            }
        } else {
            let (mut best, mut mode) = ([0usize; LANES], [f64::NAN; LANES]);
            for i in 0..nt {
                let mut count = [0usize; LANES];
                for kj in &keys[..=i] {
                    for l in 0..LANES {
                        count[l] += usize::from(kj[l] == keys[i][l]);
                    }
                }
                for l in 0..LANES {
                    let n = if vals[i][l].is_nan() { 0 } else { count[l] };
                    if n > best[l] {
                        best[l] = n;
                        mode[l] = vals[i][l];
                    }
                }
            }
            res = mode;
        }
        for (o, r) in out[x0..x0 + m].iter_mut().zip(&res) {
            *o = *r as f32;
        }
    }
}

/// Maps every `f32` bijectively to a `u32` whose unsigned order matches `f32::total_cmp`.
#[inline(always)]
fn f32_to_sortable_u32(v: f32) -> u32 {
    let b = v.to_bits();
    b ^ (((b as i32) >> 31) as u32 | 0x8000_0000)
}

/// Inverse of [`f32_to_sortable_u32`].
#[inline(always)]
fn sortable_u32_to_f32(k: u32) -> f32 {
    f32::from_bits(k ^ ((((!k) as i32) >> 31) as u32 | 0x8000_0000))
}

/// Median of three `u32` values in 4 branchless `min`/`max` instructions.
#[inline(always)]
fn median3_u32(a: u32, b: u32, c: u32) -> u32 {
    a.min(b).max(a.max(b).min(c))
}

/// Returns the single finite positive coefficient when `pass` is an odd-sized square
/// uniform-positive median pass (`3 <= size <= 127`).
fn uniform_positive_median_coef(pass: &Pass<'_>) -> Option<f64> {
    if pass.separable || pass.k.function != Some(NeighborMethod::Median) {
        return None;
    }
    let size = pass.k.size;
    if !(3..=127).contains(&size) || size.is_multiple_of(2) || pass.k.coefs.len() != size * size {
        return None;
    }
    let c = pass.k.coefs[0];
    if !c.is_finite() || c <= 0.0 {
        return None;
    }
    pass.k.coefs.iter().all(|&x| x == c).then_some(c)
}

avx2_rows! {
    /// Vectorized 3x3 median over interior columns `1..width - 1` of row `y`. Exact on windows
    /// without nodata or NaN; the caller overwrites dirty windows via [`pixel_value`].
    /// Sorts each 3-pixel vertical column once (6 min/max ops), then combines adjacent sorted
    /// columns via `median3(max(mins), median3(mids), min(maxs))` (12 min/max ops = 18 ops/pixel).
    fn median3x3_row[](src: &[f32], width: usize, y: usize, c: f64, out: &mut [f32]) {
        let n = out.len();
        if n == 0 {
            return;
        }
        let r0 = &src[(y - 1) * width..(y - 1) * width + n + 2];
        let r1 = &src[y * width..y * width + n + 2];
        let r2 = &src[(y + 1) * width..(y + 1) * width + n + 2];
        const CHUNK: usize = 256;
        let mut cmin = [0u32; CHUNK + 2];
        let mut cmid = [0u32; CHUNK + 2];
        let mut cmax = [0u32; CHUNK + 2];
        let mut x0 = 0;
        while x0 < n {
            let m = CHUNK.min(n - x0);
            let span = m + 2;
            let s0 = &r0[x0..x0 + span];
            let s1 = &r1[x0..x0 + span];
            let s2 = &r2[x0..x0 + span];
            for i in 0..span {
                let a = f32_to_sortable_u32(s0[i]);
                let b = f32_to_sortable_u32(s1[i]);
                let d = f32_to_sortable_u32(s2[i]);
                let lo = a.min(b);
                let hi = a.max(b);
                cmin[i] = lo.min(d);
                cmax[i] = hi.max(d);
                cmid[i] = lo.max(hi.min(d));
            }
            let out_chunk = &mut out[x0..x0 + m];
            if c == 1.0 {
                for i in 0..m {
                    let a = cmin[i].max(cmin[i + 1]).max(cmin[i + 2]);
                    let b = median3_u32(cmid[i], cmid[i + 1], cmid[i + 2]);
                    let d = cmax[i].min(cmax[i + 1]).min(cmax[i + 2]);
                    out_chunk[i] = sortable_u32_to_f32(median3_u32(a, b, d));
                }
            } else {
                for i in 0..m {
                    let a = cmin[i].max(cmin[i + 1]).max(cmin[i + 2]);
                    let b = median3_u32(cmid[i], cmid[i + 1], cmid[i + 2]);
                    let d = cmax[i].min(cmax[i + 1]).min(cmax[i + 2]);
                    let w = sortable_u32_to_f32(median3_u32(a, b, d));
                    out_chunk[i] = (f64::from(w) * c) as f32;
                }
            }
            x0 += m;
        }
    }
}

/// Sentinel rank for nodata/NaN pixels in a coordinate-compressed tile (`tw * th <= 65_534`).
const NODATA_RANK: u16 = u16::MAX;

/// Reusable per-worker scratch buffers for [`filter_median_tiled`].
#[derive(Default)]
struct TileBufs {
    /// Packed `(sortable_u32_key << 16) | col_major_pos` for radix coordinate compression.
    pairs: Vec<u64>,
    pairs_tmp: Vec<u64>,
    /// Column-major (`lx * th + ly`) exact deduplicated rank in `0..unique_keys.len()`, or
    /// [`NODATA_RANK`] for nodata/NaN.
    col_ranks: Vec<u16>,
    /// Strictly increasing `u32` total-order keys indexed by rank.
    unique_keys: Vec<u32>,
    /// 3-level 16-ary count tree (`counts` -> `lvl1` (16-way) -> `lvl0` (256-way)) in L1 cache.
    counts: Vec<u16>,
    lvl1: Vec<u16>,
    lvl0: Vec<u16>,
    fallback: Scratch,
}

#[derive(Clone, Copy)]
struct TileRect {
    x0: usize,
    w_out: usize,
    y0: usize,
    h_out: usize,
}

/// Exact large-window (`5 <= k <= 127`) uniform-positive focal median using per-tile exact radix
/// coordinate compression (column-major `u16` ranks) + L1-resident 3-level 16-ary count tree +
/// snake traversal (`O(k)` updates and `O(1)` rank query per pixel, zero `O(k^2)` scan).
/// `None` for a band [`sampled_counts`] finds mostly made of tiles [`median_tile`] would compute
/// one window at a time: the row path computes those windows the same way, and costs nothing to
/// set up.
fn filter_median_tiled(pass: &Pass<'_>, c: f64) -> Option<Vec<f32>> {
    const TILE_W: usize = 128;
    const MAX_TILE_H: usize = 64;
    const MAX_RADIUS: usize = 63; // k <= 127 => radius <= 63
    // Enforce that the extended tile `(TILE_W + 2*r) * (MAX_TILE_H + 2*r)` strictly fits in `u16`
    // (leaving `u16::MAX` as sentinel): `(128 + 126) * (64 + 126) = 48,260 < 65,535`.
    const _: () = assert!((TILE_W + 2 * MAX_RADIUS) * (MAX_TILE_H + 2 * MAX_RADIUS) < u16::MAX as usize);
    let (width, height) = (pass.width, pass.height);
    let tile_h = (height / (crate::par::threads() * 4).max(1)).clamp(16, MAX_TILE_H).min(height);
    let k = pass.k.size;
    let counts = sampled_counts(pass);
    // Without nodata, tiles expected to hold two NaN or more; with nodata, sparse tiles.
    let tile = (TILE_W + k - 1) * (tile_h + k - 1);
    if (pass.nodata.is_none() && (counts.nan as u64) * (tile as u64) > 2 * counts.samples as u64)
        || (pass.nodata.is_some() && sparse(counts.valid, counts.samples, k))
    {
        return None;
    }
    let mut output = vec![0f32; width * height];
    crate::par::chunks_mut(&mut output, width * tile_h, |band_idx, band_out| {
        let y0 = band_idx * tile_h;
        let h_out = band_out.len() / width;
        let mut bufs = TileBufs::default();
        let mut x0 = 0;
        while x0 < width {
            let w_out = TILE_W.min(width - x0);
            median_tile(pass, c, TileRect { x0, w_out, y0, h_out }, band_out, &mut bufs);
            x0 += w_out;
        }
    });
    Some(output)
}

/// Whether `valid` samples of `samples` are few enough for windows `k` wide to be quicker one at a
/// time, each sorting its few valid samples: under about `3 / k^1.5` of them (measured from 5x5,
/// one in four, to 15x15, one in twenty).
fn sparse(valid: usize, samples: usize, k: usize) -> bool {
    valid as f64 * (k as f64).powf(1.5) < 3.0 * samples as f64
}

/// Samples, valid samples (neither nodata nor NaN) and NaN samples in every 32nd row of a pass's
/// source: an estimate of the band's make-up, a thirty-second of a pass over it to compute.
struct SampledCounts {
    samples: usize,
    valid: usize,
    nan: usize,
}

fn sampled_counts(pass: &Pass<'_>) -> SampledCounts {
    // NaN as nodata leaves out NaN only.
    let nd = pass.nodata.unwrap_or(f32::NAN);
    let mut counts = SampledCounts { samples: 0, valid: 0, nan: 0 };
    for row in pass.src.chunks(pass.width.max(1)).step_by(32) {
        for part in row.chunks(1 << 16) {
            let (mut nan, mut valid) = (0u32, 0u32);
            for &v in part {
                nan += u32::from(v.is_nan());
                valid += u32::from(!(v == nd || v.is_nan()));
            }
            counts.samples += part.len();
            counts.nan += nan as usize;
            counts.valid += valid as usize;
        }
    }
    counts
}

/// 4-pass 8-bit LSD radix sort on the `u32` key in bits `16..48` of packed `u64` entries,
/// skipping any byte pass where all entries share the same byte value.
#[inline(always)]
fn radix_sort_pairs(pairs: &mut Vec<u64>, tmp: &mut Vec<u64>) {
    let n = pairs.len();
    if n <= 1 {
        return;
    }
    let mut hists = [[0u32; 256]; 4];
    for &p in pairs.iter() {
        let k = (p >> 16) as u32;
        hists[0][(k & 0xFF) as usize] += 1;
        hists[1][((k >> 8) & 0xFF) as usize] += 1;
        hists[2][((k >> 16) & 0xFF) as usize] += 1;
        hists[3][(k >> 24) as usize] += 1;
    }
    tmp.resize(n, 0);
    let mut in_tmp = false;
    for (pass, hist) in hists.iter_mut().enumerate() {
        if hist.iter().any(|&c| c as usize == n) {
            continue;
        }
        let mut sum = 0u32;
        for c in hist.iter_mut() {
            let count = *c;
            *c = sum;
            sum += count;
        }
        let shift = 16 + pass * 8;
        let (src, dst) = if in_tmp { (tmp.as_slice(), pairs.as_mut_slice()) } else { (pairs.as_slice(), tmp.as_mut_slice()) };
        for &p in src {
            let b = ((p >> shift) & 0xFF) as usize;
            let idx = hist[b] as usize;
            hist[b] += 1;
            dst[idx] = p;
        }
        in_tmp = !in_tmp;
    }
    if in_tmp {
        std::mem::swap(pairs, tmp);
    }
}

#[inline(always)]
fn add_rank(counts: &mut [u16], lvl1: &mut [u16], lvl0: &mut [u16], r: u16) {
    let ri = usize::from(r);
    counts[ri] += 1;
    lvl1[ri >> 4] += 1;
    lvl0[ri >> 8] += 1;
}

#[inline(always)]
fn sub_rank(counts: &mut [u16], lvl1: &mut [u16], lvl0: &mut [u16], r: u16) {
    let ri = usize::from(r);
    counts[ri] -= 1;
    lvl1[ri >> 4] -= 1;
    lvl0[ri >> 8] -= 1;
}

/// Finds `(rank, count_strictly_below_rank)` for `target < valid` in the 3-level 16-ary tree.
#[inline(always)]
fn query_rank_tree(counts: &[u16], lvl1: &[u16], lvl0: &[u16], target: usize) -> (usize, usize) {
    let mut acc = 0usize;
    let mut i0 = 0usize;
    while acc + usize::from(lvl0[i0]) <= target {
        acc += usize::from(lvl0[i0]);
        i0 += 1;
    }
    let mut i1 = i0 << 4;
    while acc + usize::from(lvl1[i1]) <= target {
        acc += usize::from(lvl1[i1]);
        i1 += 1;
    }
    let mut r = i1 << 4;
    while acc + usize::from(counts[r]) <= target {
        acc += usize::from(counts[r]);
        r += 1;
    }
    (r, acc)
}

#[inline(always)]
fn finalize_odd_median(key: u32, c: f64) -> f32 {
    let v = sortable_u32_to_f32(key);
    if c == 1.0 { v } else { (f64::from(v) * c) as f32 }
}

#[inline(always)]
fn finalize_even_median(lo_key: u32, hi_key: u32, c: f64) -> f32 {
    let lo = f64::from(sortable_u32_to_f32(lo_key)) * c;
    let hi = f64::from(sortable_u32_to_f32(hi_key)) * c;
    ((lo + hi) / 2.0) as f32
}

#[inline(always)]
fn eval_median_from_tree(counts: &[u16], lvl1: &[u16], lvl0: &[u16], unique_keys: &[u32], valid: usize, c: f64, empty: f32) -> f32 {
    if valid == 0 {
        return empty;
    }
    let lo_rank = (valid - 1) / 2;
    let hi_rank = valid / 2;
    let (r_lo, acc_lo) = query_rank_tree(counts, lvl1, lvl0, lo_rank);
    if lo_rank == hi_rank {
        finalize_odd_median(unique_keys[r_lo], c)
    } else if acc_lo + usize::from(counts[r_lo]) > hi_rank {
        finalize_even_median(unique_keys[r_lo], unique_keys[r_lo], c)
    } else {
        let (r_hi, _) = query_rank_tree(counts, lvl1, lvl0, hi_rank);
        finalize_even_median(unique_keys[r_lo], unique_keys[r_hi], c)
    }
}

/// The windows of a tile, one at a time with [`pixel_value`], as the row path of [`filter`]
/// computes them; kept out of line, so that it compiles as there.
#[inline(never)]
fn windows_one_at_a_time(pass: &Pass<'_>, rect: TileRect, band_out: &mut [f32], scratch: &mut Scratch) {
    let TileRect { x0, w_out, y0, h_out } = rect;
    let width = pass.width;
    for ly_out in 0..h_out {
        let out_row = &mut band_out[ly_out * width + x0..ly_out * width + x0 + w_out];
        for (lx_out, dst) in out_row.iter_mut().enumerate() {
            *dst = pixel_value(pass, x0 + lx_out, y0 + ly_out, scratch);
        }
    }
}

avx2_rows! {
    fn median_tile[](pass: &Pass<'_>, c: f64, rect: TileRect, band_out: &mut [f32], bufs: &mut TileBufs) {
        let TileRect { x0, w_out, y0, h_out } = rect;
        let (src, width, height, nodata) = (pass.src, pass.width, pass.height, pass.nodata);
        let k = pass.k.size;
        let r = k / 2;
        let tw = w_out + 2 * r;
        let th = h_out + 2 * r;
        let total = tw * th;
        let empty = nodata.unwrap_or(0.0);

        let left_pad = r.saturating_sub(x0);
        let mid_src_start = x0.saturating_sub(r);
        let mid_src_end = (x0 + w_out + r).min(width);
        let mid_len = mid_src_end - mid_src_start;
        let tile_row = |ly: usize| {
            let sy = (y0 as isize + ly as isize - r as isize).clamp(0, height as isize - 1) as usize;
            &src[sy * width + mid_src_start..sy * width + mid_src_end]
        };

        // 1. Count first, so that a tile computed one window at a time is never packed: without
        // nodata, NaN stays in the windows, and follows `f64::total_cmp` there only one window at
        // a time; sparse tiles are quicker that way ([`sparse`]).
        let one_at_a_time = match nodata {
            None => (0..th).any(|ly| tile_row(ly).iter().map(|v| u32::from(v.is_nan())).sum::<u32>() != 0),
            Some(nd) => {
                let valid: usize = (0..th).map(|ly| tile_row(ly).iter().map(|&v| u32::from(!(v == nd || v.is_nan()))).sum::<u32>() as usize).sum();
                valid > 0 && sparse(valid, mid_len * th, k)
            }
        };
        if one_at_a_time {
            windows_one_at_a_time(pass, rect, band_out, &mut bufs.fallback);
            return;
        }

        // 2. Load clamped tile pixels into packed (key << 16 | col_major_pos) pairs.
        bufs.pairs.clear();
        bufs.pairs.reserve(total);
        match nodata {
            Some(nd) => {
                bufs.col_ranks.clear();
                bufs.col_ranks.resize(total, NODATA_RANK);
                for ly in 0..th {
                    let sy = (y0 as isize + ly as isize - r as isize).clamp(0, height as isize - 1) as usize;
                    let src_row = &src[sy * width..(sy + 1) * width];
                    if left_pad > 0 {
                        let v = src_row[0];
                        if !(v == nd || v.is_nan()) {
                            let hi = u64::from(f32_to_sortable_u32(v)) << 16;
                            for lx in 0..left_pad {
                                bufs.pairs.push(hi | (lx * th + ly) as u64);
                            }
                        }
                    }
                    for (j, &v) in src_row[mid_src_start..mid_src_end].iter().enumerate() {
                        if !(v == nd || v.is_nan()) {
                            let lx = left_pad + j;
                            bufs.pairs.push((u64::from(f32_to_sortable_u32(v)) << 16) | (lx * th + ly) as u64);
                        }
                    }
                    let right_start = left_pad + mid_len;
                    if right_start < tw {
                        let v = src_row[width - 1];
                        if !(v == nd || v.is_nan()) {
                            let hi = u64::from(f32_to_sortable_u32(v)) << 16;
                            for lx in right_start..tw {
                                bufs.pairs.push(hi | (lx * th + ly) as u64);
                            }
                        }
                    }
                }
            }
            None => {
                bufs.col_ranks.resize(total, 0);
                for ly in 0..th {
                    let sy = (y0 as isize + ly as isize - r as isize).clamp(0, height as isize - 1) as usize;
                    let src_row = &src[sy * width..(sy + 1) * width];
                    if left_pad > 0 {
                        let v = src_row[0];
                        let hi = u64::from(f32_to_sortable_u32(v)) << 16;
                        for lx in 0..left_pad {
                            bufs.pairs.push(hi | (lx * th + ly) as u64);
                        }
                    }
                    for (j, &v) in src_row[mid_src_start..mid_src_end].iter().enumerate() {
                        let lx = left_pad + j;
                        bufs.pairs.push((u64::from(f32_to_sortable_u32(v)) << 16) | (lx * th + ly) as u64);
                    }
                    let right_start = left_pad + mid_len;
                    if right_start < tw {
                        let v = src_row[width - 1];
                        let hi = u64::from(f32_to_sortable_u32(v)) << 16;
                        for lx in right_start..tw {
                            bufs.pairs.push(hi | (lx * th + ly) as u64);
                        }
                    }
                }
            }
        }

        if bufs.pairs.is_empty() {
            for ly_out in 0..h_out {
                let y = y0 + ly_out;
                let src_row = &src[y * width + x0..y * width + x0 + w_out];
                let out_row = &mut band_out[ly_out * width + x0..ly_out * width + x0 + w_out];
                for (dst, &center) in out_row.iter_mut().zip(src_row) {
                    *dst = if nodata == Some(center) { center } else { empty };
                }
            }
            return;
        }

        // 3. Radix-sort packed pairs by u32 key and assign exact deduplicated ranks 0..num_unique.
        radix_sort_pairs(&mut bufs.pairs, &mut bufs.pairs_tmp);
        bufs.unique_keys.clear();
        let mut prev_key = (bufs.pairs[0] >> 16) as u32;
        bufs.unique_keys.push(prev_key);
        let mut cur_rank = 0u16;
        for &packed in &bufs.pairs {
            let key = (packed >> 16) as u32;
            let pos = (packed & 0xFFFF) as usize;
            if key != prev_key {
                prev_key = key;
                cur_rank += 1;
                bufs.unique_keys.push(key);
            }
            bufs.col_ranks[pos] = cur_rank;
        }

        // Fast path: constant tile with no nodata (every window is identically unique_keys[0]).
        let num_unique = bufs.unique_keys.len();
        if num_unique == 1 && nodata.is_none() {
            let val = finalize_odd_median(bufs.unique_keys[0], c);
            for ly_out in 0..h_out {
                band_out[ly_out * width + x0..ly_out * width + x0 + w_out].fill(val);
            }
            return;
        }

        // 4. Allocate 3-level 16-ary count tree (fits in L1 cache).
        let n_counts = num_unique.next_multiple_of(16);
        let n_lvl1 = (n_counts >> 4).next_multiple_of(16);
        let n_lvl0 = n_lvl1 >> 4;
        bufs.counts.clear();
        bufs.counts.resize(n_counts, 0);
        bufs.lvl1.clear();
        bufs.lvl1.resize(n_lvl1, 0);
        bufs.lvl0.clear();
        bufs.lvl0.resize(n_lvl0, 0);

        let col_ranks = &bufs.col_ranks;
        let unique_keys = &bufs.unique_keys;
        let counts = &mut bufs.counts;
        let lvl1 = &mut bufs.lvl1;
        let lvl0 = &mut bufs.lvl0;

        // 5. Initialize window at (lx_out = 0, ly_out = 0) and snake-traverse the tile.
        let mut valid = 0usize;
        if nodata.is_none() {
            let area = k * k;
            for lx in 0..k {
                let col = &col_ranks[lx * th..lx * th + k];
                for &rk in col {
                    add_rank(counts, lvl1, lvl0, rk);
                }
            }
            let target = area / 2;
            for ly_out in 0..h_out {
                let out_row = &mut band_out[ly_out * width + x0..ly_out * width + x0 + w_out];
                if ly_out.is_multiple_of(2) {
                    for (lx_out, dst) in out_row.iter_mut().enumerate() {
                        if lx_out > 0 {
                            let leave = &col_ranks[(lx_out - 1) * th + ly_out..(lx_out - 1) * th + ly_out + k];
                            let enter = &col_ranks[(lx_out + k - 1) * th + ly_out..(lx_out + k - 1) * th + ly_out + k];
                            for &rk in leave {
                                sub_rank(counts, lvl1, lvl0, rk);
                            }
                            for &rk in enter {
                                add_rank(counts, lvl1, lvl0, rk);
                            }
                        }
                        let (rank_idx, _) = query_rank_tree(counts, lvl1, lvl0, target);
                        *dst = finalize_odd_median(unique_keys[rank_idx], c);
                    }
                    if ly_out + 1 < h_out {
                        let base_x = w_out - 1;
                        for lx in base_x..base_x + k {
                            sub_rank(counts, lvl1, lvl0, col_ranks[lx * th + ly_out]);
                            add_rank(counts, lvl1, lvl0, col_ranks[lx * th + ly_out + k]);
                        }
                    }
                } else {
                    for lx_out in (0..w_out).rev() {
                        if lx_out + 1 < w_out {
                            let leave = &col_ranks[(lx_out + k) * th + ly_out..(lx_out + k) * th + ly_out + k];
                            let enter = &col_ranks[lx_out * th + ly_out..lx_out * th + ly_out + k];
                            for &rk in leave {
                                sub_rank(counts, lvl1, lvl0, rk);
                            }
                            for &rk in enter {
                                add_rank(counts, lvl1, lvl0, rk);
                            }
                        }
                        let (rank_idx, _) = query_rank_tree(counts, lvl1, lvl0, target);
                        out_row[lx_out] = finalize_odd_median(unique_keys[rank_idx], c);
                    }
                    if ly_out + 1 < h_out {
                        for lx in 0..k {
                            sub_rank(counts, lvl1, lvl0, col_ranks[lx * th + ly_out]);
                            add_rank(counts, lvl1, lvl0, col_ranks[lx * th + ly_out + k]);
                        }
                    }
                }
            }
        } else {
            for lx in 0..k {
                let col = &col_ranks[lx * th..lx * th + k];
                for &rk in col {
                    if rk != NODATA_RANK {
                        add_rank(counts, lvl1, lvl0, rk);
                        valid += 1;
                    }
                }
            }
            for ly_out in 0..h_out {
                let src_row = &src[(y0 + ly_out) * width + x0..(y0 + ly_out) * width + x0 + w_out];
                let out_row = &mut band_out[ly_out * width + x0..ly_out * width + x0 + w_out];
                if ly_out.is_multiple_of(2) {
                    for lx_out in 0..w_out {
                        if lx_out > 0 {
                            let leave = &col_ranks[(lx_out - 1) * th + ly_out..(lx_out - 1) * th + ly_out + k];
                            let enter = &col_ranks[(lx_out + k - 1) * th + ly_out..(lx_out + k - 1) * th + ly_out + k];
                            for &rk in leave {
                                if rk != NODATA_RANK {
                                    sub_rank(counts, lvl1, lvl0, rk);
                                    valid -= 1;
                                }
                            }
                            for &rk in enter {
                                if rk != NODATA_RANK {
                                    add_rank(counts, lvl1, lvl0, rk);
                                    valid += 1;
                                }
                            }
                        }
                        let center = src_row[lx_out];
                        out_row[lx_out] = if nodata == Some(center) {
                            center
                        } else {
                            eval_median_from_tree(counts, lvl1, lvl0, unique_keys, valid, c, empty)
                        };
                    }
                    if ly_out + 1 < h_out {
                        let base_x = w_out - 1;
                        for lx in base_x..base_x + k {
                            let r_out = col_ranks[lx * th + ly_out];
                            if r_out != NODATA_RANK {
                                sub_rank(counts, lvl1, lvl0, r_out);
                                valid -= 1;
                            }
                            let r_in = col_ranks[lx * th + ly_out + k];
                            if r_in != NODATA_RANK {
                                add_rank(counts, lvl1, lvl0, r_in);
                                valid += 1;
                            }
                        }
                    }
                } else {
                    for lx_out in (0..w_out).rev() {
                        if lx_out + 1 < w_out {
                            let leave = &col_ranks[(lx_out + k) * th + ly_out..(lx_out + k) * th + ly_out + k];
                            let enter = &col_ranks[lx_out * th + ly_out..lx_out * th + ly_out + k];
                            for &rk in leave {
                                if rk != NODATA_RANK {
                                    sub_rank(counts, lvl1, lvl0, rk);
                                    valid -= 1;
                                }
                            }
                            for &rk in enter {
                                if rk != NODATA_RANK {
                                    add_rank(counts, lvl1, lvl0, rk);
                                    valid += 1;
                                }
                            }
                        }
                        let center = src_row[lx_out];
                        out_row[lx_out] = if nodata == Some(center) {
                            center
                        } else {
                            eval_median_from_tree(counts, lvl1, lvl0, unique_keys, valid, c, empty)
                        };
                    }
                    if ly_out + 1 < h_out {
                        for lx in 0..k {
                            let r_out = col_ranks[lx * th + ly_out];
                            if r_out != NODATA_RANK {
                                sub_rank(counts, lvl1, lvl0, r_out);
                                valid -= 1;
                            }
                            let r_in = col_ranks[lx * th + ly_out + k];
                            if r_in != NODATA_RANK {
                                add_rank(counts, lvl1, lvl0, r_in);
                                valid += 1;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The output bands of `o` over a raster of `bands` bands: `(input band from 1, kernel index)`.
fn plan(o: &NeighborsOptions, bands: usize) -> Result<Vec<(usize, usize)>> {
    let inputs: Vec<usize> = match o.band {
        Some(b) if b == 0 || b > bands => return Err(Error::InvalidArgument(format!("no band {b}: the raster has {bands} band(s)"))),
        Some(b) => vec![b],
        None => (1..=bands).collect(),
    };
    Ok(inputs.iter().flat_map(|b| (0..o.kernels.len()).map(move |k| (*b, k))).collect())
}

/// Whether `v` is exactly representable in `dt` (GDAL's `GDALIsValueExactAs`).
fn exact_in(v: f64, dt: DataType) -> bool {
    match dt {
        DataType::F64 => true,
        DataType::F32 => v.is_nan() || v.is_infinite() || (v as f32) as f64 == v,
        _ => {
            let (lo, hi) = super::type_range(dt);
            v.is_finite() && v.fract() == 0.0 && v >= lo && v <= hi
        }
    }
}

/// What [`neighbors`] computes: the kernels, the output bands and their nodata values.
struct Plan {
    kernels: Vec<Kernel>,
    bands: Vec<(usize, usize)>,
    /// The nodata value of each output band.
    nodata: Vec<Option<f64>>,
    /// The nodata value of each input band (from 1), as `Float32`.
    source_nodata: Vec<Option<f32>>,
    radius: usize,
}

impl Plan {
    fn new(header: &RasterDataset, o: &NeighborsOptions) -> Result<Self> {
        if header.complex {
            return Err(Error::Unsupported("focal statistics of complex bands are not supported".into()));
        }
        let kernels = kernels(o)?;
        let bands = plan(o, header.band_count())?;
        let source_nodata: Vec<Option<f32>> = (1..=header.band_count()).map(|b| header.band_nodata(b).map(|v| v as f32)).collect();
        let nodata = bands
            .iter()
            .map(|(b, _)| {
                let v = match o.nodata {
                    NeighborsNodata::Value(v) => Some(v),
                    NeighborsNodata::None => None,
                    NeighborsNodata::Source => header.band_nodata(*b),
                };
                match v {
                    Some(v) if !exact_in(v, o.output_type) => Err(Error::InvalidArgument(format!(
                        "the output type {} cannot represent the nodata value {v}",
                        super::data_type_name(o.output_type)
                    ))),
                    v => Ok(v),
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let radius = kernels.iter().map(|k| k.size / 2).max().unwrap_or(0);
        Ok(Self { kernels, bands, nodata, source_nodata, radius })
    }

    /// The output's metadata, without pixels.
    fn header(&self, header: &RasterDataset, o: &NeighborsOptions) -> Result<RasterDataset> {
        let first = self.nodata.first().copied().flatten();
        let mut out = super::raster_header(Grid::of(&header.raster), o.output_type, self.bands.len(), first, &header.crs())?;
        out.band_nodata = self.nodata.clone();
        if let Some(gt) = header.affine {
            out.set_geo_transform(gt);
        }
        Ok(out.unreferenced_as(header))
    }

    /// The output rows `out` (absolute) from `strip`, which holds rows `s0..` of the input bands
    /// `inputs` (from 1, in that order), in the output type, band after band.
    /// `index` gives the raster band of `strip` (from 0) holding an input band (from 1).
    fn compute(
        &self,
        strip: &RasterDataset,
        index: impl Fn(usize) -> usize,
        s0: usize,
        out: std::ops::Range<usize>,
        dt: DataType,
    ) -> RasterData {
        use crate::pixel::Pixel;
        let (w, h) = (strip.raster.cols, strip.raster.rows);
        let rows = out.end - out.start;
        let mut data = RasterData::new_filled(dt, w * rows * self.bands.len(), 0.0);
        let mut values: Option<(usize, std::borrow::Cow<[f32]>)> = None;
        for (i, (band, kernel)) in self.bands.iter().enumerate() {
            if values.as_ref().is_none_or(|(b, _)| b != band) {
                // A Float32 band as it is; others through f64, as before.
                let v = match &strip.raster.data {
                    RasterData::F32(d) => std::borrow::Cow::Borrowed(&d[index(*band) * w * h..(index(*band) + 1) * w * h]),
                    _ => std::borrow::Cow::Owned(super::band_f64(&strip.raster, index(*band)).iter().map(|v| *v as f32).collect()),
                };
                values = Some((*band, v));
            }
            let src = &values.as_ref().expect("band read").1;
            let result = filter(src, w, h, &self.kernels[*kernel], self.source_nodata[band - 1]);
            let part = &result[(out.start - s0) * w..(out.end - s0) * w];
            let base = i * w * rows;
            crate::pixel::with_data!(&mut data, d => {
                for (o, v) in d[base..base + w * rows].iter_mut().zip(part) {
                    *o = Pixel::from_f64(super::convert_value(f64::from(*v), dt));
                }
            });
        }
        data
    }
}

/// The input bands the output bands are computed from, from 1, in order.
fn input_bands(bands: &[(usize, usize)]) -> Vec<usize> {
    let mut v: Vec<usize> = bands.iter().map(|(b, _)| *b).collect();
    v.dedup();
    v
}

/// Computes focal statistics of a raster held in memory, as `gdal raster neighbors` does.
///
/// ```no_run
/// use terrio::ops::neighbors::{NeighborMethod, NeighborsOptions, neighbors};
///
/// let dem = terrio::open_raster("dem.tif")?;
/// let o = NeighborsOptions { kernels: vec!["equal".into()], size: Some(5), methods: vec![NeighborMethod::Max], ..Default::default() };
/// let max5 = neighbors(&dem, &o)?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn neighbors(ds: &RasterDataset, o: &NeighborsOptions) -> Result<RasterDataset> {
    let p = Plan::new(ds, o)?;
    let mut out = p.header(ds, o)?;
    let h = ds.raster.rows;
    out.raster.data = p.compute(ds, |b| b - 1, 0, 0..h, o.output_type);
    Ok(out)
}

/// Computes focal statistics and writes them to `path`, reading the input and writing a GeoTIFF
/// or COG a strip of rows at a time (with the kernel's margin rows): neither is held whole
/// (other formats are written whole). The values are those of [`neighbors`].
///
/// `path` must not be the file `src` reads.
pub fn neighbors_to_path(src: &mut LazyRaster, o: &NeighborsOptions, path: &str, options: &crate::RasterWriteOptions) -> Result<()> {
    let mut options = options.clone();
    src.keep_source_mask(&mut options, path);
    let options = &options;
    let header = src.header();
    let p = Plan::new(&header, o)?;
    let inputs = input_bands(&p.bands).len();
    let rows = super::strips::strip_rows(src.width(), p.bands.len() + inputs, 8, src.block_size().map(|b| b.1));
    in_strips(src, o, p, path, options, rows)
}

/// [`neighbors_to_path`] in strips of `rows` rows.
fn in_strips(
    src: &mut LazyRaster,
    o: &NeighborsOptions,
    p: Plan,
    path: &str,
    options: &crate::RasterWriteOptions,
    rows: usize,
) -> Result<()> {
    let header = src.header();
    let (w, h) = (src.width(), src.height());
    let inputs = input_bands(&p.bands);
    let mut out = super::strips::StripWriter::create(&p.header(&header, o)?, path, options)?;
    let read = WindowOptions { bands: inputs.clone(), overview: None };
    // Rows `y0..y1` of strip `i`, read with the kernel's margin on each side.
    let r = p.radius;
    let span = |i: usize| {
        let (y0, y1) = (i * rows, ((i + 1) * rows).min(h));
        (y0, y1, y0.saturating_sub(r), (y1 + r).min(h))
    };
    super::strips::pipelined(
        h.div_ceil(rows),
        |i| {
            let (_, _, s0, s1) = span(i);
            src.read_window(Window::new(0, s0, w, s1 - s0), &read)
        },
        |i, strip| {
            let (y0, y1, s0, _) = span(i);
            let index = |b: usize| inputs.iter().position(|i| *i == b).unwrap_or(0);
            out.write(p.compute(&strip, index, s0, y0..y1, o.output_type), y1 - y0)
        },
    )?;
    out.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kernel(coefs: Vec<f64>, normalized: bool, function: Option<NeighborMethod>) -> Kernel {
        let size = (coefs.len() as f64).sqrt() as usize;
        Kernel { size, coefs, normalized, function }
    }

    #[test]
    fn median_of_is_the_sorted_middle() {
        let mut seed = 5u64;
        for n in 1..60 {
            let v: Vec<f64> = (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    [0.0, -0.0, f64::NAN, -f64::NAN, 1.5, -2.0, 3.0][(seed >> 33) as usize % 7]
                })
                .collect();
            let mut sorted = v.clone();
            sorted.sort_by(f64::total_cmp);
            let expected = if n % 2 == 1 { sorted[n / 2] } else { (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0 };
            let got = median_of(&mut v.clone());
            assert!(got.to_bits() == expected.to_bits() || (got.is_nan() && expected.is_nan()), "{v:?}");
        }
    }

    /// `filter` against `pixel_value` at every pixel, so the row versions give the per-pixel values:
    /// on speckled rows (one NaN or nodata pixel in six, computed one pixel at a time), on sparse
    /// ones (one in 96, the row path with its nodata windows recomputed), and on grids as wide as a
    /// 3x3, 5x5 or 9x9 kernel or one column wider.
    #[test]
    fn rows_give_the_per_pixel_values() {
        for (w, h, every) in [(41, 23, 12), (203, 23, 192), (3, 23, 12), (4, 23, 12), (5, 23, 12), (6, 23, 12), (9, 23, 12), (10, 23, 12)] {
            rows_match_pixels(w, h, every);
        }
    }

    fn rows_match_pixels(w: usize, h: usize, every: u32) {
        let mut seed = 9u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };
        // Small integers (many ties), signed zeros, NaN and a nodata value.
        let src: Vec<f32> = (0..w * h)
            .map(|_| match next() % every {
                0 => -0.0,
                1 => 0.0,
                2 => f32::NAN,
                3 => -9999.0,
                r => (r % 12) as f32 - 6.0,
            })
            .collect();
        if every > 12 {
            let runs = |r: &[f32]| super::super::window::dirty_runs(r, |v: f32| v.is_nan() || v == -9999.0);
            assert!(src.chunks(w).all(|r| !super::super::window::is_dense(&runs(r), w)), "no row is speckled");
            assert!(src.chunks(w).filter(|r| !runs(r).is_empty()).count() > h / 2, "most rows hold nodata");
        }
        let methods = [
            None,
            Some(NeighborMethod::Max),
            Some(NeighborMethod::Min),
            Some(NeighborMethod::StdDev),
            Some(NeighborMethod::Median),
            Some(NeighborMethod::Mode),
        ];
        // 25 and 81 taps: medians one pixel at a time; 6 taps: a median of two middle values.
        let matrices = [
            vec![1.0; 9],
            vec![0.0, -1.0, 0.0, 2.0, 0.5, 0.0, 0.0, 3.0, -2.0],
            vec![1.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0, 1.0, 0.0],
            vec![1.0; 25],
            vec![0.0; 9],
            vec![1.0, 2.0, 1.0],
            vec![1.0; 81],
        ];
        for coefs in &matrices {
            for function in methods {
                for normalized in [false, true] {
                    let k = Kernel {
                        size: if coefs.len() == 3 { 3 } else { (coefs.len() as f64).sqrt() as usize },
                        coefs: coefs.clone(),
                        normalized,
                        function,
                    };
                    for nodata in [None, Some(-9999.0f32), Some(f32::NAN)] {
                        let got = filter(&src, w, h, &k, nodata);
                        // The per-pixel values, pass after pass.
                        let mut expected = src.clone();
                        for axis in 0..if separable(&k) { 2 } else { 1 } {
                            let mut scratch = Scratch::default();
                            let pass = Pass::new(&expected, w, h, &k, nodata, axis);
                            expected = (0..w * h).map(|i| pixel_value(&pass, i % w, i / w, &mut scratch)).collect();
                        }
                        let same = got.iter().zip(&expected).all(|(a, b)| a.to_bits() == b.to_bits());
                        assert!(same, "coefs {coefs:?}, {function:?}, normalized {normalized}, nodata {nodata:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn vrt_size_one_kernel_is_applied_once() {
        // GDAL 3.13.3 KernelFilteredSource: Size=1, Coefs=2, normalized=0.
        assert_eq!(filter(&[3.], 1, 1, &kernel(vec![2.], false, None), None), vec![6.]);
    }

    #[test]
    fn builtin_kernels_follow_gdal() {
        let o = NeighborsOptions { kernels: vec!["u".into(), "gaussian".into(), "equal".into()], ..Default::default() };
        let k = kernels(&o).unwrap();
        assert_eq!(k[0].coefs, vec![0., 0., 0., -0.5, 0., 0.5, 0., 0., 0.]);
        assert!(!k[0].normalized);
        assert!((k[1].coefs[4] - 4.0 / 16.0).abs() < 1e-15 && k[1].normalized);
        assert_eq!(k[2].coefs.len(), 9);
        let o = NeighborsOptions { kernels: vec!["unsharp-masking".into()], ..Default::default() };
        assert_eq!(kernels(&o).unwrap()[0].size, 5);
        let bad = NeighborsOptions { kernels: vec!["sharpen".into()], size: Some(5), ..Default::default() };
        assert!(kernels(&bad).is_err());
        let even = NeighborsOptions { kernels: vec!["[[1,1],[1,1]]".into()], ..Default::default() };
        assert!(kernels(&even).is_err());
        let zero = NeighborsOptions {
            kernels: vec!["[[0,1,0],[1,-4,1],[0,1,0]]".into()],
            methods: vec![NeighborMethod::Mean],
            ..Default::default()
        };
        assert!(kernels(&zero).is_err());
        let zero = NeighborsOptions { kernels: vec!["[[0,1,0],[1,-4,1],[0,1,0]]".into()], ..Default::default() };
        assert!(!kernels(&zero).unwrap()[0].normalized);
    }

    #[test]
    fn filter_repeats_edges_and_skips_nodata() {
        // 3x3 mean with a nodata pixel: the mean of the 8 others; the nodata pixel stays.
        let v = [1., 2., 3., 4., -1., 6., 7., 8., 9.];
        let k = kernel(vec![1.0; 9], true, None);
        let out = filter(&v, 3, 3, &k, Some(-1.0));
        assert_eq!(out[4], -1.0);
        // Corner (0,0): neighbours with repeated edges: 1,1,2 / 1,1,2 / 4,4,(nodata).
        assert_eq!(out[0], (1. + 1. + 2. + 1. + 1. + 2. + 4. + 4.) / 8.);
        // Max and min of the weighted values.
        let out = filter(&v, 3, 3, &kernel(vec![1.0; 9], true, Some(NeighborMethod::Max)), Some(-1.0));
        assert_eq!(out[1], 6.0);
    }

    #[test]
    fn strips_match_the_whole_raster() {
        let (w, h) = (23, 41);
        let values: Vec<f32> = (0..w * h).map(|i| ((i * 7919) % 211) as f32 - 3.0).collect();
        let grid = Grid { width: w, height: h, geo_transform: [0., 1., 0., h as f64, 0., -1.] };
        let ds = super::super::build_raster_data(grid, RasterData::F32(values), 1, Some(-3.0), &Default::default()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        for o in [
            NeighborsOptions { kernels: vec!["equal".into()], size: Some(9), methods: vec![NeighborMethod::Median], ..Default::default() },
            NeighborsOptions { kernels: vec!["gaussian".into(), "u".into()], size: Some(3), ..Default::default() },
        ] {
            let whole = neighbors(&ds, &o).unwrap();
            let path = dir.path().join("strips.tif");
            let path = path.to_str().unwrap();
            in_strips(&mut LazyRaster::from(ds.clone()), &o, Plan::new(&ds, &o).unwrap(), path, &Default::default(), 5).unwrap();
            let read = crate::open_raster(path).unwrap();
            assert_eq!(read.raster.data.to_f64_vec(), whole.raster.data.to_f64_vec());
            assert_eq!(read.band_nodata(1), Some(-3.0));
        }
    }

    /// A Float32 band past the first is filtered from its own values (the band borrowed in place),
    /// in memory and in strips.
    #[test]
    fn float32_band_two_is_filtered_from_its_own_values() {
        let (w, h) = (17, 13);
        let first: Vec<f32> = (0..w * h).map(|i| (i % 7) as f32).collect();
        let second: Vec<f32> = (0..w * h).map(|i| ((i * 7919) % 211) as f32 - 3.0).collect();
        let grid = Grid { width: w, height: h, geo_transform: [0., 1., 0., h as f64, 0., -1.] };
        let both = [first, second.clone()].concat();
        let two = super::super::build_raster_data(grid, RasterData::F32(both), 2, Some(-3.0), &Default::default()).unwrap();
        let one = super::super::build_raster_data(grid, RasterData::F32(second), 1, Some(-3.0), &Default::default()).unwrap();
        let o = NeighborsOptions { methods: vec![NeighborMethod::Median], ..Default::default() };
        let expected = neighbors(&one, &o).unwrap().raster.data.to_f64_vec();
        let picked = neighbors(&two, &NeighborsOptions { band: Some(2), ..o.clone() }).unwrap();
        assert_eq!(picked.raster.data.to_f64_vec(), expected);
        let all = neighbors(&two, &o).unwrap().raster.data.to_f64_vec();
        assert_eq!(all[w * h..], expected[..]);
        let dir = tempfile::tempdir().unwrap();
        for (band, from) in [(Some(2), 0), (None, w * h)] {
            let o = NeighborsOptions { band, ..o.clone() };
            let path = dir.path().join("strips.tif");
            let path = path.to_str().unwrap();
            in_strips(&mut LazyRaster::from(two.clone()), &o, Plan::new(&two, &o).unwrap(), path, &Default::default(), 5).unwrap();
            assert_eq!(crate::open_raster(path).unwrap().raster.data.to_f64_vec()[from..], expected[..], "band {band:?}");
        }
    }

    #[test]
    fn mode_ties_go_to_the_first_value_to_lead() {
        // Row-major neighbours of the centre: 1 2 2 / 1 5 1 / 2 9 9 ... 1 and 2 reach 3 each;
        // 2 reaches 2 first, 1 reaches 3 first.
        let v = [1., 2., 2., 1., 5., 1., 2., 9., 9.];
        let out = filter(&v, 3, 3, &kernel(vec![1.0; 9], true, Some(NeighborMethod::Mode)), None);
        assert_eq!(out[4], 1.0);
        let v = [1., 2., 2., 1., 5., 3., 3., 9., 9.];
        let out = filter(&v, 3, 3, &kernel(vec![1.0; 9], true, Some(NeighborMethod::Mode)), None);
        // 2 reaches a count of 2 before 1 does.
        assert_eq!(out[4], 2.0);
    }
    #[test]
    fn mode_merges_signed_zero_and_keeps_nan_unequal() {
        let k = kernel(vec![1.0; 9], true, Some(NeighborMethod::Mode));
        let out = filter(&[1., 1., -0., 0., -0., 2., 3., 4., 5.], 3, 3, &k, None);
        assert_eq!(out[4], 0.0);
        let out = filter(&[1., 1., f32::NAN, f32::NAN, f32::NAN, 2., 3., 4., 5.], 3, 3, &k, None);
        assert_eq!(out[4], 1.0);
    }

    /// Reference: GDAL 3.13.
    #[test]
    fn nan_nodata_center_is_interpolated_like_gdal() {
        let values = [1., 1., 1., 1., f32::NAN, 1., 1., 1., 1.];
        let out = filter(&values, 3, 3, &kernel(vec![1.; 9], true, None), Some(f32::NAN));
        assert_eq!(out[4], 1.);
    }

    #[test]
    fn parses_shared_nodata_forms() {
        assert_eq!(NeighborsNodata::parse(" NONE ").unwrap(), NeighborsNodata::None);
        assert_eq!(NeighborsNodata::parse(" -9999 ").unwrap(), NeighborsNodata::Value(-9999.));
        assert!(matches!(NeighborsNodata::parse("NaN").unwrap(), NeighborsNodata::Value(v) if v.is_nan()));
        assert_eq!(NeighborsNodata::parse("-INF").unwrap(), NeighborsNodata::Value(f64::NEG_INFINITY));
        assert!(NeighborsNodata::parse("missing").is_err());
    }

    /// Reference: GDAL 3.13.
    #[test]
    fn all_nan_mode_without_nodata_matches_gdal() {
        let out = filter(&[f32::NAN; 9], 3, 3, &kernel(vec![1.; 9], true, Some(NeighborMethod::Mode)), None);
        assert!(out.iter().all(|v| v.is_nan()));
    }

    #[test]
    fn vrt_mode_ignores_leading_nan_without_nodata() {
        let out = filter(&[f32::NAN, 2., 3., 4., 5., 6., 7., 8., 9.], 3, 3, &kernel(vec![1.; 9], true, Some(NeighborMethod::Mode)), None);
        assert_eq!(out[4], 2.);
    }

    #[test]
    fn named_zero_sum_mean_matches_gdal_acceptance() {
        for name in ["u", "v", "edge1", "edge2"] {
            let o = NeighborsOptions { kernels: vec![name.into()], methods: vec![NeighborMethod::Mean], ..Default::default() };
            assert!(kernels(&o).is_ok());
        }
    }

    #[test]
    fn shared_mean_method_rejects_zero_sum_matrix() {
        let mut options = NeighborsOptions {
            kernels: vec!["equal".into(), "[[0,1,0],[1,-4,1],[0,1,0]]".into()],
            methods: vec![NeighborMethod::Mean],
            ..Default::default()
        };
        assert!(kernels(&options).is_err());
        options.methods = vec![NeighborMethod::Mean, NeighborMethod::Sum];
        assert!(kernels(&options).is_ok());
    }

    fn reference_filter_pixel_by_pixel(src: &[f32], w: usize, h: usize, k: &Kernel, nodata: Option<f32>) -> Vec<f32> {
        let mut expected = src.to_vec();
        for axis in 0..if separable(k) { 2 } else { 1 } {
            let mut scratch = Scratch::default();
            let pass = Pass::new(&expected, w, h, k, nodata, axis);
            expected = (0..w * h).map(|i| pixel_value(&pass, i % w, i / w, &mut scratch)).collect();
        }
        expected
    }

    #[test]
    fn sortable_u32_matches_f32_total_cmp_and_roundtrips() {
        let specials = [
            f32::from_bits(0xFFFF_FFFF),
            f32::from_bits(0xFF80_0001),
            f32::NEG_INFINITY,
            -f32::MAX,
            -1000.5,
            -1.0,
            -f32::MIN_POSITIVE,
            -f32::from_bits(1),
            -0.0,
            0.0,
            f32::from_bits(1),
            f32::MIN_POSITIVE,
            1.0,
            100.0,
            100.001,
            f32::MAX,
            f32::INFINITY,
            f32::from_bits(0x7F80_0001),
            f32::NAN,
            f32::from_bits(0x7FFF_FFFF),
        ];
        for &a in &specials {
            let ka = f32_to_sortable_u32(a);
            assert_eq!(sortable_u32_to_f32(ka).to_bits(), a.to_bits(), "roundtrip failed for {a:?}");
            for &b in &specials {
                let kb = f32_to_sortable_u32(b);
                assert_eq!(ka.cmp(&kb), a.total_cmp(&b), "order mismatch for {a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn fast_median_matches_pixel_value_bit_exact_across_distributions() {
        let mut seed = 0x5EED_CAFE_1234_5678u64;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 32) as u32
        };
        let mut next_f32 = || (next_u32() as f64 / u32::MAX as f64) as f32;

        // Width 67 x height 53 keeps k=31 reference fast while testing edges, clamping, and full windows.
        let (w, h) = (67usize, 53usize);
        let n = w * h;

        let dem: Vec<f32> = (0..n)
            .map(|i| {
                let (x, y) = ((i % w) as f32, (i / w) as f32);
                150.0 + 40.0 * (x * 0.11).sin() * (y * 0.09).cos() + (next_f32() - 0.5) * 8.0
            })
            .collect();
        let narrow: Vec<f32> = (0..n).map(|_| 100.0 + next_f32() * 0.01).collect();
        let plateau: Vec<f32> = vec![100.0; n];
        let bimodal: Vec<f32> = (0..n).map(|i| if (i % w) < w / 2 { -50.0 } else { 250.0 }).collect();
        let mut outliers = narrow.clone();
        outliers[0] = -1e38;
        outliers[n / 3] = 1e38;
        outliers[n / 2] = f32::NEG_INFINITY;
        outliers[n - 1] = f32::INFINITY;
        let signed_zeros: Vec<f32> = (0..n)
            .map(|_| match next_u32() % 6 {
                0 => -0.0,
                1 => 0.0,
                2 => -1.5,
                3 => 1.5,
                4 => -f32::MIN_POSITIVE,
                _ => f32::MIN_POSITIVE,
            })
            .collect();
        let mut with_holes = dem.clone();
        for (i, v) in with_holes.iter_mut().enumerate() {
            if i % 11 == 0 || (i / w == 17 && i % w >= 10 && i % w <= 25) {
                *v = -9999.0;
            } else if i % 37 == 0 {
                *v = f32::NAN;
            }
        }
        let mut with_nan_no_nodata = dem.clone();
        with_nan_no_nodata[w * 20 + 25] = f32::NAN;
        with_nan_no_nodata[w * 20 + 26] = -f32::NAN;

        let cases: &[(&str, &[f32], Option<f32>)] = &[
            ("dem", &dem, None),
            ("narrow", &narrow, None),
            ("plateau", &plateau, None),
            ("bimodal", &bimodal, None),
            ("outliers", &outliers, None),
            ("signed_zeros_no_nd", &signed_zeros, None),
            ("signed_zeros_zero_nd", &signed_zeros, Some(0.0)),
            ("holes_finite_nd", &with_holes, Some(-9999.0)),
            ("holes_nan_nd", &with_holes, Some(f32::NAN)),
            ("nan_without_nd", &with_nan_no_nodata, None),
        ];

        for &size in &[3usize, 5, 9, 15, 31] {
            let coef = if size == 9 { 1.0 / ((size * size) as f64 + f64::MIN_POSITIVE) } else { 1.0 };
            let k = Kernel { size, coefs: vec![coef; size * size], normalized: true, function: Some(NeighborMethod::Median) };
            for &(label, src, nodata) in cases {
                let got = filter(src, w, h, &k, nodata);
                let expected = reference_filter_pixel_by_pixel(src, w, h, &k, nodata);
                let diffs = got.iter().zip(&expected).filter(|(a, b)| a.to_bits() != b.to_bits()).count();
                assert_eq!(diffs, 0, "0-ULP mismatch on {label}, k={size}, nodata={nodata:?}");
            }
        }

        // Non-uniform matrix kernel still routes to exact fallback and matches bit-for-bit.
        let mut non_uniform = vec![1.0; 25];
        non_uniform[12] = 2.5;
        let k_non_uniform = Kernel { size: 5, coefs: non_uniform, normalized: true, function: Some(NeighborMethod::Median) };
        let got = filter(&dem, w, h, &k_non_uniform, None);
        let expected = reference_filter_pixel_by_pixel(&dem, w, h, &k_non_uniform, None);
        assert!(got.iter().zip(&expected).all(|(a, b)| a.to_bits() == b.to_bits()));
    }

    #[test]
    fn fast_median_edge_clamping_tiny_and_all_nodata_grids() {
        for &(w, h) in &[(1usize, 1usize), (2, 2), (7, 5), (5, 7)] {
            let src: Vec<f32> = (0..w * h).map(|i| (i as f32) * 1.25 - 4.0).collect();
            for &size in &[3usize, 5, 15, 31] {
                let k = Kernel { size, coefs: vec![1.0; size * size], normalized: true, function: Some(NeighborMethod::Median) };
                for nodata in [None, Some(-4.0f32), Some(f32::NAN)] {
                    let got = filter(&src, w, h, &k, nodata);
                    let expected = reference_filter_pixel_by_pixel(&src, w, h, &k, nodata);
                    assert!(
                        got.iter().zip(&expected).all(|(a, b)| a.to_bits() == b.to_bits()),
                        "mismatch on {w}x{h}, k={size}, nodata={nodata:?}"
                    );
                }
            }
        }
        // All-NaN raster with NaN nodata: every pixel has valid==0 and returns nodata (NaN).
        let all_nan = vec![f32::NAN; 19 * 17];
        for &size in &[3usize, 5, 15] {
            let k = Kernel { size, coefs: vec![1.0; size * size], normalized: true, function: Some(NeighborMethod::Median) };
            let got = filter(&all_nan, 19, 17, &k, Some(f32::NAN));
            let expected = reference_filter_pixel_by_pixel(&all_nan, 19, 17, &k, Some(f32::NAN));
            assert!(got.iter().zip(&expected).all(|(a, b)| a.to_bits() == b.to_bits()));
        }
    }

    #[test]
    fn fast_median_matches_pixel_value_on_nodata_heavy_and_integer_bands() {
        let mut seed = 0x0DD5_EED5_u64;
        let mut next = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };
        let (w, h) = (61usize, 47usize);
        let n = w * h;
        // Integer bands as `neighbors` reads them (through `f32`): Byte classes, Int16 heights
        // and UInt32 values that `f32` rounds, all with many ties.
        let classes: Vec<f32> = (0..n).map(|_| (next() % 6) as f32).collect();
        let heights: Vec<f32> = (0..n).map(|i| ((i % w) as i32 * 3 - (i / w) as i32 * 5 + (next() % 7) as i32 - 120) as f32).collect();
        let wide: Vec<f32> = (0..n).map(|_| (16_777_216 + next() % 64) as f32).collect();
        // Mostly nodata: 90% speckled, and blocks of nodata wider than the window.
        let speckled: Vec<f32> = heights.iter().map(|&v| if next() % 10 == 0 { v } else { -9999.0 }).collect();
        let blocks: Vec<f32> =
            heights.iter().enumerate().map(|(i, &v)| if (i % w / 13 + i / w / 11) % 2 == 0 { -9999.0 } else { v }).collect();
        let nan_speckled: Vec<f32> = classes.iter().map(|&v| if next() % 4 == 0 { v } else { f32::NAN }).collect();
        // NaN without nodata, in one sample of 50 (3x3: sorted columns) and of 7 (3x3: rows).
        let nan_sparse: Vec<f32> = heights.iter().map(|&v| if next() % 50 == 0 { f32::NAN } else { v }).collect();
        let nan_every_7: Vec<f32> = heights.iter().enumerate().map(|(i, &v)| if i % 7 == 0 { f32::NAN } else { v }).collect();
        // Two NaN in rows the band's sample skips (tiles with and without NaN), and nodata
        // speckled over the first rows only (sparse tiles in a band with valid samples enough).
        let nan_unsampled: Vec<f32> =
            heights.iter().enumerate().map(|(i, &v)| if i == 5 * w + 30 || i == 9 * w + 3 { f32::NAN } else { v }).collect();
        let sparse_top: Vec<f32> =
            heights.iter().enumerate().map(|(i, &v)| if i < 16 * w && next() % 10 != 0 { -9999.0 } else { v }).collect();
        let cases: &[(&str, &[f32], Option<f32>)] = &[
            ("byte_classes", &classes, None),
            ("byte_classes_nodata_0", &classes, Some(0.0)),
            ("int16_heights", &heights, None),
            ("uint32_rounded", &wide, None),
            ("speckled_90pct_nodata", &speckled, Some(-9999.0)),
            ("nodata_blocks", &blocks, Some(-9999.0)),
            ("nan_speckled_nan_nodata", &nan_speckled, Some(f32::NAN)),
            ("nan_speckled_byte_nodata", &nan_speckled, Some(3.0)),
            ("nan_speckled_without_nodata", &nan_speckled, None),
            ("nan_sparse_without_nodata", &nan_sparse, None),
            ("nan_every_7_without_nodata", &nan_every_7, None),
            ("nan_unsampled_without_nodata", &nan_unsampled, None),
            ("sparse_top_rows", &sparse_top, Some(-9999.0)),
        ];
        for &size in &[3usize, 5, 7, 11, 21] {
            // The `equal` kernel's 1, and a normalized one.
            for coef in [1.0, 1.0 / (size * size) as f64] {
                let k = Kernel { size, coefs: vec![coef; size * size], normalized: true, function: Some(NeighborMethod::Median) };
                for &(label, src, nodata) in cases {
                    let got = filter(src, w, h, &k, nodata);
                    let expected = reference_filter_pixel_by_pixel(src, w, h, &k, nodata);
                    let diffs = got.iter().zip(&expected).filter(|(a, b)| a.to_bits() != b.to_bits()).count();
                    assert_eq!(diffs, 0, "{label}, k={size}, coef={coef}, nodata={nodata:?}");
                }
            }
        }
        // The largest window the tiles take, and the first past it (one pixel at a time).
        let small: Vec<f32> = heights[..23 * 19].to_vec();
        for size in [127usize, 129] {
            let k = Kernel { size, coefs: vec![1.0; size * size], normalized: true, function: Some(NeighborMethod::Median) };
            for nodata in [None, Some(-120.0f32)] {
                let got = filter(&small, 23, 19, &k, nodata);
                let expected = reference_filter_pixel_by_pixel(&small, 23, 19, &k, nodata);
                assert!(got.iter().zip(&expected).all(|(a, b)| a.to_bits() == b.to_bits()), "k={size}, nodata={nodata:?}");
            }
        }
    }

    #[test]
    fn fast_median_single_thread_matches_multi_thread_across_tiles() {
        // 300 x 140 spans >2 horizontal tiles (TILE_W=128) and multiple row bands.
        let (w, h) = (300usize, 140usize);
        let mut seed = 42u64;
        let src: Vec<f32> = (0..w * h)
            .map(|i| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                if i % 23 == 0 { -9999.0 } else { 100.0 + ((seed >> 40) as f32) * 0.001 }
            })
            .collect();
        for &size in &[3usize, 5, 9, 15, 31] {
            let k = Kernel { size, coefs: vec![1.0; size * size], normalized: true, function: Some(NeighborMethod::Median) };
            let serial = crate::par::with_thread_limit(1, || filter(&src, w, h, &k, Some(-9999.0)));
            let parallel = filter(&src, w, h, &k, Some(-9999.0));
            assert!(serial.iter().zip(&parallel).all(|(a, b)| a.to_bits() == b.to_bits()), "1T vs multi-T mismatch for k={size}");
        }
    }

    #[test]
    fn median_non_positive_uniform_coefs_and_empty_grids() {
        let (w, h) = (11usize, 9usize);
        let src: Vec<f32> = (0..w * h).map(|i| (i as f32) * 0.75 - 20.0).collect();
        for &size in &[3usize, 5] {
            for coef in [-1.0, 0.0, f64::NAN, f64::INFINITY] {
                let k = Kernel { size, coefs: vec![coef; size * size], normalized: true, function: Some(NeighborMethod::Median) };
                for nodata in [None, Some(-20.0f32)] {
                    let got = filter(&src, w, h, &k, nodata);
                    let expected = reference_filter_pixel_by_pixel(&src, w, h, &k, nodata);
                    assert!(
                        got.iter().zip(&expected).all(|(a, b)| a.to_bits() == b.to_bits()),
                        "mismatch for k={size}, coef={coef:?}, nodata={nodata:?}"
                    );
                }
            }
            // Empty grids return an empty output without panicking.
            let k = Kernel { size, coefs: vec![1.0; size * size], normalized: true, function: Some(NeighborMethod::Median) };
            for (ew, eh) in [(0, 5), (5, 0), (0, 0)] {
                assert!(filter(&[], ew, eh, &k, None).is_empty());
            }
        }
    }
}
