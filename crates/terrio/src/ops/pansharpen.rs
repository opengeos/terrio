// SPDX-FileCopyrightText: Copyright (c) 2015, Even Rouault <even.rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2015, Airbus DS Geo SA (weighted Brovey algorithm)
// SPDX-FileCopyrightText: Copyright (c) 2000, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2010, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 1998, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2014, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.12.2:
//     alg/gdalpansharpen.cpp
//     frmts/vrt/vrtpansharpened.cpp
//     gcore/overview.cpp
//     gcore/rasterio.cpp

//! Weighted Brovey pansharpening, following GDAL's `gdalpansharpen.cpp` (MIT; see NOTICE).
//!
//! Input rasters must share a CRS and have north-up geotransforms. Spectral bands are
//! resampled in their native type, converted to the panchromatic working type (Byte,
//! UInt16, otherwise Float64), then sharpened and converted to the output type.
mod blocks;
pub mod vrt;

use super::vrt::SourceRead;
use super::{BandView, Grid, Resampling, convert_value, type_range};
use crate::raster::{DataType, RasterData};
use crate::{Error, RasterDataset, Result};

/// One spectral input; all inputs contribute to pseudo-panchromatic intensity.
#[derive(Debug, Clone, Copy)]
pub struct SpectralBand<'a> {
    /// Source raster.
    pub dataset: &'a RasterDataset,
    /// Band, from 1.
    pub band: usize,
}

/// How unequal input footprints determine the output extent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PansharpenExtent {
    /// Union, padded with zero at each source's original resolution (GDAL default).
    #[default]
    Union,
    /// Intersection of all input footprints.
    Intersection,
    /// Preserve the panchromatic footprint, without adjusting source extents.
    None,
}
impl PansharpenExtent {
    /// Parses union, intersection, none or nonewithoutwarning.
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "union" => Ok(Self::Union),
            "intersection" => Ok(Self::Intersection),
            "none" | "nonewithoutwarning" => Ok(Self::None),
            _ => Err(Error::InvalidArgument("pansharpen extent must be union, intersection, none or nonewithoutwarning".into())),
        }
    }
}

/// Common nodata setting used during both resampling and Brovey computation.
#[derive(Debug, Clone, Copy, Default)]
pub enum PansharpenNodata {
    /// Infer common nodata from the selected pan band, as GDAL 3.12 does.
    #[default]
    Auto,
    /// Disable nodata processing.
    None,
    /// Use this value in every band, overriding input declarations.
    Value(f64),
}

/// Options for [`pansharpen`].
#[derive(Debug, Clone)]
pub struct PansharpenOptions {
    /// Panchromatic band, from 1.
    pub pan_band: usize,
    /// Weights in spectral-input order; empty means 1 / number of inputs. Not normalized.
    pub weights: Vec<f64>,
    /// Spectral inputs to output, from 1; empty means all. Others still contribute intensity.
    pub output_bands: Vec<usize>,
    /// Spectral upsampling method (default cubic).
    pub resampling: Resampling,
    /// Clamp unsigned working values and outputs to 2^bits-1. Explicit, not inferred from NBITS.
    pub bit_depth: Option<u8>,
    /// Common nodata behavior.
    pub nodata: PansharpenNodata,
    /// Extent adjustment (default union).
    pub extent: PansharpenExtent,
    /// Output data type; defaults to the first selected spectral band's type.
    pub output_type: Option<DataType>,
}
impl Default for PansharpenOptions {
    fn default() -> Self {
        Self {
            pan_band: 1,
            weights: vec![],
            output_bands: vec![],
            resampling: Resampling::Cubic,
            bit_depth: None,
            nodata: PansharpenNodata::Auto,
            extent: PansharpenExtent::Union,
            output_type: None,
        }
    }
}

fn bad(message: &str) -> Error {
    Error::InvalidArgument(message.into())
}

fn filled<T: Clone>(count: usize, value: T) -> Result<Vec<T>> {
    let mut values = Vec::new();
    values.try_reserve_exact(count).map_err(|_| bad("pansharpen buffer is too large to allocate"))?;
    values.resize(count, value);
    Ok(values)
}

fn check(ds: &RasterDataset, band: usize) -> Result<Grid> {
    if ds.complex || band == 0 || band > ds.raster.bands {
        return Err(bad("pansharpen requires existing real input bands"));
    }
    let grid = Grid { width: ds.raster.cols, height: ds.raster.rows, geo_transform: ds.geo_transform() };
    super::north_up(&grid)?;
    let gt = grid.geo_transform;
    if gt.iter().any(|v| !v.is_finite()) || gt[1] <= 0.0 || gt[5] >= 0.0 || grid.width == 0 || grid.height == 0 {
        return Err(bad("pansharpen requires finite north-up input grids"));
    }
    Ok(grid)
}

/// A source's grid after GDAL footprint adjustment, without allocating its pixels.
#[derive(Debug, Clone)]
pub(crate) struct SourceLayout {
    pub grid: Grid,
    pub source_grid: Grid,
    pub offset: (isize, isize),
    pub adjusted: bool,
    pub nodata: Option<f64>,
}

fn source_layout(ds: &RasterDataset, band: usize, bounds: (f64, f64, f64, f64), enabled: bool, pixel: f64) -> Result<SourceLayout> {
    let grid = check(ds, band)?;
    let gt = grid.geo_transform;
    let old = grid.bounds();
    let tolerance = pixel.max(gt[1]).max(-gt[5]);
    if !enabled || [old.0 - bounds.0, old.1 - bounds.1, old.2 - bounds.2, old.3 - bounds.3].iter().all(|v| v.abs() <= tolerance) {
        return Ok(SourceLayout { grid, source_grid: grid, offset: (0, 0), adjusted: false, nodata: ds.band_nodata(band) });
    }
    let width = 0.5 + (bounds.2 - bounds.0) / gt[1];
    let height = 0.5 + (bounds.3 - bounds.1) / -gt[5];
    if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 || width >= i32::MAX as f64 || height >= i32::MAX as f64 {
        return Err(bad("pansharpen adjusted grid dimensions are invalid or too large"));
    }
    let offset = (((bounds.0 - gt[0]) / gt[1] + 0.001).floor() as isize, ((bounds.3 - gt[3]) / gt[5] + 0.001).floor() as isize);
    Ok(SourceLayout {
        grid: Grid { width: width as usize, height: height as usize, geo_transform: [bounds.0, gt[1], 0.0, bounds.3, 0.0, gt[5]] },
        source_grid: grid,
        offset,
        adjusted: true,
        nodata: None,
    })
}

/// [`convert_value`] of each value (a zero loses its sign). The integers of 32 bits or less take a
/// loop the compiler vectorizes.
fn convert_all(values: &mut [f64], dtype: DataType) {
    if matches!(dtype, DataType::U64 | DataType::I64 | DataType::F32 | DataType::F64) {
        values.iter_mut().for_each(|v| *v = convert_value(*v, dtype));
        return;
    }
    let (low, high) = type_range(dtype);
    for v in values {
        let held = if v.is_nan() { 0.0 } else { *v };
        let held = if held > low { held } else { low };
        let held = if held < high { held } else { high };
        // Adding 2^52 leaves no bits for a fraction: the nearest integer, or of two the even one.
        let size = held.abs();
        let nearest = (size + super::TWO_52) - super::TWO_52;
        let nearest = nearest + if size - nearest == 0.5 { 1.0 } else { 0.0 };
        *v = nearest.copysign(held);
    }
}

/// The common materialized/virtual metadata plan. Building it never reads source pixels.
pub(crate) struct Plan {
    pub pan: SourceLayout,
    pub spectral: Vec<SourceLayout>,
    pub weights: Vec<f64>,
    pub output: Vec<usize>,
    pub work: DataType,
    pub output_type: DataType,
    pub nodata: Option<f64>,
}

/// Sampling coordinates in GDAL RasterIO's source/destination reference frame.
struct SpectralRead {
    rect: [f64; 4],
    mask: Option<Vec<u8>>,
    copied: bool,
    // Destination origin, source ROI origin, fractional delta, ratios (x/y pairs).
    origin: [f64; 8],
}

// GDAL's overview convolution is separable: masked horizontal rows carry a
// binary row validity to the vertical pass (GDAL 3.12); integer inputs use Float32 final
// interpolation before conversion back to their native type.
fn convolution(s: &SourceRead<'_>, width: usize, height: usize, work: DataType, origin: [f64; 8]) -> Result<Vec<f64>> {
    let (rx, ry) = (origin[6], origin[7]);
    let method = s.resampling;
    let taps = |dst: usize, ratio: f64, dest: f64, source: f64, delta: f64, size: usize| {
        let center = (dst as f64 + dest + 0.5) * ratio + delta;
        let scale = (1.0 / ratio).min(1.0);
        let radius = method.radius().max(1) as f64 / scale;
        let start = (((center - radius + 0.5).floor() as isize - source as isize).max(0) as usize).min(size);
        let stop = (((center + radius + 0.5) as isize - source as isize).max(0) as usize).min(size).max(start);
        (start, (start..stop).map(|p| method.weight(scale * (p as f64 + source - center + 0.5))).collect::<Vec<_>>())
    };
    let xt = (0..width).map(|x| taps(x, rx, origin[0], origin[2], origin[4], s.width)).collect::<Vec<_>>();
    let negative = matches!(method, Resampling::Cubic | Resampling::Lanczos);
    let yt = (0..height).map(|row| taps(row, ry, origin[1], origin[3], origin[5], s.height)).collect::<Vec<_>>();
    let first_row = yt.iter().map(|(start, _)| *start).min().unwrap_or(0);
    let last_row = yt.iter().map(|(start, weights)| start + weights.len()).max().unwrap_or(first_row);
    let size = width.checked_mul(last_row - first_row).ok_or_else(|| bad("pansharpen buffer size overflow"))?;
    let count = width.checked_mul(height).ok_or_else(|| bad("pansharpen buffer size overflow"))?;
    let finish = |values: &mut [f64]| {
        if s.src_type != DataType::F64 {
            values.iter_mut().for_each(|v| *v = *v as f32 as f64);
        }
        convert_all(values, s.src_type);
        if let Some(invalid) = s.invalid_value {
            let step = match s.src_type {
                DataType::F32 | DataType::F64 => 1e-5,
                integer if invalid == type_range(integer).0 => 1.0,
                _ => -1.0,
            };
            values.iter_mut().filter(|v| **v == invalid).for_each(|v| *v += step);
        }
        if work != s.src_type {
            convert_all(values, work);
        }
    };
    // Without a masked sample every weight counts, so the sums of weights are the same along a row
    // or a column and the loops run over whole rows: the same operations, in the same order.
    let total = |taps: &[(usize, Vec<f64>)]| taps.iter().map(|(_, w)| w.iter().fold(0.0, |t, w| t + w)).collect::<Vec<f64>>();
    let (x_totals, y_totals) = (total(&xt), total(&yt));
    if s.valid.is_none_or(|m| m.iter().all(|v| *v)) && x_totals.iter().chain(&y_totals).all(|t| *t > 0.0) {
        let mut horizontal = filled(size, 0.0)?;
        let mut row = filled(s.width, 0.0)?;
        for (y, out) in (first_row..last_row).zip(horizontal.chunks_exact_mut(width)) {
            let samples = s.values.slice(y * s.width..(y + 1) * s.width);
            row.iter_mut().enumerate().for_each(|(i, v)| *v = samples.get(i));
            for ((out, (start, weights)), total) in out.iter_mut().zip(&xt).zip(&x_totals) {
                *out = row[*start..][..weights.len()].iter().zip(weights).fold(0.0, |sum, (v, w)| sum + v * w) / total;
            }
        }
        let mut result = filled(count, 0.0)?;
        for ((out, (start, weights)), total) in result.chunks_exact_mut(width).zip(&yt).zip(&y_totals) {
            for (w, row) in weights.iter().zip(horizontal[(start - first_row) * width..].chunks_exact(width)) {
                out.iter_mut().zip(row).for_each(|(sum, v)| *sum += v * w);
            }
            out.iter_mut().for_each(|v| *v /= total);
            finish(out);
        }
        return Ok(result);
    }
    let mut horizontal = filled(size, 0.0)?;
    let mut coverage = filled(size, 0u8)?;
    for y in first_row..last_row {
        for (x, (start, weights)) in xt.iter().enumerate() {
            let (mut value, mut valid_weight) = (0.0, 0.0);
            let (mut consecutive, mut longest) = (0, 0);
            for (j, w) in weights.iter().enumerate() {
                let p = y * s.width + start + j;
                if s.valid.is_none_or(|m| m[p]) {
                    value += s.values.get(p) * w;
                    valid_weight += w;
                    consecutive += 1;
                    longest = longest.max(consecutive);
                } else {
                    consecutive = 0;
                }
            }
            if valid_weight > 0.0 && (!negative || s.valid.is_none() || longest >= weights.len() / 2) {
                let p = (y - first_row) * width + x;
                horizontal[p] = value / valid_weight;
                coverage[p] = 1;
            }
        }
    }
    let mut result = filled(count, convert_value(s.invalid_value.unwrap_or(0.0), work))?;
    for (y, (start, weights)) in yt.iter().enumerate() {
        for x in 0..width {
            let (mut value, mut total) = (0.0, 0.0);
            let (mut consecutive, mut longest) = (0, 0);
            for (j, w) in weights.iter().enumerate() {
                let p = (start + j - first_row) * width + x;
                let weight = w * coverage[p] as f64;
                value += horizontal[p] * weight;
                total += weight;
                if coverage[p] > 0 {
                    consecutive += 1;
                    longest = longest.max(consecutive);
                } else {
                    consecutive = 0;
                }
            }
            if total > 0.0 && (!negative || s.valid.is_none() || longest >= weights.len() / 2) {
                let out = &mut result[y * width + x];
                *out = value / total;
                finish(std::slice::from_mut(out));
            }
        }
    }
    Ok(result)
}

pub(crate) fn plan(pan: &RasterDataset, spectral: &[SpectralBand<'_>], o: &PansharpenOptions) -> Result<Plan> {
    let pg = check(pan, o.pan_band)?;
    if spectral.is_empty() {
        return Err(bad("pansharpen needs at least one spectral band"));
    }
    if !matches!(
        o.resampling,
        Resampling::Nearest
            | Resampling::Bilinear
            | Resampling::Cubic
            | Resampling::CubicSpline
            | Resampling::Lanczos
            | Resampling::Average
    ) {
        return Err(bad("pansharpen resampling must be nearest, bilinear, cubic, cubicspline, lanczos or average"));
    }
    let weights = if o.weights.is_empty() { vec![1.0 / spectral.len() as f64; spectral.len()] } else { o.weights.clone() };
    if weights.len() != spectral.len() || weights.iter().any(|v| !v.is_finite()) {
        return Err(bad("pansharpen needs one finite weight per spectral input"));
    }
    let output = if o.output_bands.is_empty() { (1..=spectral.len()).collect::<Vec<_>>() } else { o.output_bands.clone() };
    if output.iter().any(|b| *b == 0 || *b > spectral.len()) {
        return Err(bad("pansharpen output bands refer to spectral inputs, from 1"));
    }
    let work = match pan.raster.data_type {
        DataType::U8 => DataType::U8,
        DataType::U16 => DataType::U16,
        _ => DataType::F64,
    };
    if o.bit_depth.is_some_and(|bits| bits == 0 || bits > 31 || (work == DataType::U8 && bits > 8) || (work == DataType::U16 && bits > 16))
    {
        return Err(bad("pansharpen bit depth must fit the panchromatic type and be between 1 and 31"));
    }
    if let PansharpenNodata::Value(v) = o.nodata
        && !v.is_finite()
    {
        return Err(bad("pansharpen nodata must be finite"));
    }
    let mut bounds = pg.bounds();
    let pixel = pg.geo_transform[1].max(-pg.geo_transform[5]);
    for b in spectral {
        let grid = check(b.dataset, b.band)?;
        let (pan_crs, spectral_crs) = (pan.crs(), b.dataset.crs());
        if !(pan_crs.is_unknown() && spectral_crs.is_unknown()) && !pan_crs.same_as(&spectral_crs) {
            return Err(bad("pansharpen inputs must share a CRS; reproject first"));
        }
        let bb = grid.bounds();
        let pan_bounds = pg.bounds();
        let different = [pan_bounds.0 - bb.0, pan_bounds.1 - bb.1, pan_bounds.2 - bb.2, pan_bounds.3 - bb.3]
            .iter()
            .any(|d| d.abs() > grid.geo_transform[1].max(-grid.geo_transform[5]));
        if different {
            match o.extent {
                PansharpenExtent::Union => bounds = (bounds.0.min(bb.0), bounds.1.min(bb.1), bounds.2.max(bb.2), bounds.3.max(bb.3)),
                PansharpenExtent::Intersection => bounds = (bounds.0.max(bb.0), bounds.1.max(bb.1), bounds.2.min(bb.2), bounds.3.min(bb.3)),
                PansharpenExtent::None => {}
            }
        }
    }
    if bounds.0 >= bounds.2 || bounds.1 >= bounds.3 {
        return Err(bad("pansharpen input extents do not intersect"));
    }
    if o.extent != PansharpenExtent::None
        && [pg.bounds().0 - bounds.0, pg.bounds().1 - bounds.1, pg.bounds().2 - bounds.2, pg.bounds().3 - bounds.3]
            .iter()
            .any(|d| d.abs() > pixel)
    {
        let gt = pg.geo_transform;
        bounds.0 = gt[0] + ((bounds.0 - gt[0]) / gt[1] + 0.5).floor() * gt[1];
        bounds.2 = gt[0] + ((bounds.2 - gt[0]) / gt[1] + 0.5).floor() * gt[1];
        bounds.1 = gt[3] + ((bounds.1 - gt[3]) / gt[5] + 0.5).floor() * gt[5];
        bounds.3 = gt[3] + ((bounds.3 - gt[3]) / gt[5] + 0.5).floor() * gt[5];
    }
    let pan_layout = source_layout(pan, o.pan_band, bounds, o.extent != PansharpenExtent::None, pixel)?;
    let spectral_layouts = spectral
        .iter()
        .map(|b| source_layout(b.dataset, b.band, bounds, o.extent != PansharpenExtent::None, pixel))
        .collect::<Result<Vec<_>>>()?;
    let nodata = match o.nodata {
        PansharpenNodata::None => None,
        PansharpenNodata::Value(v) => Some(v),
        // GDAL 3.12's VRT checks the pan band again while visiting spectral
        // bands, so its inferred common nodata comes from the adjusted pan only.
        PansharpenNodata::Auto => pan_layout.nodata.filter(|v| v.is_finite()),
    };
    let output_type = o.output_type.unwrap_or(spectral[output[0] - 1].dataset.raster.data_type);
    Ok(Plan { pan: pan_layout, spectral: spectral_layouts, weights, output, work, output_type, nodata })
}

/// Sharpen the selected spectral bands at the panchromatic resolution.
///
/// Weighted Brovey computes `spectral * pan / sum(weight * spectral)`; zero intensity
/// produces zero, or common nodata when enabled. Any nodata contributor invalidates all
/// output bands. Integer working values are rounded/clamped before output conversion,
/// including when the output itself is floating point, as in GDAL. These in-memory datasets
/// carry pixels and nodata; use [`vrt::PansharpenVrt`] for lazy file reads with dataset masks.
pub fn pansharpen(pan: &RasterDataset, spectral: &[SpectralBand<'_>], o: &PansharpenOptions) -> Result<RasterDataset> {
    let plan = plan(pan, spectral, o)?;
    let data = blocks::in_memory(pan, spectral, o, &plan)?;
    let out = super::build_raster_data(plan.pan.grid, data, plan.output.len(), plan.nodata, &pan.crs())?;
    Ok(if plan.pan.adjusted { out } else { out.unreferenced_as(pan) })
}

fn process_aligned(
    pan: &RasterDataset,
    spectral: &[SpectralBand<'_>],
    o: &PansharpenOptions,
    reads: &[SpectralRead],
) -> Result<RasterDataset> {
    let plan = plan(pan, spectral, o)?;
    let bands = spectral.iter().map(|b| b.dataset).collect::<Vec<_>>();
    let buffer_bytes = |ds: &RasterDataset| ds.raster.data.len().checked_mul(ds.raster.data_type.size_bytes());
    let mut remaining = bands
        .iter()
        .try_fold(0usize, |total, ds| buffer_bytes(ds).and_then(|bytes| total.checked_add(bytes)))
        .ok_or_else(|| Error::ResourceLimit("pansharpen source buffers exceed the address space".into()))?;
    let retained_sources = reads
        .iter()
        .fold(buffer_bytes(pan), |total, read| total.and_then(|total| total.checked_add(read.mask.as_ref().map_or(0, Vec::capacity))))
        .ok_or_else(|| Error::ResourceLimit("pansharpen source masks exceed the address space".into()))?;
    let (weights, output, work, nodata) = (plan.weights, plan.output, plan.work, plan.nodata);
    let grid = plan.pan.grid;
    let n = grid.width.checked_mul(grid.height).ok_or_else(|| bad("pansharpen buffer size overflow"))?;
    let max = if matches!(work, DataType::U8 | DataType::U16) { o.bit_depth.map(|b| ((1u64 << b) - 1) as f64) } else { None };
    let mut values: Vec<Vec<f64>> = Vec::new();
    for (index, ds) in bands.into_iter().enumerate() {
        // The current source is included by resampling_values, not those that follow it.
        remaining = buffer_bytes(ds)
            .and_then(|bytes| remaining.checked_sub(bytes))
            .ok_or_else(|| Error::ResourceLimit("pansharpen source buffers exceed the address space".into()))?;
        let geometry = &reads[index];
        let input = BandView::of(&ds.raster, 0);
        let source_nodata = nodata.or(ds.nodata());
        let method = if geometry.copied { Resampling::Nearest } else { o.resampling };
        let valid = if method == Resampling::Nearest {
            None
        } else if let Some(mask) = geometry.mask.as_ref() {
            if mask.len() != ds.raster.cols * ds.raster.rows {
                return Err(bad("pansharpen source mask dimensions disagree"));
            }
            Some(mask.iter().map(|v| *v != 0).collect())
        } else {
            source_nodata.map(|nd| input.valid(nd))
        };
        let rect = geometry.rect;
        let (x, y) = (rect[0], rect[1]);
        if rect[2] <= 0.0 || rect[3] <= 0.0 {
            return Err(bad("pansharpen spectral window does not intersect input"));
        }
        let mut out = filled(n, nodata.unwrap_or(0.0))?;
        let read = SourceRead {
            values: input,
            valid: valid.as_deref(),
            width: ds.raster.cols,
            height: ds.raster.rows,
            row0: 0,
            col0: 0,
            stride: ds.raster.cols,
            src_type: ds.raster.data_type,
            src_rect: rect,
            dst_rect: [0.0, 0.0, grid.width as f64, grid.height as f64],
            resampling: o.resampling,
            working_float: false,
            invalid_value: source_nodata,
            within_rects: false,
        };
        match method {
            Resampling::Nearest => {
                let (rx, ry) = (geometry.origin[6], geometry.origin[7]);
                for row in 0..grid.height {
                    let sy = ((row as f64 + 0.5) * ry + y + 1e-10).clamp(0.0, ds.raster.rows as f64 - 1.0) as usize;
                    for col in 0..grid.width {
                        let sx = ((col as f64 + 0.5) * rx + x + 1e-10).clamp(0.0, ds.raster.cols as f64 - 1.0) as usize;
                        out[row * grid.width + col] = convert_value(input.get(sy * ds.raster.cols + sx), work);
                    }
                }
            }
            Resampling::Average => {
                let retained = values
                    .iter()
                    .fold(out.capacity().checked_mul(std::mem::size_of::<f64>()), |total, band| {
                        total.and_then(|total| {
                            band.capacity().checked_mul(std::mem::size_of::<f64>()).and_then(|bytes| total.checked_add(bytes))
                        })
                    })
                    .and_then(|bytes| bytes.checked_add(retained_sources))
                    .and_then(|bytes| bytes.checked_add(remaining))
                    .ok_or_else(|| Error::ResourceLimit("pansharpen retained bands exceed the address space".into()))?;
                let averaged = super::vrt::gdal_average_with_origin(
                    &read,
                    (x.max(0.0) as usize, y.max(0.0) as usize),
                    (rect[0], rect[1], rect[2], rect[3]),
                    (grid.width, grid.height),
                    Some(geometry.origin),
                    0..grid.height,
                    retained,
                )?;
                for (target, value) in out.iter_mut().zip(averaged) {
                    *target = convert_value(convert_value(value.unwrap_or(source_nodata.unwrap_or(0.0)), ds.raster.data_type), work);
                }
            }
            _ => out = convolution(&read, grid.width, grid.height, work, geometry.origin)?,
        }
        if matches!(o.resampling, Resampling::Cubic | Resampling::CubicSpline | Resampling::Lanczos)
            && let Some(max) = max
        {
            for v in &mut out {
                *v = v.min(max);
            }
        }
        values.push(out);
    }
    let pan_values = super::band_f64(&pan.raster, 0);
    let no = nodata.map(|v| convert_value(v, work));
    let count = n.checked_mul(output.len()).ok_or_else(|| bad("pansharpen output is too large"))?;
    let mut result = blocks::allocate(plan.output_type, count)?;
    // Some pixels at a time, whose bands are all in the processor's cache.
    let (mut factor, mut invalid, mut sharp) = ([0.0; 1024], [false; 1024], [0.0; 1024]);
    for from in (0..n).step_by(factor.len()) {
        let part = from..n.min(from + factor.len());
        let (factor, invalid, sharp) = (&mut factor[..part.len()], &mut invalid[..part.len()], &mut sharp[..part.len()]);
        factor.fill(0.0);
        for (w, band) in weights.iter().zip(&values) {
            factor.iter_mut().zip(&band[part.clone()]).for_each(|(sum, v)| *sum += w * v);
        }
        if let Some(nd) = no {
            for (i, (invalid, sum)) in invalid.iter_mut().zip(&*factor).enumerate() {
                *invalid = pan_values[from + i] == nd || values.iter().any(|b| b[from + i] == nd) || *sum == 0.0;
            }
        }
        for (sum, pan) in factor.iter_mut().zip(&pan_values[part.clone()]) {
            *sum = if *sum == 0.0 { 0.0 } else { pan / *sum };
        }
        for (i, b) in output.iter().enumerate() {
            for ((v, value), factor) in sharp.iter_mut().zip(&values[*b - 1][part.clone()]).zip(&*factor) {
                *v = value * factor;
            }
            convert_all(sharp, work);
            if let Some(max) = max {
                sharp.iter_mut().for_each(|v| *v = v.min(max));
            }
            if let Some(nd) = no {
                let step = if work == DataType::F64 {
                    1e-5
                } else if nd == type_range(work).0 {
                    1.0
                } else {
                    -1.0
                };
                for (v, invalid) in sharp.iter_mut().zip(&*invalid) {
                    if *invalid {
                        *v = nd;
                    } else if *v == nd {
                        *v += step;
                    }
                }
            }
            crate::pixel::with_data!(&mut result, result => {
                for (out, v) in result[i * n + from..][..sharp.len()].iter_mut().zip(&*sharp) {
                    *out = crate::pixel::Pixel::from_f64(*v);
                }
            });
        }
    }
    super::build_raster_data(grid, result, output.len(), nodata, &pan.crs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::build_raster;
    fn raster(values: Vec<Vec<f64>>, width: usize, height: usize, pixel: f64, dtype: DataType, nodata: Option<f64>) -> RasterDataset {
        build_raster(
            Grid { width, height, geo_transform: [0.0, pixel, 0.0, height as f64 * pixel, 0.0, -pixel] },
            values,
            dtype,
            nodata,
            &crate::crs::SpatialRef::from_epsg(32611).unwrap(),
            |v, _| v,
        )
        .unwrap()
    }
    #[test]
    fn converting_many_values_is_converting_each() {
        let mut values = vec![f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, 0.49999999999999994, 1e300, -1e300];
        for whole in [0.0, 1.0, 127.0, 128.0, 254.0, 255.0, 32767.0, 65534.0, 65535.0, 4294967295.0] {
            values.extend([whole, whole + 0.25, whole + 0.5, whole + 0.75, -whole - 0.25, -whole - 0.5, -whole - 1.5]);
        }
        use DataType::*;
        for dtype in [U8, I8, U16, I16, U32, I32, U64, I64, F32, F64] {
            let mut converted = values.clone();
            convert_all(&mut converted, dtype);
            for (value, converted) in values.iter().zip(converted) {
                let expected = convert_value(*value, dtype);
                assert!(converted == expected || (converted.is_nan() && expected.is_nan()), "{value} as {dtype:?}: {converted}");
            }
        }
    }

    #[test]
    fn a_masked_sample_changes_only_the_pixels_near_it() {
        use Resampling::*;
        let sample = |i: usize| ((i * 7919) % 251 + 1) as f64;
        for dtype in [DataType::U8, DataType::U16, DataType::I16, DataType::F32, DataType::F64] {
            let pan = raster(vec![(0..128 * 128).map(sample).collect()], 128, 128, 1.0, dtype, Some(0.0));
            for resampling in [Nearest, Bilinear, Cubic, CubicSpline, Lanczos, Average] {
                let sharpen = |hole: bool| {
                    let mut values = [5, 11].map(|shift| (0..64 * 64).map(|i| sample(i + shift)).collect::<Vec<_>>());
                    values[0][0] = if hole { 0.0 } else { values[0][0] };
                    let spectral = raster(values.to_vec(), 64, 64, 2.0, dtype, Some(0.0));
                    let bands = [1, 2].map(|band| SpectralBand { dataset: &spectral, band });
                    let out = pansharpen(&pan, &bands, &PansharpenOptions { resampling, ..Default::default() }).unwrap();
                    crate::ops::band_f64(&out.raster, 0)
                };
                let (whole, masked) = (sharpen(false), sharpen(true));
                assert!(whole != masked, "{dtype:?} {resampling:?}");
                for i in (0..128 * 128).filter(|i| i % 128 >= 12 || i / 128 >= 12) {
                    assert_eq!(whole[i], masked[i], "{dtype:?} {resampling:?} pixel {i}");
                }
            }
        }
    }

    #[test]
    fn the_number_of_threads_changes_no_pixel() {
        let sample = |i: usize| ((i * 7919) % 251 + 1) as f64;
        let (width, height) = (2 * blocks::BLOCK + 40, blocks::BLOCK + 30);
        let pan = raster(vec![(0..width * height).map(sample).collect()], width, height, 1.0, DataType::U8, None);
        let values = [9, 14].map(|shift| (0..width * height / 4).map(|i| sample(i + shift)).collect::<Vec<_>>());
        let spectral = raster(values.to_vec(), width / 2, height / 2, 2.0, DataType::U8, None);
        let bands = [1, 2].map(|band| SpectralBand { dataset: &spectral, band });
        let sharpen = |threads| crate::par::with_thread_limit(threads, || pansharpen(&pan, &bands, &Default::default()).unwrap());
        let (one, many) = (sharpen(1), sharpen(4));
        for band in [0, 1] {
            assert!(crate::ops::band_f64(&one.raster, band) == crate::ops::band_f64(&many.raster, band), "band {band}");
        }
    }

    #[test]
    fn unequal_resolution_weights_selection_and_integer_working_type() {
        let pan = raster(vec![vec![80.0; 16]], 4, 4, 1.0, DataType::U16, None);
        let ms = raster(vec![vec![20.0; 4], vec![40.0; 4]], 2, 2, 2.0, DataType::U16, None);
        let input = [SpectralBand { dataset: &ms, band: 1 }, SpectralBand { dataset: &ms, band: 2 }];
        let o = PansharpenOptions { output_type: Some(DataType::F64), ..Default::default() };
        let out = pansharpen(&pan, &input, &o).unwrap();
        assert_eq!(out.raster.get(0, 1, 1), 53.0);
        assert_eq!(out.raster.get(1, 1, 1), 107.0);
        let weighted = pansharpen(&pan, &input, &PansharpenOptions { weights: vec![0.75, 0.25], output_bands: vec![2], ..o }).unwrap();
        assert_eq!(weighted.raster.bands, 1);
        assert_eq!(weighted.raster.get(0, 1, 1), 128.0);
    }
    #[test]
    fn nodata_zero_intensity_and_bitdepth() {
        let pan = raster(vec![vec![100.0, 100.0]], 2, 1, 1.0, DataType::U16, Some(0.0));
        let ms = raster(vec![vec![0.0, 20.0], vec![10.0, 40.0]], 2, 1, 1.0, DataType::U16, Some(0.0));
        let input = [SpectralBand { dataset: &ms, band: 1 }, SpectralBand { dataset: &ms, band: 2 }];
        let out = pansharpen(&pan, &input, &PansharpenOptions { resampling: Resampling::Nearest, ..Default::default() }).unwrap();
        assert_eq!(out.nodata(), Some(0.0));
        assert_eq!(out.raster.get(0, 0, 0), 0.0);
        assert_eq!(out.raster.get(1, 0, 0), 0.0);
        assert_eq!(out.raster.get(0, 0, 1), 67.0);
        let pan = raster(vec![vec![4095.0]], 1, 1, 1.0, DataType::U16, None);
        let ms = raster(vec![vec![5000.0], vec![1000.0]], 1, 1, 1.0, DataType::U16, None);
        let input = [SpectralBand { dataset: &ms, band: 1 }, SpectralBand { dataset: &ms, band: 2 }];
        let out = pansharpen(&pan, &input, &PansharpenOptions { bit_depth: Some(12), ..Default::default() }).unwrap();
        assert_eq!(out.raster.get(0, 0, 0), 4095.0);
        assert_eq!(out.raster.get(1, 0, 0), 1607.0);
    }
    #[test]
    fn disabled_nodata_preserves_nearest_samples_as_numbers() {
        let pan = raster(vec![vec![100.0; 2]], 2, 1, 1.0, DataType::U16, Some(9999.0));
        let ms = raster(vec![vec![9999.0, 20.0], vec![10.0, 40.0]], 2, 1, 1.0, DataType::U16, Some(9999.0));
        let inputs = [SpectralBand { dataset: &ms, band: 1 }, SpectralBand { dataset: &ms, band: 2 }];
        let out = pansharpen(
            &pan,
            &inputs,
            &PansharpenOptions { resampling: Resampling::Nearest, nodata: PansharpenNodata::None, ..Default::default() },
        )
        .unwrap();
        assert_eq!(out.nodata(), None);
        assert_eq!(out.raster.get(0, 0, 0), 200.0);
        assert_eq!(out.raster.get(1, 0, 0), 0.0);
    }
    #[test]
    fn mixed_input_types_convert_before_temporary_upsampling() {
        for (pan_type, source_type, red, green, expected) in [
            (DataType::U8, DataType::U16, vec![0., 1000., 0., 1000.], 100., (62., 98.)),
            (DataType::F64, DataType::U16, vec![0., 1., 0., 1.], 1., (32., 128.)),
            (DataType::U16, DataType::F32, vec![0.4, 1.4, 0.4, 1.4], 1., (0., 160.)),
        ] {
            let pan = raster(vec![vec![80.; 16]], 4, 4, 1., pan_type, None);
            let spectral = raster(vec![red, vec![green; 4]], 2, 2, 2., source_type, None);
            let inputs = [SpectralBand { dataset: &spectral, band: 1 }, SpectralBand { dataset: &spectral, band: 2 }];
            let out = pansharpen(&pan, &inputs, &PansharpenOptions { resampling: Resampling::Bilinear, ..Default::default() }).unwrap();
            assert_eq!((out.raster.get(0, 0, 1), out.raster.get(1, 0, 1)), expected);
        }
    }

    #[test]
    fn common_nodata_follows_selected_pan_and_disabled_interpolation_keeps_numbers() {
        let pan = raster(vec![vec![80.; 16]], 4, 4, 1., DataType::U16, Some(0.));
        let mut ms = raster(vec![vec![0., 20., 20., 20.], vec![40.; 4]], 2, 2, 2., DataType::U16, Some(1.));
        ms.band_nodata = vec![Some(1.), None];
        let inputs = [SpectralBand { dataset: &ms, band: 1 }, SpectralBand { dataset: &ms, band: 2 }];
        let o = PansharpenOptions { resampling: Resampling::Bilinear, ..Default::default() };
        let inferred = pansharpen(&pan, &inputs, &o).unwrap();
        assert_eq!(inferred.nodata(), Some(0.));
        let numeric = pansharpen(&pan, &inputs, &PansharpenOptions { nodata: PansharpenNodata::None, ..o }).unwrap();
        assert_eq!(numeric.nodata(), None);
        assert_eq!(numeric.raster.get(0, 0, 1), 18.);
        assert_eq!(numeric.raster.get(1, 0, 1), 142.);
        let mut multiband_pan = raster(vec![vec![80.; 16], vec![80.; 16]], 4, 4, 1., DataType::U16, Some(0.));
        multiband_pan.band_nodata = vec![Some(0.), Some(7.)];
        assert_eq!(
            pansharpen(&multiband_pan, &inputs, &PansharpenOptions { pan_band: 2, ..Default::default() }).unwrap().nodata(),
            Some(7.)
        );
    }

    #[test]
    fn ungeoreferenced_rasters_share_the_same_affine_space() {
        let mut src = raster(vec![vec![10.0; 4]], 2, 2, 1.0, DataType::U8, None);
        src.raster.crs = Default::default();
        let input = [SpectralBand { dataset: &src, band: 1 }];
        let out = pansharpen(&src, &input, &Default::default()).unwrap();
        assert_eq!(out.raster.get(0, 0, 0), 10.0);
        assert!(out.crs().is_unknown());
    }
    #[test]
    fn pan_extent_reads_only_the_matching_spectral_rows() {
        let pan = raster(vec![vec![80.0; 4]], 2, 2, 1.0, DataType::U16, None);
        let ms = raster(vec![vec![20.0; 64], vec![40.0; 64]], 8, 8, 1.0, DataType::U16, None);
        let inputs = [SpectralBand { dataset: &ms, band: 1 }, SpectralBand { dataset: &ms, band: 2 }];
        let out = pansharpen(&pan, &inputs, &PansharpenOptions { extent: PansharpenExtent::None, ..Default::default() }).unwrap();
        assert_eq!((out.raster.cols, out.raster.rows), (2, 2));
        assert_eq!(out.raster.get(0, 0, 0), 53.0);
        assert_eq!(out.raster.get(1, 0, 0), 107.0);
    }
    #[test]
    fn explicit_nodata_metadata_keeps_raw_value_while_working_sentinel_converts() {
        for (raw, sample) in [(300., 255.), (1.25, 1.)] {
            let pan = raster(vec![vec![sample]], 1, 1, 1., DataType::U8, None);
            let spectral = raster(vec![vec![90.], vec![60.]], 1, 1, 1., DataType::U8, None);
            let inputs = [SpectralBand { dataset: &spectral, band: 1 }, SpectralBand { dataset: &spectral, band: 2 }];
            let out = pansharpen(&pan, &inputs, &PansharpenOptions { nodata: PansharpenNodata::Value(raw), ..Default::default() }).unwrap();
            assert_eq!(out.nodata(), Some(raw));
            assert_eq!(out.raster.data.to_f64_vec(), vec![sample, sample]);
        }
    }

    #[test]
    fn unallocatable_union_returns_an_error() {
        let pan = raster(vec![vec![80.]], 1, 1, 1., DataType::U8, None);
        let mut spectral = raster(vec![vec![20.]], 1, 1, 1., DataType::U8, None);
        spectral.set_geo_transform([1_500_000_000., 1., 0., 1_500_000_001., 0., -1.]);
        let error = pansharpen(&pan, &[SpectralBand { dataset: &spectral, band: 1 }], &Default::default()).unwrap_err();
        assert!(error.to_string().contains("too large to allocate"));
    }

    #[test]
    fn invalid_inputs_are_errors() {
        let src = raster(vec![vec![10.0; 4]], 2, 2, 1.0, DataType::U8, None);
        let input = [SpectralBand { dataset: &src, band: 1 }];
        assert!(pansharpen(&src, &[], &Default::default()).is_err());
        assert!(pansharpen(&src, &input, &PansharpenOptions { weights: vec![1.0, 1.0], ..Default::default() }).is_err());
        assert!(pansharpen(&src, &input, &PansharpenOptions { bit_depth: Some(12), ..Default::default() }).is_err());
        assert!(pansharpen(&src, &input, &PansharpenOptions { output_bands: vec![0], ..Default::default() }).is_err());
    }
}
