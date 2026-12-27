// SPDX-FileCopyrightText: Copyright (c) 2000, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2011, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2005, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2008-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2008-2015, Even Rouault <even dot rouault at spatialys dot com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     alg/llrasterize.cpp
//     alg/gdalrasterize.cpp
//     apps/gdal_rasterize_lib.cpp

//! Burning vector geometries into a raster, the equivalent of `gdal_rasterize`.
//!
//! The scanline polygon filler, the Bresenham line drawer and the "all touched" line walker are
//! ports of GDAL's (`alg/llrasterize.cpp`, MIT licensed), so that the same pixels are burned:
//! a pixel is inside a polygon when its centre is, lines burn the pixels Bresenham's algorithm
//! visits, and with `all_touched` every pixel a line or polygon edge passes through is burned.

use crate::crs::SpatialRef;
use crate::ops::sql::{Expression, field_index};
use crate::pixel::Pixel;
use crate::raster::RasterData;
use crate::raster::{DataType, RasterConfig};
use crate::vector::{Feature, FieldValue, Geometry, GeometryType, Layer};
use crate::{Error, RasterDataset, Result};
use std::collections::{HashSet, TryReserveError};

const BURN_CHUNK_BYTES: usize = 16 << 20;
const SHAPE_BATCH_FEATURES: usize = 4096;
const SHAPE_BATCH_COORDS: usize = 262_144;

/// How burned values combine with what is already in the raster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MergeAlg {
    /// Replace the pixel value (the default).
    #[default]
    Replace,
    /// Add to the pixel value; lines and polygons add once per geometry, points per coordinate.
    Add,
}

/// The output grid of a rasterization.
#[derive(Debug, Clone, PartialEq)]
pub struct Grid {
    /// The GDAL-style geotransform.
    pub geo_transform: [f64; 6],
    /// The width in pixels.
    pub cols: usize,
    /// The height in pixels.
    pub rows: usize,
    /// The CRS.
    pub crs: SpatialRef,
}

impl Grid {
    /// The grid of an existing raster.
    pub fn like(r: &RasterDataset) -> Self {
        Self { geo_transform: r.geo_transform(), cols: r.raster.cols, rows: r.raster.rows, crs: r.crs() }
    }

    /// The grid of a lazily opened raster, read from its header without decoding pixels.
    pub fn like_lazy(r: &crate::LazyRaster) -> Self {
        Self { geo_transform: r.geo_transform(), cols: r.width(), rows: r.height(), crs: r.crs() }
    }
}

/// Options for [`rasterize`], named after `gdal_rasterize`'s.
#[derive(Debug, Clone, Default)]
pub struct RasterizeOptions {
    /// `-burn`: the values to burn, one per output band.
    pub burn_values: Vec<f64>,
    /// `-a`: burn the values of this attribute field instead.
    pub attribute: Option<String>,
    /// `-where`: only burn the features matching this OGR SQL expression.
    pub where_clause: Option<String>,
    /// `-tr`: the pixel size `(x, y)`.
    pub resolution: Option<(f64, f64)>,
    /// `-ts`: the size in pixels `(width, height)`; one of them may be 0 to keep the aspect ratio.
    pub size: Option<(usize, usize)>,
    /// `-te`: the extent `(min_x, min_y, max_x, max_y)`. By default, the layers' extent.
    pub extent: Option<(f64, f64, f64, f64)>,
    /// `-tap`: align the extent on multiples of the resolution.
    pub target_aligned: bool,
    /// Use this grid (size, georeferencing and CRS) instead of computing one, such as that of an
    /// existing raster (see [`Grid::like`]).
    pub grid: Option<Grid>,
    /// `-ot`: the output data type. Float64 by default.
    pub data_type: Option<DataType>,
    /// `-init`: the initial values, one per band (or one for all). The nodata value by default,
    /// or 0 when none is set. This follows GDAL 3.13.3's GeoTIFF background for every output format.
    pub init: Vec<f64>,
    /// `-a_nodata`: the nodata value of the output. 0 when not given, as `gdal_rasterize` sets.
    pub nodata: Option<f64>,
    /// `-at`: burn every pixel touched by a line or polygon.
    pub all_touched: bool,
    /// `-add`: add the burn values instead of replacing pixel values.
    pub merge: MergeAlg,
    /// `-a_srs`: the output CRS. Geometries are taken as being in it, without reprojecting.
    pub assign_srs: Option<SpatialRef>,
}

fn layer_extent_in_grid_crs(
    layer: &Layer,
    raw_extent: (f64, f64, f64, f64),
    grid_crs: &SpatialRef,
    assign_srs: Option<&SpatialRef>,
) -> Result<(f64, f64, f64, f64)> {
    match layer_transformer(layer, grid_crs, assign_srs)? {
        Some((tr, _)) => tr.transform_bounds(raw_extent),
        None => Ok(raw_extent),
    }
}

/// Burns the layers' geometries into a new raster.
///
/// The output grid comes from `options.grid`, or else from the extent (`-te`, or the layers'
/// extent widened by half a pixel on each side when only the resolution is given, as GDAL does)
/// and the resolution or size. Its CRS is `assign_srs`, or the first layer's; geometries in
/// another CRS than the grid's are reprojected, unless `assign_srs` is set.
pub fn rasterize(layers: &[Layer], options: &RasterizeOptions) -> Result<RasterDataset> {
    validate_options(layers.len(), options)?;
    let first_crs = SpatialRef::from_layer(&layers[0]);
    let grid_crs = options.assign_srs.clone().unwrap_or_else(|| first_crs.clone());
    let grid = resolve_grid(options, || {
        compute_grid_with(first_crs.clone(), options, || {
            let mut combined: Option<(f64, f64, f64, f64)> = None;
            for layer in layers {
                if let Some(raw) = crate::vector::layer_extent(layer) {
                    let e = layer_extent_in_grid_crs(layer, raw, &grid_crs, options.assign_srs.as_ref())?;
                    combined = Some(match combined {
                        None => e,
                        Some(a) => (a.0.min(e.0), a.1.min(e.1), a.2.max(e.2), a.3.max(e.3)),
                    });
                }
            }
            combined.ok_or_else(|| Error::InvalidArgument("could not determine bounds: the layers have no geometries".into()))
        })
    })?;
    let bands = options.burn_values.len().max(1);
    let dtype = options.data_type.unwrap_or(DataType::F64);
    validate_nodata(dtype, options.nodata)?;
    let data = match dtype {
        DataType::U8 => RasterData::U8(burn(layers, options, &grid, bands, dtype)?),
        DataType::I8 => RasterData::I8(burn(layers, options, &grid, bands, dtype)?),
        DataType::U16 => RasterData::U16(burn(layers, options, &grid, bands, dtype)?),
        DataType::I16 => RasterData::I16(burn(layers, options, &grid, bands, dtype)?),
        DataType::U32 => RasterData::U32(burn(layers, options, &grid, bands, dtype)?),
        DataType::I32 => RasterData::I32(burn(layers, options, &grid, bands, dtype)?),
        DataType::U64 => RasterData::U64(burn(layers, options, &grid, bands, dtype)?),
        DataType::I64 => RasterData::I64(burn(layers, options, &grid, bands, dtype)?),
        DataType::F32 => RasterData::F32(burn(layers, options, &grid, bands, dtype)?),
        DataType::F64 => RasterData::F64(burn(layers, options, &grid, bands, dtype)?),
    };
    build_raster_dataset(&grid, bands, dtype, options.nodata, data)
}

/// Burns the streamed layers' geometries into a new raster without materializing whole vector
/// layers in memory.
///
/// The grid, CRS, nodata and pixel output match [`rasterize`] when stored header/metadata bounds
/// match the features. When the grid needs the layers' extent,
/// [`crate::stream::FeatureReader::extent`] uses stored header/metadata bounds when available
/// (matching GDAL's `OGRLayer::GetExtent`; set [`RasterizeOptions::extent`] if a file's stored
/// bounds may be stale) and otherwise scans geometries in bounded chunks before burning.
pub fn rasterize_stream(readers: &mut [crate::stream::FeatureReader], options: &RasterizeOptions) -> Result<RasterDataset> {
    validate_options(readers.len(), options)?;
    let first_crs = SpatialRef::from_layer(readers[0].layer());
    let grid_crs = options.assign_srs.clone().unwrap_or_else(|| first_crs.clone());
    let mut cached_extent: Option<(f64, f64, f64, f64)> = None;
    let grid = resolve_grid(options, || {
        compute_grid_with(first_crs.clone(), options, || {
            if let Some(e) = cached_extent {
                return Ok(e);
            }
            let mut combined: Option<(f64, f64, f64, f64)> = None;
            for reader in readers.iter() {
                if let Some(raw) = reader.extent(crate::stream::DEFAULT_CHUNK)? {
                    let e = layer_extent_in_grid_crs(reader.layer(), raw, &grid_crs, options.assign_srs.as_ref())?;
                    combined = Some(match combined {
                        None => e,
                        Some(a) => (a.0.min(e.0), a.1.min(e.1), a.2.max(e.2), a.3.max(e.3)),
                    });
                }
            }
            let e = combined.ok_or_else(|| Error::InvalidArgument("could not determine bounds: the layers have no geometries".into()))?;
            cached_extent = Some(e);
            Ok(e)
        })
    })?;
    let bands = options.burn_values.len().max(1);
    let dtype = options.data_type.unwrap_or(DataType::F64);
    validate_nodata(dtype, options.nodata)?;
    let data = match dtype {
        DataType::U8 => RasterData::U8(burn_stream(readers, options, &grid, bands, dtype)?),
        DataType::I8 => RasterData::I8(burn_stream(readers, options, &grid, bands, dtype)?),
        DataType::U16 => RasterData::U16(burn_stream(readers, options, &grid, bands, dtype)?),
        DataType::I16 => RasterData::I16(burn_stream(readers, options, &grid, bands, dtype)?),
        DataType::U32 => RasterData::U32(burn_stream(readers, options, &grid, bands, dtype)?),
        DataType::I32 => RasterData::I32(burn_stream(readers, options, &grid, bands, dtype)?),
        DataType::U64 => RasterData::U64(burn_stream(readers, options, &grid, bands, dtype)?),
        DataType::I64 => RasterData::I64(burn_stream(readers, options, &grid, bands, dtype)?),
        DataType::F32 => RasterData::F32(burn_stream(readers, options, &grid, bands, dtype)?),
        DataType::F64 => RasterData::F64(burn_stream(readers, options, &grid, bands, dtype)?),
    };
    build_raster_dataset(&grid, bands, dtype, options.nodata, data)
}

/// Burns geometries over a copy of an existing raster, retaining untouched samples exactly.
///
/// All bands are edited. One burn value applies to every band; otherwise give one per band.
/// Attribute values apply to every band. `MergeAlg::Add` adds signed offsets, including to
/// nodata samples, as GDAL 3.13.3 does. Metadata and nodata declarations are retained.
/// Adding to a finite nodata sentinel can turn a void into a valid sample: -9999 plus
/// -2.5 becomes -10001.5, no longer nodata. NaN remains NaN. Check voids before adding offsets.
/// Burn and add values use stored sample units; band scale/offset are retained but not applied.
/// Separate validity masks are not held by `RasterDataset`; nodata masks follow
/// the edited values. The background is never mutated. Only north-up, real-valued affine rasters are
/// supported; grid, initialization, type, nodata and CRS overrides are refused.
pub fn rasterize_on(background: &RasterDataset, layers: &[Layer], options: &RasterizeOptions) -> Result<RasterDataset> {
    let mut out = background.clone();
    rasterize_in_place(&mut out, layers, options)?;
    Ok(out)
}

/// Burns geometries in place into an existing raster, with the same rules as [`rasterize_on`].
///
/// If an error occurs after earlier features have been drawn, `target` retains those partial pixel
/// edits with `STATISTICS_*` metadata cleared and `NBITS` updated.
pub fn rasterize_in_place(target: &mut RasterDataset, layers: &[Layer], options: &RasterizeOptions) -> Result<()> {
    validate_options(layers.len(), options)?;
    let mut options = options.clone();
    let (grid, bands, n, dtype) = validate_background_options(target, &mut options)?;
    validate_layers(layers, &options, &grid.crs)?;
    let res = crate::pixel::with_data!(&mut target.raster.data, samples => {
        let mut bufs: Vec<_> = samples.chunks_exact_mut(n).collect();
        debug_assert_eq!(bufs.len(), bands);
        burn_into(layers, &options, &grid, dtype, &mut bufs)
    });
    finalize_edited_raster(target, n);
    res
}

/// Burns streamed vector geometries over a copy of an existing raster, matching [`rasterize_on`].
pub fn rasterize_stream_on(
    background: &RasterDataset,
    readers: &mut [crate::stream::FeatureReader],
    options: &RasterizeOptions,
) -> Result<RasterDataset> {
    let mut out = background.clone();
    rasterize_stream_in_place(&mut out, readers, options)?;
    Ok(out)
}

/// Burns streamed vector geometries in place into an existing raster, matching [`rasterize_on`].
///
/// If an error occurs after earlier batches have been drawn, `target` retains those partial pixel
/// edits with `STATISTICS_*` metadata cleared and `NBITS` updated.
pub fn rasterize_stream_in_place(
    target: &mut RasterDataset,
    readers: &mut [crate::stream::FeatureReader],
    options: &RasterizeOptions,
) -> Result<()> {
    validate_options(readers.len(), options)?;
    let mut options = options.clone();
    let (grid, bands, n, dtype) = validate_background_options(target, &mut options)?;
    validate_readers(readers, &options, &grid.crs)?;
    let res = crate::pixel::with_data!(&mut target.raster.data, samples => {
        let mut bufs: Vec<_> = samples.chunks_exact_mut(n).collect();
        debug_assert_eq!(bufs.len(), bands);
        burn_stream_into(readers, &options, &grid, dtype, &mut bufs)
    });
    finalize_edited_raster(target, n);
    res
}

fn validate_options(layer_count: usize, options: &RasterizeOptions) -> Result<()> {
    if layer_count == 0 {
        return Err(Error::InvalidArgument("no layer to rasterize".into()));
    }
    if options.attribute.is_some() && !options.burn_values.is_empty() {
        return Err(Error::InvalidArgument("give burn values or an attribute, not both".into()));
    }
    if options.attribute.is_none() && options.burn_values.is_empty() {
        return Err(Error::InvalidArgument("give a burn value or an attribute to burn".into()));
    }
    Ok(())
}

fn validate_background_options(background: &RasterDataset, options: &mut RasterizeOptions) -> Result<(Grid, usize, usize, DataType)> {
    if options.grid.is_some()
        || options.resolution.is_some()
        || options.size.is_some()
        || options.extent.is_some()
        || options.target_aligned
        || options.data_type.is_some()
        || !options.init.is_empty()
        || options.nodata.is_some()
        || options.assign_srs.is_some()
    {
        return Err(Error::InvalidArgument(
            "background cannot be combined with grid, size, resolution, extent, alignment, type, init, nodata or CRS overrides".into(),
        ));
    }
    let grid = Grid::like(background);
    let [_, dx, rx, _, ry, dy] = grid.geo_transform;
    if background.complex
        || !background.gcps.is_empty()
        || background.geolocation.is_some()
        || rx != 0.0
        || ry != 0.0
        || dx <= 0.0
        || dy >= 0.0
        || !grid.geo_transform.iter().all(|v| v.is_finite())
    {
        return Err(Error::Unsupported("background must be a north-up, real-valued affine raster".into()));
    }
    let bands = background.raster.bands;
    if grid.cols == 0 || grid.rows == 0 || bands == 0 {
        return Err(Error::InvalidArgument("background raster is empty".into()));
    }
    if options.burn_values.len() == 1 {
        options.burn_values.resize(bands, options.burn_values[0]);
    } else if options.attribute.is_none() && options.burn_values.len() != bands {
        return Err(Error::InvalidArgument("give one burn value or one per background band".into()));
    }
    let n = crate::dataset::fallible::len(&[grid.cols, grid.rows], "the rasterized output")?;
    Ok((grid, bands, n, background.raster.data_type))
}

fn finalize_edited_raster(out: &mut RasterDataset, n: usize) {
    out.raster.metadata.retain(|(key, _)| !key.starts_with("STATISTICS_"));
    for band in &mut out.band_metadata {
        band.items.retain(|(key, _)| !key.starts_with("STATISTICS_"));
    }
    let dtype = out.raster.data_type;
    // A packed source's declared width may no longer hold the edited samples. The TIFF
    // writer uses one stored width for every band and trusts NBITS, so discard it for
    // the whole raster when any band would otherwise be clipped.
    let packing_overflow = matches!(dtype, DataType::U8 | DataType::U16 | DataType::U32)
        && crate::pixel::with_data!(&out.raster.data, samples => {
            samples.chunks_exact(n).enumerate().any(|(band, data)| {
                out.band_sample_bits(band)
                    .filter(|&bits| bits > 0 && usize::from(bits) < dtype.size_bytes() * 8)
                    .is_some_and(|bits| data.iter().any(|value| value.to_f64() > ((1_u64 << bits) - 1) as f64))
            })
        });
    if packing_overflow {
        out.set_sample_bits(0);
    }
}

fn resolve_grid(options: &RasterizeOptions, compute: impl FnOnce() -> Result<Grid>) -> Result<Grid> {
    match &options.grid {
        Some(g) => {
            if g.cols == 0 || g.rows == 0 {
                return Err(Error::InvalidArgument("the output grid must have positive width and height".into()));
            }
            if !g.geo_transform.iter().all(|v| v.is_finite()) {
                return Err(Error::InvalidArgument("the output grid geotransform must be finite".into()));
            }
            if g.geo_transform[1] == 0.0 || g.geo_transform[5] == 0.0 {
                return Err(Error::InvalidArgument("the output grid pixel size must be nonzero".into()));
            }
            Ok(g.clone())
        }
        None => compute(),
    }
}

fn validate_nodata(dtype: DataType, nodata: Option<f64>) -> Result<()> {
    if let Some(nodata) = nodata {
        let invalid = match dtype {
            DataType::F32 => nodata.is_finite() && !(f32::MIN as f64..=f32::MAX as f64).contains(&nodata),
            DataType::F64 => false,
            _ => {
                let (lo, hi) = super::type_range(dtype);
                let upper_exclusive = matches!(dtype, DataType::U64 | DataType::I64);
                !nodata.is_finite() || nodata.fract() != 0.0 || nodata < lo || nodata > hi || (upper_exclusive && nodata == hi)
            }
        };
        if invalid {
            return Err(Error::InvalidArgument(format!("nodata {nodata} is not representable in {}", super::data_type_name(dtype))));
        }
    }
    Ok(())
}

fn build_raster_dataset(grid: &Grid, bands: usize, dtype: DataType, nodata: Option<f64>, data: RasterData) -> Result<RasterDataset> {
    let [g0, g1, _, g3, _, g5] = grid.geo_transform;
    let cfg = RasterConfig {
        cols: grid.cols,
        rows: grid.rows,
        bands,
        x_min: g0,
        y_min: g3 + g5 * grid.rows as f64,
        cell_size: g1,
        cell_size_y: Some(-g5),
        nodata: nodata.unwrap_or(0.0),
        data_type: dtype,
        crs: grid.crs.to_crs_info(),
        metadata: Vec::new(),
    };
    let raster = crate::pixel::raster_from_data(cfg, data)?;
    Ok(RasterDataset::new(raster, true))
}

fn validate_grid_dimensions(grid: &Grid) -> Result<()> {
    if i32::try_from(grid.cols).is_err() || i32::try_from(grid.rows).is_err() {
        return Err(Error::InvalidArgument("the output grid dimensions exceed the rasterizer limit".into()));
    }
    Ok(())
}

fn inv_geo_transform(grid: &Grid) -> Result<[f64; 4]> {
    validate_grid_dimensions(grid)?;
    let [g0, g1, g2, g3, g4, g5] = grid.geo_transform;
    if g2 != 0.0 || g4 != 0.0 {
        return Err(Error::Unsupported("rotated grids are not supported".into()));
    }
    if g1 == 0.0 || g5 == 0.0 || !g1.is_finite() || !g5.is_finite() {
        return Err(Error::InvalidArgument("the output grid pixel size must be finite and nonzero".into()));
    }
    // As GDAL's `GDALInvGeoTransform`, for north-up grids.
    Ok([-g0 / g1, 1.0 / g1, -g3 / g5, 1.0 / g5])
}

fn alloc_burn_buffers<T: Pixel>(options: &RasterizeOptions, grid: &Grid, bands: usize, dtype: DataType) -> Result<Vec<T>> {
    if grid.cols == 0 || grid.rows == 0 {
        return Err(Error::InvalidArgument("the output grid must have positive width and height".into()));
    }
    validate_grid_dimensions(grid)?;
    let n = crate::dataset::fallible::len(&[grid.cols, grid.rows], "the rasterized output")?;
    let total = crate::dataset::fallible::len(&[n, bands], "the rasterized output")?;
    let init0 = options.init.first().copied().or(options.nodata).unwrap_or(0.0);
    let mut samples = crate::dataset::fallible::filled(total, T::from_f64(cast(init0, dtype)), "the rasterized output")?;
    for (b, band) in samples.chunks_exact_mut(n).enumerate().skip(1) {
        let init = options.init.get(b).or(options.init.last()).copied().or(options.nodata).unwrap_or(0.0);
        if init != init0 {
            band.fill(T::from_f64(cast(init, dtype)));
        }
    }
    Ok(samples)
}

/// Burns the layers' geometries into band buffers of type `T` (the output data type `dtype`),
/// band-major.
fn burn<T: Pixel>(layers: &[Layer], options: &RasterizeOptions, grid: &Grid, bands: usize, dtype: DataType) -> Result<Vec<T>> {
    let n = crate::dataset::fallible::len(&[grid.cols, grid.rows], "the rasterized output")?;
    let mut samples = alloc_burn_buffers(options, grid, bands, dtype)?;
    let mut bufs: Vec<&mut [T]> = samples.chunks_exact_mut(n).collect();
    burn_into(layers, options, grid, dtype, &mut bufs)?;
    Ok(samples)
}

fn burn_stream<T: Pixel>(
    readers: &mut [crate::stream::FeatureReader],
    options: &RasterizeOptions,
    grid: &Grid,
    bands: usize,
    dtype: DataType,
) -> Result<Vec<T>> {
    let n = crate::dataset::fallible::len(&[grid.cols, grid.rows], "the rasterized output")?;
    let mut samples = alloc_burn_buffers(options, grid, bands, dtype)?;
    let mut bufs: Vec<&mut [T]> = samples.chunks_exact_mut(n).collect();
    burn_stream_into(readers, options, grid, dtype, &mut bufs)?;
    Ok(samples)
}

fn layer_transformer(
    layer: &Layer,
    grid_crs: &SpatialRef,
    assign_srs: Option<&SpatialRef>,
) -> Result<Option<(crate::crs::Transformer, bool)>> {
    if assign_srs.is_some() || !needs_reprojection(layer, grid_crs) {
        return Ok(None);
    }
    let src = SpatialRef::from_layer(layer);
    let cartesian = src.is_geocentric() || grid_crs.is_geocentric();
    Ok(Some((crate::crs::Transformer::new(&src, grid_crs)?, cartesian)))
}

fn validate_layers(layers: &[Layer], options: &RasterizeOptions, grid_crs: &SpatialRef) -> Result<()> {
    let parsed_where = options.where_clause.as_deref().map(Expression::parse).transpose()?;
    for layer in layers {
        if let Some(expr) = &parsed_where {
            expr.bind(&layer.schema)?;
        }
        if let Some(a) = &options.attribute
            && field_index(&layer.schema, a).is_none()
        {
            return Err(Error::InvalidArgument(format!("failed to find field {a} on layer {}", layer.name)));
        }
        layer_transformer(layer, grid_crs, options.assign_srs.as_ref())?;
    }
    Ok(())
}

fn validate_readers(readers: &[crate::stream::FeatureReader], options: &RasterizeOptions, grid_crs: &SpatialRef) -> Result<()> {
    let parsed_where = options.where_clause.as_deref().map(Expression::parse).transpose()?;
    for reader in readers {
        let layer = reader.layer();
        if let Some(expr) = &parsed_where {
            expr.bind(&layer.schema)?;
        }
        if let Some(a) = &options.attribute
            && field_index(&layer.schema, a).is_none()
        {
            return Err(Error::InvalidArgument(format!("failed to find field {a} on layer {}", layer.name)));
        }
        layer_transformer(layer, grid_crs, options.assign_srs.as_ref())?;
    }
    Ok(())
}

fn reproject_batch(layer_name: &str, items: &mut [(usize, Geometry)], t: &crate::crs::Transformer, cartesian: bool) -> Result<()> {
    let len = crate::par::chunk_len(items.len(), 16);
    let errors = std::sync::Mutex::new(Vec::new());
    crate::par::chunks_mut(items, len, |_, chunk| {
        for (feat_idx, g) in chunk {
            if let Err(e) = crate::vector::map_coords(g, &mut |c| {
                if cartesian {
                    let (x, y, z) = t.transform_3d(c.x, c.y, c.z.unwrap_or(0.0))?;
                    c.x = x;
                    c.y = y;
                    c.z = Some(z);
                } else {
                    let (x, y) = t.transform(c.x, c.y)?;
                    c.x = x;
                    c.y = y;
                }
                Ok(())
            }) {
                if let Ok(mut errors) = errors.lock() {
                    errors.push((*feat_idx, e));
                }
                break;
            }
        }
    });
    t.flush_warnings();
    if let Some((i, e)) = errors.into_inner().unwrap_or_default().into_iter().min_by_key(|(i, _)| *i) {
        return Err(Error::Crs(format!("failed to reproject feature {i} of layer '{layer_name}': {e}")));
    }
    Ok(())
}

fn flush_shapes<T: Pixel>(
    bufs: &mut [&mut [T]],
    values: &mut Vec<Vec<f64>>,
    shapes: &mut Vec<(usize, Shape)>,
    batch_coords: &mut usize,
    (cols, rows): (usize, usize),
    dtype: DataType,
    options: &RasterizeOptions,
) {
    if shapes.is_empty() {
        values.clear();
        *batch_coords = 0;
        return;
    }
    draw_shapes(bufs, values, shapes, (cols, rows), dtype, options.merge, options.all_touched);
    values.clear();
    shapes.clear();
    *batch_coords = 0;
}

fn burn_into<T: Pixel>(layers: &[Layer], options: &RasterizeOptions, grid: &Grid, dtype: DataType, bufs: &mut [&mut [T]]) -> Result<()> {
    let bands = bufs.len();
    let inv = inv_geo_transform(grid)?;
    validate_layers(layers, options, &grid.crs)?;
    let mut values: Vec<Vec<f64>> = Vec::new();
    let mut shapes: Vec<(usize, Shape)> = Vec::new();
    let mut batch_coords = 0usize;
    let mut reproject_buf: Vec<(usize, Geometry, Vec<f64>)> = Vec::new();
    for layer in layers {
        let transformer = layer_transformer(layer, &grid.crs, options.assign_srs.as_ref())?;
        let filter = options.where_clause.as_deref().map(|w| Expression::parse(w)?.bind(&layer.schema)).transpose()?;
        let field = match &options.attribute {
            Some(a) => Some(
                field_index(&layer.schema, a)
                    .ok_or_else(|| Error::InvalidArgument(format!("failed to find field {a} on layer {}", layer.name)))?,
            ),
            None => None,
        };
        for (feat_idx, f) in layer.features.iter().enumerate() {
            let Some(g) = f.geometry.as_ref().filter(|g| !g.is_empty()) else { continue };
            if filter.as_ref().is_some_and(|e| !e.matches(f)) {
                continue;
            }
            let val = match field {
                Some(i) => vec![attribute_value(f, i); bands],
                None => options.burn_values.clone(),
            };
            let coords = crate::vector::coord_count(g);
            if let Some((t, cartesian)) = &transformer {
                reproject_buf.push((feat_idx, g.clone(), val));
                batch_coords += coords;
                if reproject_buf.len() >= SHAPE_BATCH_FEATURES || batch_coords >= SHAPE_BATCH_COORDS {
                    let mut geoms: Vec<(usize, Geometry)> = reproject_buf
                        .iter_mut()
                        .map(|(idx, g, _)| (*idx, std::mem::replace(g, Geometry::GeometryCollection(Vec::new()))))
                        .collect();
                    reproject_batch(&layer.name, &mut geoms, t, *cartesian)?;
                    for ((_, g), (_, _, v)) in geoms.into_iter().zip(reproject_buf.drain(..)) {
                        values.push(v);
                        prepare_shape(&g, options.merge, &inv, values.len() - 1, &mut shapes);
                    }
                    flush_shapes(bufs, &mut values, &mut shapes, &mut batch_coords, (grid.cols, grid.rows), dtype, options);
                }
            } else {
                values.push(val);
                prepare_shape(g, options.merge, &inv, values.len() - 1, &mut shapes);
                batch_coords += coords;
                if values.len().max(shapes.len()) >= SHAPE_BATCH_FEATURES || batch_coords >= SHAPE_BATCH_COORDS {
                    flush_shapes(bufs, &mut values, &mut shapes, &mut batch_coords, (grid.cols, grid.rows), dtype, options);
                }
            }
        }
        if let Some((t, cartesian)) = &transformer {
            if !reproject_buf.is_empty() {
                let mut geoms: Vec<(usize, Geometry)> = reproject_buf
                    .iter_mut()
                    .map(|(idx, g, _)| (*idx, std::mem::replace(g, Geometry::GeometryCollection(Vec::new()))))
                    .collect();
                reproject_batch(&layer.name, &mut geoms, t, *cartesian)?;
                for ((_, g), (_, _, v)) in geoms.into_iter().zip(reproject_buf.drain(..)) {
                    values.push(v);
                    prepare_shape(&g, options.merge, &inv, values.len() - 1, &mut shapes);
                }
            }
            t.flush_warnings();
        }
        flush_shapes(bufs, &mut values, &mut shapes, &mut batch_coords, (grid.cols, grid.rows), dtype, options);
    }
    Ok(())
}

fn burn_stream_into<T: Pixel>(
    readers: &mut [crate::stream::FeatureReader],
    options: &RasterizeOptions,
    grid: &Grid,
    dtype: DataType,
    bufs: &mut [&mut [T]],
) -> Result<()> {
    let bands = bufs.len();
    let inv = inv_geo_transform(grid)?;
    validate_readers(readers, options, &grid.crs)?;
    let parsed_where = options.where_clause.as_deref().map(Expression::parse).transpose()?;
    let mut values: Vec<Vec<f64>> = Vec::new();
    let mut shapes: Vec<(usize, Shape)> = Vec::new();
    let mut batch_coords = 0usize;
    for reader in readers.iter_mut() {
        reader.set_chunk_bytes(BURN_CHUNK_BYTES);
        if let Some(expr) = &parsed_where {
            reader.filter_attributes(expr)?;
        }
        let mut keep = Vec::new();
        if let Some(a) = &options.attribute
            && let Some(idx) = field_index(&reader.layer().schema, a)
        {
            keep.push(idx);
        }
        if let Some(expr) = &parsed_where {
            for name in expr.fields() {
                if let Some(idx) = field_index(&reader.layer().schema, name) {
                    keep.push(idx);
                }
            }
        }
        keep.sort_unstable();
        keep.dedup();
        let _ = reader.narrow(&keep)?;

        let transformer = layer_transformer(reader.layer(), &grid.crs, options.assign_srs.as_ref())?;
        let layer_name = reader.layer().name.clone();
        let filter = parsed_where.as_ref().map(|e| e.bind(&reader.layer().schema)).transpose()?;
        let field = match &options.attribute {
            Some(a) => Some(
                field_index(&reader.layer().schema, a)
                    .ok_or_else(|| Error::InvalidArgument(format!("failed to find field {a} on layer {layer_name}")))?,
            ),
            None => None,
        };
        let mut feat_idx = 0usize;
        while let Some(mut chunk) = reader.read_chunk(crate::stream::DEFAULT_CHUNK)? {
            if let Some((t, cartesian)) = &transformer {
                let mut geoms: Vec<(usize, Geometry)> = Vec::new();
                let mut vals: Vec<Vec<f64>> = Vec::new();
                for f in &mut chunk.features {
                    let idx = feat_idx;
                    feat_idx += 1;
                    if f.geometry.as_ref().is_none_or(Geometry::is_empty) || filter.as_ref().is_some_and(|e| !e.matches(f)) {
                        continue;
                    }
                    let Some(g) = f.geometry.take() else { continue };
                    vals.push(match field {
                        Some(i) => vec![attribute_value(f, i); bands],
                        None => options.burn_values.clone(),
                    });
                    batch_coords += crate::vector::coord_count(&g);
                    geoms.push((idx, g));
                    if geoms.len() >= SHAPE_BATCH_FEATURES || batch_coords >= SHAPE_BATCH_COORDS {
                        reproject_batch(&layer_name, &mut geoms, t, *cartesian)?;
                        for ((_, g), v) in geoms.drain(..).zip(vals.drain(..)) {
                            values.push(v);
                            prepare_shape(&g, options.merge, &inv, values.len() - 1, &mut shapes);
                        }
                        flush_shapes(bufs, &mut values, &mut shapes, &mut batch_coords, (grid.cols, grid.rows), dtype, options);
                    }
                }
                if !geoms.is_empty() {
                    reproject_batch(&layer_name, &mut geoms, t, *cartesian)?;
                    for ((_, g), v) in geoms.into_iter().zip(vals) {
                        values.push(v);
                        prepare_shape(&g, options.merge, &inv, values.len() - 1, &mut shapes);
                    }
                    flush_shapes(bufs, &mut values, &mut shapes, &mut batch_coords, (grid.cols, grid.rows), dtype, options);
                }
            } else {
                for f in &chunk.features {
                    feat_idx += 1;
                    let Some(g) = f.geometry.as_ref().filter(|g| !g.is_empty()) else { continue };
                    if filter.as_ref().is_some_and(|e| !e.matches(f)) {
                        continue;
                    }
                    values.push(match field {
                        Some(i) => vec![attribute_value(f, i); bands],
                        None => options.burn_values.clone(),
                    });
                    batch_coords += crate::vector::coord_count(g);
                    prepare_shape(g, options.merge, &inv, values.len() - 1, &mut shapes);
                    if values.len().max(shapes.len()) >= SHAPE_BATCH_FEATURES || batch_coords >= SHAPE_BATCH_COORDS {
                        flush_shapes(bufs, &mut values, &mut shapes, &mut batch_coords, (grid.cols, grid.rows), dtype, options);
                    }
                }
            }
        }
        if let Some((t, _)) = &transformer {
            t.flush_warnings();
        }
        flush_shapes(bufs, &mut values, &mut shapes, &mut batch_coords, (grid.cols, grid.rows), dtype, options);
    }
    Ok(())
}

/// Burns `geometries` with their values into a single `f64` band of `cols` by `rows` pixels on a
/// north-up `geo_transform`, over `init`: [`rasterize`] without reprojection, filtering or
/// attribute lookups, for callers that hold the geometries and values already, by reference.
pub(crate) fn burn_geometries<'a>(
    geometries: impl IntoIterator<Item = (&'a Geometry, f64)>,
    geo_transform: [f64; 6],
    (cols, rows): (usize, usize),
    init: f64,
    all_touched: bool,
) -> Vec<f64> {
    let [g0, g1, _, g3, _, g5] = geo_transform;
    let inv = [-g0 / g1, 1.0 / g1, -g3 / g5, 1.0 / g5];
    let (mut values, mut shapes) = (Vec::new(), Vec::new());
    for (g, v) in geometries {
        values.push(vec![v]);
        prepare_shape(g, MergeAlg::default(), &inv, values.len() - 1, &mut shapes);
    }
    let mut raw = vec![init; cols * rows];
    let mut bufs = vec![raw.as_mut_slice()];
    draw_shapes(&mut bufs, &values, &shapes, (cols, rows), DataType::F64, MergeAlg::default(), all_touched);
    raw
}

/// The pixels [`rasterize`] would burn for `geometry` alone, with any value, on a north-up
/// `geo_transform` grid of `cols` by `rows` pixels: as horizontal runs `(row, first, last)`,
/// sorted by row and first column, with overlapping and adjacent runs of a row merged. Without
/// the dense mask a burn writes, a geometry costs memory for its runs only. Grids wider or taller
/// than `i32::MAX` pixels are refused.
pub(crate) fn burned_runs(
    geometry: &Geometry,
    geo_transform: [f64; 6],
    (cols, rows): (usize, usize),
    all_touched: bool,
) -> Result<Vec<(u32, u32, u32)>> {
    // Scanlines address pixels as i32.
    if cols > i32::MAX as usize || rows > i32::MAX as usize {
        return Err(Error::InvalidArgument("the output grid dimensions exceed i32::MAX".into()));
    }
    let [g0, g1, _, g3, _, g5] = geo_transform;
    let inv = [-g0 / g1, 1.0 / g1, -g3 / g5, 1.0 / g5];
    let mut shapes = Vec::new();
    prepare_shape(geometry, MergeAlg::Replace, &inv, 0, &mut shapes);
    let (nx, ny) = (cols as i32, rows as i32);
    // Bands of rows burn in parallel, as `draw_shapes` burns them. Each band walks every edge
    // of the shape, so that bands of a few rows would repeat that walk for little filling.
    const MIN_BAND_ROWS: usize = 256;
    let band_rows = rows.div_ceil(crate::par::threads()).max(MIN_BAND_ROWS);
    let bands = crate::par::map_range_coarse(rows.div_ceil(band_rows), |i| {
        let row0 = i * band_rows;
        let nrows = band_rows.min(rows - row0);
        let mut sink = RunSink { row0, rows: nrows, cols, runs: Vec::new(), merged: 0, failed: false };
        for (_, s) in shapes.iter().filter(|(_, s)| s.touches(row0, nrows)) {
            let p = &s.parts;
            match s.geom_type {
                GeometryType::Point | GeometryType::MultiPoint => image_point(&mut sink, nx, ny, p),
                GeometryType::LineString | GeometryType::MultiLineString if all_touched => {
                    image_line_all_touched(&mut sink, nx, ny, p, false, false)
                }
                GeometryType::LineString | GeometryType::MultiLineString => image_line(&mut sink, nx, ny, p),
                _ => {
                    if all_touched {
                        image_line_all_touched(&mut sink, nx, ny, p, false, true);
                    }
                    filled_polygon(&mut sink, nx, ny, p, false);
                }
            }
        }
        sink.merge();
        (!sink.failed).then_some(sink.runs)
    });
    // Each band's runs are sorted and merged, and the bands follow each other down the rows.
    let too_many = || Error::ResourceLimit("the runs of a geometry are too many to hold".into());
    let mut total = 0usize;
    for band in &bands {
        total += band.as_ref().ok_or_else(too_many)?.len();
    }
    let mut out = Vec::new();
    out.try_reserve_exact(total).map_err(|_| too_many())?;
    for band in bands.into_iter().flatten() {
        out.extend(band);
    }
    Ok(out)
}

/// Records what a replace-mode [`Burner`] of one band would write, as runs of pixels: `(row,
/// first, last)`, sorted and merged by [`RunSink::merge`].
///
/// Overlapping parts burn the same pixels more than once. Runs merge whenever they have doubled
/// since the last merge, so the runs held stay within a small multiple of the distinct runs
/// (at most one a pixel, as a mask would hold). A run that cannot be stored sets `failed`
/// instead of aborting the process.
struct RunSink {
    row0: usize,
    rows: usize,
    cols: usize,
    runs: Vec<(u32, u32, u32)>,
    /// How many runs the last merge left.
    merged: usize,
    failed: bool,
}

impl RunSink {
    /// Sorts the runs and merges the overlapping and adjacent runs of each row, in place.
    fn merge(&mut self) {
        let runs = &mut self.runs;
        runs.sort_unstable();
        let mut kept = 0;
        for i in 0..runs.len() {
            let (row, first, last) = runs[i];
            if kept > 0 {
                let prev = &mut runs[kept - 1];
                if prev.0 == row && first <= prev.2 + 1 {
                    prev.2 = prev.2.max(last);
                    continue;
                }
            }
            runs[kept] = (row, first, last);
            kept += 1;
        }
        runs.truncate(kept);
        self.merged = kept;
    }
}

impl ScanlineSink for RunSink {
    fn row0(&self) -> usize {
        self.row0
    }

    fn rows(&self) -> usize {
        self.rows
    }

    fn point(&mut self, y: i32, x: i32) {
        self.scanline(y, x, x);
    }

    fn scanline(&mut self, y: i32, x_start: i32, x_end: i32) {
        let (x_start, x_end) = (x_start.max(0), x_end.min(self.cols as i32 - 1));
        if x_start <= x_end && usize::try_from(y).is_ok_and(|y| y >= self.row0 && y < self.row0 + self.rows) {
            if self.failed {
                return;
            }
            if self.runs.len() == self.runs.capacity() {
                // Merging first can make room; growing is the fallback.
                if self.runs.len() >= 2 * self.merged.max(1024) {
                    self.merge();
                }
                if self.runs.len() == self.runs.capacity() && self.runs.try_reserve(1).is_err() {
                    self.failed = true;
                    return;
                }
            }
            self.runs.push((y as u32, x_start as u32, x_end as u32));
        }
    }
}

/// Draws `shapes` with their `values` into `bufs`, a slice per band.
fn draw_shapes<T: Pixel>(
    bufs: &mut [&mut [T]],
    values: &[Vec<f64>],
    shapes: &[(usize, Shape)],
    (cols, rows): (usize, usize),
    dtype: DataType,
    merge: MergeAlg,
    all_touched: bool,
) {
    let bands = bufs.len();
    // Bands of rows are burned in parallel, each by every shape in turn: each pixel sees the same
    // burns in the same order as in a single pass.
    let stripe_rows = rows.div_ceil(crate::par::threads()).max(1);
    let mut stripes: Vec<Vec<&mut [T]>> = (0..rows.div_ceil(stripe_rows)).map(|_| Vec::with_capacity(bands)).collect();
    for buf in bufs.iter_mut() {
        for (stripe, part) in stripes.iter_mut().zip(buf.chunks_mut(stripe_rows * cols)) {
            stripe.push(part);
        }
    }
    crate::par::for_each_owned_coarse(stripes, |i, parts| {
        let row0 = i * stripe_rows;
        let nrows = parts.first().map_or(0, |p| p.len() / cols.max(1));
        let mut b = Burner { bufs: parts, row0, rows: nrows, values: &[], cols, dtype, merge, visited: None, fill_visited: false };
        for (v, shape) in shapes {
            if shape.touches(row0, nrows) {
                b.values = &values[*v];
                draw_shape(&mut b, shape, cols as i32, rows as i32, all_touched);
            }
        }
    });
}

fn needs_reprojection(layer: &Layer, crs: &SpatialRef) -> bool {
    let src = SpatialRef::from_layer(layer);
    !src.is_unknown() && !crs.is_unknown() && !src.same_as(crs)
}

/// The value to burn from a feature's field, as GDAL reads it: numbers as they are, text parsed as
/// a number, and 0 for nulls and anything else.
pub(crate) fn attribute_value(f: &Feature, i: usize) -> f64 {
    match f.attributes.get(i) {
        Some(FieldValue::Integer(v)) => *v as f64,
        Some(FieldValue::Float(v)) => *v,
        Some(FieldValue::Boolean(b)) => *b as i64 as f64,
        Some(FieldValue::Text(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Computes the output grid as `gdal_rasterize` does.
fn compute_grid_with(
    first_crs: SpatialRef,
    o: &RasterizeOptions,
    mut layers_extent: impl FnMut() -> Result<(f64, f64, f64, f64)>,
) -> Result<Grid> {
    let crs = match &o.assign_srs {
        Some(s) => s.clone(),
        None => first_crs,
    };
    let (mut nx, mut ny) = o.size.unwrap_or((0, 0));
    if (nx == 0) != (ny == 0) {
        // GDAL computes the missing size from the layers' extent, even with `-te`.
        let e = layers_extent()?;
        let (w, h) = (e.2 - e.0, e.3 - e.1);
        if w == 0.0 || h == 0.0 {
            return Err(Error::InvalidArgument("cannot calculate size from layer extent".into()));
        }
        if nx == 0 {
            nx = (w / (h / ny as f64)) as usize;
        } else {
            ny = (h / (w / nx as f64)) as usize;
        }
    }
    let (mut xres, mut yres) = o.resolution.unwrap_or((0.0, 0.0));
    let mut env = match o.extent {
        Some(e) => e,
        None => {
            let mut e = layers_extent()?;
            if !o.target_aligned && xres != 0.0 && yres != 0.0 {
                e = (e.0 - xres / 2.0, e.1 - yres / 2.0, e.2 + xres / 2.0, e.3 + yres / 2.0);
            }
            e
        }
    };
    if xres == 0.0 && yres == 0.0 {
        if nx == 0 || ny == 0 {
            return Err(Error::InvalidArgument("give the output size or resolution".into()));
        }
        xres = (env.2 - env.0) / nx as f64;
        yres = (env.3 - env.1) / ny as f64;
    } else if o.target_aligned && xres != 0.0 && yres != 0.0 {
        env = ((env.0 / xres).floor() * xres, (env.1 / yres).floor() * yres, (env.2 / xres).ceil() * xres, (env.3 / yres).ceil() * yres);
    }
    if xres == 0.0 || yres == 0.0 {
        return Err(Error::InvalidArgument("could not determine the resolution".into()));
    }
    if nx == 0 && ny == 0 {
        let fx = 0.5 + (env.2 - env.0) / xres;
        let fy = 0.5 + (env.3 - env.1) / yres;
        if !(fx >= 1.0 && fy >= 1.0 && fx < i32::MAX as f64 && fy < i32::MAX as f64) {
            return Err(Error::InvalidArgument(format!("invalid computed output raster size: {fx} x {fy}")));
        }
        nx = fx as usize;
        ny = fy as usize;
    }
    Ok(Grid { geo_transform: [env.0, xres, 0.0, env.3, 0.0, -yres], cols: nx, rows: ny, crs })
}

/// Converts a value to what a pixel of the data type holds, as GDAL's `GDALCopyWord` does:
/// integers are rounded half away from zero and clamped, NaN becomes 0.
fn cast(v: f64, dtype: DataType) -> f64 {
    super::convert_value(v, dtype)
}

/// Sink receiving rasterized points and horizontal scanlines within rows `[row0..row0 + rows)`.
trait ScanlineSink {
    fn row0(&self) -> usize;
    fn rows(&self) -> usize;
    fn point(&mut self, y: i32, x: i32);
    fn scanline(&mut self, y: i32, x_start: i32, x_end: i32);
}

/// Writes burn values into the band buffers (GDAL's `gvBurnPoint` and `gvBurnScanline`).
struct Burner<'a, T> {
    /// Rows `row0..row0 + rows` of each band: pixels outside them are left alone.
    bufs: Vec<&'a mut [T]>,
    row0: usize,
    rows: usize,
    values: &'a [f64],
    cols: usize,
    dtype: DataType,
    merge: MergeAlg,
    /// In add mode, the pixels a geometry already burned, so that it adds once to each.
    visited: Option<HashSet<u64>>,
    fill_visited: bool,
}

impl<T: Pixel> ScanlineSink for Burner<'_, T> {
    #[inline]
    fn row0(&self) -> usize {
        self.row0
    }

    #[inline]
    fn rows(&self) -> usize {
        self.rows
    }

    #[inline]
    fn point(&mut self, y: i32, x: i32) {
        Burner::point(self, y, x);
    }

    #[inline]
    fn scanline(&mut self, y: i32, x_start: i32, x_end: i32) {
        Burner::scanline(self, y, x_start, x_end);
    }
}

impl<T: Pixel> Burner<'_, T> {
    fn burn(&mut self, y: i32, x: i32) {
        let Some(row) = (y as usize).checked_sub(self.row0).filter(|r| *r < self.rows) else { return };
        let idx = row * self.cols + x as usize;
        for (buf, v) in self.bufs.iter_mut().zip(self.values) {
            let px = &mut buf[idx];
            // Values are cast to the data type first, so the buffer's type holds them exactly.
            *px = T::from_f64(match self.merge {
                MergeAlg::Replace => cast(*v, self.dtype),
                MergeAlg::Add => cast(px.to_f64() + v, self.dtype),
            });
        }
    }

    fn point(&mut self, y: i32, x: i32) {
        if let Some(set) = &mut self.visited {
            let key = ((y as u64) << 32) | x as u32 as u64;
            if set.contains(&key) {
                return;
            }
            if self.fill_visited {
                set.insert(key);
            }
        }
        self.burn(y, x);
    }

    fn scanline(&mut self, y: i32, x_start: i32, x_end: i32) {
        if x_start > x_end {
            return;
        }
        let x_start = x_start.max(0);
        let x_end = x_end.min(self.cols as i32 - 1);
        if self.merge == MergeAlg::Replace {
            let Some(row) = (y as usize).checked_sub(self.row0).filter(|r| *r < self.rows) else { return };
            if x_start <= x_end {
                let row = row * self.cols;
                for (buf, v) in self.bufs.iter_mut().zip(self.values) {
                    buf[row + x_start as usize..=row + x_end as usize].fill(T::from_f64(cast(*v, self.dtype)));
                }
            }
            return;
        }
        for x in x_start..=x_end {
            if self.merge == MergeAlg::Add
                && let Some(set) = &self.visited
                && set.contains(&(((y as u64) << 32) | x as u32 as u64))
            {
                continue;
            }
            self.burn(y, x);
        }
    }
}

/// Rings and lines in pixel coordinates: points, with the number of points of each part.
#[derive(Default)]
struct Parts {
    x: Vec<f64>,
    y: Vec<f64>,
    sizes: Vec<usize>,
}

impl Parts {
    fn push(&mut self, coords: impl Iterator<Item = (f64, f64)>) {
        let before = self.x.len();
        let count = coords.size_hint().0;
        self.x.reserve(count);
        self.y.reserve(count);
        for (x, y) in coords {
            self.x.push(x);
            self.y.push(y);
        }
        self.sizes.push(self.x.len() - before);
    }

    /// Adds a ring clockwise and closed, as GDAL has them (drivers may drop the closing point).
    fn push_ring(&mut self, r: &[crate::vector::Coord]) {
        if r.is_empty() {
            return;
        }
        let open = r.first().zip(r.last()).is_some_and(|(a, b)| a.x != b.x || a.y != b.y);
        let closing = open.then(|| (r[0].x, r[0].y));
        let coords = r.iter().map(|c| (c.x, c.y)).chain(closing);
        if is_clockwise(r) {
            self.push(coords);
        } else {
            self.push(coords.rev());
        }
    }
}

/// Collects the geometry's coordinates as GDAL's `GDALCollectRingsFromGeometry` does: lines in
/// reverse order, rings clockwise.
fn collect(g: &Geometry, p: &mut Parts) {
    if g.is_curved() {
        return collect(&g.to_linear(), p);
    }
    match g {
        Geometry::Point(c) => p.push(std::iter::once((c.x, c.y))),
        Geometry::MultiPoint(cs) => cs.iter().for_each(|c| p.push(std::iter::once((c.x, c.y)))),
        Geometry::LineString(cs) => p.push(cs.iter().rev().map(|c| (c.x, c.y))),
        Geometry::MultiLineString(ls) => {
            for cs in ls.iter().filter(|l| !l.is_empty()) {
                p.push(cs.iter().rev().map(|c| (c.x, c.y)));
            }
        }
        Geometry::Polygon { exterior, interiors } => std::iter::once(exterior).chain(interiors).for_each(|r| p.push_ring(&r.0)),
        Geometry::MultiPolygon(ps) => {
            for (e, h) in ps {
                std::iter::once(e).chain(h).for_each(|r| p.push_ring(&r.0));
            }
        }
        Geometry::GeometryCollection(gs) => gs.iter().for_each(|g| collect(g, p)),
        Geometry::CircularString(_)
        | Geometry::CompoundCurve(_)
        | Geometry::CurvePolygon { .. }
        | Geometry::MultiCurve(_)
        | Geometry::MultiSurface(_) => unreachable!("linearized above"),
    }
}

/// Whether a ring turns clockwise, by its signed area.
fn is_clockwise(r: &[crate::vector::Coord]) -> bool {
    let n = r.len();
    if n < 3 {
        return false;
    }
    let mut sum = 0.0;
    for i in 0..n {
        let (a, b) = (&r[i], &r[(i + 1) % n]);
        sum += (b.x - a.x) * (b.y + a.y);
    }
    sum > 0.0
}

/// Burns one geometry (GDAL's `gv_rasterize_one_shape`).
/// A geometry (or, in replace mode, a part of a multi-geometry) in pixel coordinates.
struct Shape {
    geom_type: GeometryType,
    parts: Parts,
    /// The range of its y coordinates.
    y_range: (f64, f64),
}

impl Shape {
    /// Whether burning the shape may touch rows `row0..row0 + rows`.
    fn touches(&self, row0: usize, rows: usize) -> bool {
        let (y0, y1) = self.y_range;
        // Shapes without finite coordinates are burned everywhere, as they would be in one pass.
        !y0.is_finite() || !y1.is_finite() || (y1.floor() + 2.0 >= row0 as f64 && y0.floor() - 2.0 < (row0 + rows) as f64)
    }
}

/// Collects the shapes to burn for a geometry, with the index of its burn values.
fn prepare_shape(g: &Geometry, merge: MergeAlg, inv: &[f64; 4], values: usize, out: &mut Vec<(usize, Shape)>) {
    if g.is_empty() {
        return;
    }
    let lin = g.as_linear();
    let g = lin.as_ref();
    let t = g.geom_type();
    if merge == MergeAlg::Replace
        && matches!(t, GeometryType::MultiLineString | GeometryType::MultiPolygon | GeometryType::GeometryCollection)
    {
        // In replace mode, each part is burned on its own.
        for part in crate::ops::vector_filter::explode(g) {
            prepare_shape(&part, merge, inv, values, out);
        }
        return;
    }
    let mut p = Parts::default();
    collect(g, &mut p);
    // As GDAL's transformer, with its inverse geotransform: x = inv0 + X * inv1, y = inv3 + Y * inv5.
    for (x, y) in p.x.iter_mut().zip(p.y.iter_mut()) {
        *x = inv[0] + *x * inv[1];
        *y = inv[2] + *y * inv[3];
    }
    let mut y_range = (f64::INFINITY, f64::NEG_INFINITY);
    for &y in &p.y {
        if y.is_nan() {
            y_range = (f64::NAN, f64::NAN);
            break;
        }
        y_range = (y_range.0.min(y), y_range.1.max(y));
    }
    if p.y.is_empty() {
        y_range = (f64::NAN, f64::NAN);
    }
    out.push((values, Shape { geom_type: t, parts: p, y_range }));
}

/// Burns a shape.
fn draw_shape<T: Pixel>(b: &mut Burner<T>, s: &Shape, nx: i32, ny: i32, all_touched: bool) {
    let p = &s.parts;
    let add = b.merge == MergeAlg::Add;
    match s.geom_type {
        GeometryType::Point | GeometryType::MultiPoint => image_point(b, nx, ny, p),
        GeometryType::LineString | GeometryType::MultiLineString => {
            if add {
                b.visited = Some(HashSet::new());
                b.fill_visited = true;
            }
            if all_touched {
                image_line_all_touched(b, nx, ny, p, add, false);
            } else {
                image_line(b, nx, ny, p);
            }
        }
        _ => {
            if add {
                b.visited = Some(HashSet::new());
                b.fill_visited = true;
            }
            if all_touched {
                image_line_all_touched(b, nx, ny, p, add, true);
            }
            b.fill_visited = false;
            filled_polygon(b, nx, ny, p, add);
        }
    }
    b.visited = None;
    b.fill_visited = false;
}

/// GDAL's `GDALdllImagePoint`.
fn image_point(b: &mut impl ScanlineSink, nx: i32, ny: i32, p: &Parts) {
    for (&x, &y) in p.x.iter().zip(&p.y) {
        if 0.0 <= x && x < nx as f64 && 0.0 <= y && y < ny as f64 {
            b.point(y as i32, x as i32);
        }
    }
}

fn off_target(x: f64, y: f64, x_end: f64, y_end: f64, nx: i32, ny: i32) -> bool {
    (y < 0.0 && y_end < 0.0) || (y > ny as f64 && y_end > ny as f64) || (x < 0.0 && x_end < 0.0) || (x > nx as f64 && x_end > nx as f64)
}

fn in_int_range(v: f64) -> bool {
    v >= i32::MIN as f64 && v <= i32::MAX as f64
}

/// GDAL's `GDALdllImageLine`: Bresenham, not burning the end of a segment unless it is the last.
fn image_line(b: &mut impl ScanlineSink, nx: i32, ny: i32, p: &Parts) {
    let (nx64, ny64) = (i64::from(nx), i64::from(ny));
    let mut n = 0;
    for &size in &p.sizes {
        for j in 1..size {
            let (x, y, x_end, y_end) = (p.x[n + j - 1], p.y[n + j - 1], p.x[n + j], p.y[n + j]);
            if off_target(x, y, x_end, y_end, nx, ny) || ![x, y, x_end, y_end].into_iter().all(in_int_range) {
                continue;
            }
            let mut ix = x.floor() as i64;
            let mut iy = y.floor() as i64;
            let ix1 = x_end.floor() as i64;
            let iy1 = y_end.floor() as i64;
            let dx = (ix1 - ix).abs();
            let dy = (iy1 - iy).abs();
            let x_step: i64 = if ix > ix1 { -1 } else { 1 };
            let y_step: i64 = if iy > iy1 { -1 } else { 1 };
            if dx >= dy {
                let x_error = dy << 1;
                let y_error = x_error - (dx << 1);
                let mut error = x_error - dx;
                let mut rem = if j != size - 1 { dx - 1 } else { dx };
                if rem < 0 {
                    continue;
                }
                let skip = if x_step > 0 && ix < 0 {
                    (-ix).min(rem + 1)
                } else if x_step < 0 && ix >= nx64 {
                    (ix - (nx64 - 1)).min(rem + 1)
                } else {
                    0
                };
                if skip > rem {
                    continue;
                }
                if skip > 0 {
                    let (minor_steps, next_error) = advance_bresenham(skip, dy, dx);
                    ix += skip * x_step;
                    iy += minor_steps * y_step;
                    error = next_error;
                    rem -= skip;
                }
                while rem >= 0 {
                    if (x_step > 0 && ix >= nx64) || (x_step < 0 && ix < 0) {
                        break;
                    }
                    rem -= 1;
                    if 0 <= ix && ix < nx64 && 0 <= iy && iy < ny64 {
                        b.point(iy as i32, ix as i32);
                    }
                    ix += x_step;
                    if error > 0 {
                        iy += y_step;
                        error += y_error;
                    } else {
                        error += x_error;
                    }
                }
            } else {
                let x_error = dx << 1;
                let y_error = x_error - (dy << 1);
                let mut error = x_error - dy;
                let mut rem = if j != size - 1 { dy - 1 } else { dy };
                if rem < 0 {
                    continue;
                }
                let skip = if y_step > 0 && iy < 0 {
                    (-iy).min(rem + 1)
                } else if y_step < 0 && iy >= ny64 {
                    (iy - (ny64 - 1)).min(rem + 1)
                } else {
                    0
                };
                if skip > rem {
                    continue;
                }
                if skip > 0 {
                    let (minor_steps, next_error) = advance_bresenham(skip, dx, dy);
                    iy += skip * y_step;
                    ix += minor_steps * x_step;
                    error = next_error;
                    rem -= skip;
                }
                while rem >= 0 {
                    if (y_step > 0 && iy >= ny64) || (y_step < 0 && iy < 0) {
                        break;
                    }
                    rem -= 1;
                    if 0 <= ix && ix < nx64 && 0 <= iy && iy < ny64 {
                        b.point(iy as i32, ix as i32);
                    }
                    iy += y_step;
                    if error > 0 {
                        ix += x_step;
                        error += y_error;
                    } else {
                        error += x_error;
                    }
                }
            }
        }
        n += size;
    }
}

/// Fast-forwards Bresenham's error accumulator across `skip` major-axis steps, returning
/// `(minor_steps, next_error)` identical to executing the stepwise loop `skip` times.
///
/// Starting from `error = 2 * minor_delta - major_delta`, each step adds `2 * minor_delta` and
/// subtracts `2 * major_delta` whenever `error > 0`, incrementing the minor axis once per
/// subtraction. After `skip` steps, the final pre-increment error is congruent to
/// `s = skip * 2 * minor_delta - major_delta (mod 2 * major_delta)` and lies in
/// `(-2 * major_delta, 0]`, giving the exact count `m` of minor steps taken.
fn advance_bresenham(skip: i64, minor_delta: i64, major_delta: i64) -> (i64, i64) {
    debug_assert!(skip > 0 && major_delta > 0 && minor_delta >= 0);
    let minor_err = minor_delta << 1;
    let s = i128::from(skip) * i128::from(minor_err) - i128::from(major_delta);
    let denom = i128::from(major_delta) * 2;
    let (m, u) = if s <= 0 {
        (0i128, s)
    } else {
        let m = (s - 1) / denom + 1;
        (m, s - m * denom)
    };
    (m as i64, (u as i64) + minor_err)
}

/// GDAL's `GDALdllImageLineAllTouched`: every pixel a segment passes through.
fn image_line_all_touched<B: ScanlineSink>(b: &mut B, nx: i32, ny: i32, p: &Parts, avoid_same: bool, intersect_only: bool) {
    const EPSILON_INTERSECT_ONLY: f64 = 1e-4;
    let (nxf, nyf) = (nx as f64, ny as f64);
    let mut n = 0;
    for &size in &p.sizes {
        let mut last_burnt: HashSet<(i32, i32)>;
        let mut new_burnt: HashSet<(i32, i32)> = HashSet::new();
        let burn = |b: &mut B, last: &HashSet<(i32, i32)>, new: &mut HashSet<(i32, i32)>, iy: i32, ix: i32, check_new: bool| {
            if avoid_same {
                let yx = (iy, ix);
                if last.contains(&yx) || (check_new && new.contains(&yx)) {
                    return;
                }
                new.insert(yx);
            }
            b.point(iy, ix);
        };
        for j in 1..size {
            last_burnt = std::mem::take(&mut new_burnt);
            let (mut x, mut y, mut x_end, mut y_end) = (p.x[n + j - 1], p.y[n + j - 1], p.x[n + j], p.y[n + j]);
            if off_target(x, y, x_end, y_end, nx, ny) || ![x, y, x_end, y_end].into_iter().all(in_int_range) {
                continue;
            }
            if x > x_end {
                std::mem::swap(&mut x, &mut x_end);
                std::mem::swap(&mut y, &mut y_end);
            }
            // Vertical lines.
            if (x - x_end).abs() < 0.01 {
                if intersect_only
                    && (x - x.round()).abs() < EPSILON_INTERSECT_ONLY
                    && (x_end - x_end.round()).abs() < EPSILON_INTERSECT_ONLY
                {
                    continue;
                }
                if y_end < y {
                    std::mem::swap(&mut y, &mut y_end);
                }
                let ix = x_end.floor() as i32;
                let mut iy = y.floor() as i32;
                let mut iy_end = (y_end - EPSILON_INTERSECT_ONLY).floor() as i32;
                if ix < 0 || ix >= nx {
                    continue;
                }
                iy = iy.max(0);
                if iy_end >= ny {
                    iy_end = ny - 1;
                }
                while iy <= iy_end {
                    burn(b, &last_burnt, &mut new_burnt, iy, ix, false);
                    iy += 1;
                }
                continue;
            }
            // Horizontal lines.
            if (y - y_end).abs() < 0.01 {
                if intersect_only
                    && (y - y.round()).abs() < EPSILON_INTERSECT_ONLY
                    && (y_end - y_end.round()).abs() < EPSILON_INTERSECT_ONLY
                {
                    continue;
                }
                if x_end < x {
                    std::mem::swap(&mut x, &mut x_end);
                }
                let mut ix = x.floor() as i32;
                let iy = y.floor() as i32;
                let mut ix_end = (x_end - EPSILON_INTERSECT_ONLY).floor() as i32;
                if iy < 0 || iy >= ny {
                    continue;
                }
                ix = ix.max(0);
                if ix_end >= nx {
                    ix_end = nx - 1;
                }
                while ix <= ix_end {
                    burn(b, &last_burnt, &mut new_burnt, iy, ix, false);
                    ix += 1;
                }
                continue;
            }
            // General case: left to right, sloped.
            let slope = (y_end - y) / (x_end - x);
            (x, y, x_end) = clip_all_touched_segment(x, y, x_end, y_end, nxf, nyf, slope);
            while x >= 0.0 && x < x_end {
                let ix = x.floor() as i32;
                let iy = y.floor() as i32;
                if iy >= 0 && iy < ny {
                    burn(b, &last_burnt, &mut new_burnt, iy, ix, true);
                }
                let mut step_x = (x + 1.0).floor() - x;
                let mut step_y = step_x * slope;
                if (y + step_y).floor() as i32 == iy {
                    x += step_x;
                    y += step_y;
                } else if slope < 0.0 {
                    step_y = iy as f64 - y;
                    if step_y > -0.000000001 {
                        step_y = -0.000000001;
                    }
                    step_x = step_y / slope;
                    x += step_x;
                    y += step_y;
                } else {
                    step_y = (iy + 1) as f64 - y;
                    if step_y < 0.000000001 {
                        step_y = 0.000000001;
                    }
                    step_x = step_y / slope;
                    x += step_x;
                    y += step_y;
                }
            }
        }
        n += size;
    }
}

/// Clips a left-to-right sloped segment to the raster bounds `[0, nxf] x [0, nyf]`,
/// matching GDAL 3.13.3's `GDALdllImageLineAllTouched`.
fn clip_all_touched_segment(mut x: f64, mut y: f64, mut x_end: f64, mut y_end: f64, nxf: f64, nyf: f64, slope: f64) -> (f64, f64, f64) {
    if x_end > nxf {
        y_end -= (x_end - nxf) * slope;
        x_end = nxf;
    }
    if x < 0.0 {
        y += (0.0 - x) * slope;
        x = 0.0;
    }
    if y_end > y {
        if y < 0.0 {
            x += (0.0 - y) / slope;
            y = 0.0;
        }
        if y_end >= nyf {
            x_end = x + (nyf - y) / slope;
            if x_end > nxf {
                x_end = nxf;
            }
        }
    } else {
        if y >= nyf {
            x += (nyf - y) / slope;
            y = nyf;
        }
        if y_end < 0.0 {
            x_end -= (y_end - 0.0) / slope;
        }
    }
    (x, y, x_end)
}

/// GDAL's `GDALdllImageFilledPolygon`: even-odd scanline filling, pixel centres inside.
fn filled_polygon<B: ScanlineSink>(b: &mut B, nx: i32, ny: i32, p: &Parts, avoid_same: bool) {
    let Some((miny, maxy)) = polygon_rows(b, ny, p) else { return };
    // For small polygons or short stripes, scanning the points directly costs less than
    // building and sorting edge events. The scalar loop also retains its handling of nonfinite y.
    if p.x.len() >= 32
        && maxy - miny >= 8
        && p.y.iter().all(|y| y.is_finite())
        && filled_polygon_active(b, nx, p, avoid_same, miny, maxy).is_ok()
    {
        return;
    }
    filled_polygon_scalar(b, nx, p, avoid_same, miny, maxy);
}

fn polygon_rows<B: ScanlineSink>(b: &B, ny: i32, p: &Parts) -> Option<(i32, i32)> {
    let &first = p.y.first()?;
    let (mut dminy, mut dmaxy) = (first, first);
    for &y in &p.y[1..] {
        if y < dminy {
            dminy = y;
        } else if y > dmaxy {
            dmaxy = y;
        }
    }
    let miny = dminy.max(0.0) as i32;
    let maxy = dmaxy.min((ny - 1) as f64) as i32;
    let miny = miny.max(b.row0() as i32);
    let maxy = maxy.min((b.row0() + b.rows()) as i32 - 1);
    (miny <= maxy).then_some((miny, maxy))
}

/// The edges in ring order, including the edge from the last point to the first.
fn polygon_edges(p: &Parts) -> impl Iterator<Item = (usize, usize)> + '_ {
    let (mut part, mut offset) = (0, 0);
    (0..p.x.len()).map(move |i| {
        if i == offset + p.sizes[part] {
            offset += p.sizes[part];
            part += 1;
        }
        (if i == offset { offset + p.sizes[part] - 1 } else { i - 1 }, i)
    })
}

fn polygon_intersection(p: &Parts, dy: f64, lower: usize, upper: usize) -> i32 {
    let (dy1, dy2) = (p.y[lower], p.y[upper]);
    let (dx1, dx2) = (p.x[lower], p.x[upper]);
    let intersect = ((dy - dy1) * (dx2 - dx1) / (dy2 - dy1) + dx1).clamp(i32::MIN as f64, i32::MAX as f64);
    (intersect + 0.5).floor() as i32
}

#[derive(Default)]
struct PolygonScanline {
    crossings: Vec<i32>,
    horizontal: Vec<i32>,
}

impl PolygonScanline {
    fn horizontal<B: ScanlineSink>(&mut self, b: &mut B, y: i32, nx: i32, x1: f64, x2: f64, avoid_same: bool) {
        // Horizontal segments at the bottom of the polygon are filled on their own.
        if x1 > x2 {
            let h1 = (x2 + 0.5).floor();
            let h2 = (x1 + 0.5).floor();
            if h1 > (nx - 1) as f64 || h2 <= 0.0 {
                return;
            }
            let h1 = h1.max(0.0) as i32;
            let h2 = h2.min(nx as f64) as i32;
            if avoid_same {
                self.horizontal.extend([h1, h2]);
            } else {
                b.scanline(y, h1, h2 - 1);
            }
        }
    }

    fn fill<B: ScanlineSink>(&mut self, b: &mut B, y: i32, nx: i32) {
        let ints = &mut self.crossings;
        ints.sort_unstable();
        self.horizontal.sort_unstable();
        for pair in ints.as_chunks::<2>().0 {
            if pair[0] < nx && pair[1] > 0 {
                b.scanline(y, pair[0], pair[1] - 1);
            }
        }
        let mut i = 0;
        for pair in self.horizontal.as_chunks::<2>().0 {
            if pair[0] < nx && pair[1] > 0 {
                while i + 1 < ints.len() && ints[i] < pair[0] {
                    i += 2;
                }
                if i + 1 >= ints.len() || ints[i] != pair[0] {
                    b.scanline(y, pair[0], pair[1] - 1);
                }
            }
        }
        ints.clear();
        self.horizontal.clear();
    }
}

fn filled_polygon_scalar<B: ScanlineSink>(b: &mut B, nx: i32, p: &Parts, avoid_same: bool, miny: i32, maxy: i32) {
    let mut scanline = PolygonScanline { crossings: Vec::with_capacity(p.x.len()), horizontal: Vec::new() };
    for y in miny..=maxy {
        let dy = y as f64 + 0.5;
        for (from, to) in polygon_edges(p) {
            let (y1, y2) = (p.y[from], p.y[to]);
            if (y1 < dy && y2 < dy) || (y1 > dy && y2 > dy) {
                continue;
            }
            let (lower, upper) = if y1 < y2 {
                (from, to)
            } else if y1 > y2 {
                (to, from)
            } else {
                scanline.horizontal(b, y, nx, p.x[from], p.x[to], avoid_same);
                continue;
            };
            if dy < p.y[upper] && dy >= p.y[lower] {
                scanline.crossings.push(polygon_intersection(p, dy, lower, upper));
            }
        }
        scanline.fill(b, y, nx);
    }
}

struct PolygonEdge {
    first_row: i32,
    /// Exclusive for crossings. Equal to `first_row` for a horizontal segment.
    end_row: i32,
    from: usize,
    to: usize,
}

fn filled_polygon_active<B: ScanlineSink>(
    b: &mut B,
    nx: i32,
    p: &Parts,
    avoid_same: bool,
    miny: i32,
    maxy: i32,
) -> std::result::Result<(), TryReserveError> {
    // A crossing is visible at absolute centers in [lower_y, upper_y). Subtracting 0.5
    // before taking the ceiling is exact around each representable raster row center.
    let center_row = |y: f64| ((y - 0.5).ceil() as i32).clamp(miny, maxy + 1);
    let mut edges = Vec::new();
    let mut horizontal_count = 0;
    for (from, to) in polygon_edges(p) {
        let (y1, y2) = (p.y[from], p.y[to]);
        if y1 == y2 {
            let row = center_row(y1);
            if row <= maxy && row as f64 + 0.5 == y1 && p.x[from] > p.x[to] {
                edges.try_reserve(1)?;
                horizontal_count += 1;
                edges.push(PolygonEdge { first_row: row, end_row: row, from, to });
            }
            continue;
        }
        let (from, to) = if y1 < y2 { (from, to) } else { (to, from) };
        let (first_row, end_row) = (center_row(p.y[from]), center_row(p.y[to]));
        if first_row < end_row {
            edges.try_reserve(1)?;
            edges.push(PolygonEdge { first_row, end_row, from, to });
        }
    }
    // For shared rows, horizontal segments are emitted in their original ring order.
    edges.sort_unstable_by_key(|edge| (edge.first_row, edge.to));
    let mut pending = edges.iter().peekable();
    let mut active = Vec::new();
    let mut scanline = PolygonScanline::default();
    // Reserve all required scratch before touching any pixels, so allocation failure can
    // fall back to scanning the polygon directly without repeating earlier burns.
    let crossing_count = edges.len() - horizontal_count;
    active.try_reserve(crossing_count)?;
    scanline.crossings.try_reserve(crossing_count)?;
    if avoid_same {
        scanline.horizontal.try_reserve(horizontal_count.saturating_mul(2))?;
    }
    for y in miny..=maxy {
        while let Some(edge) = pending.next_if(|edge| edge.first_row == y) {
            if edge.first_row == edge.end_row {
                scanline.horizontal(b, y, nx, p.x[edge.from], p.x[edge.to], avoid_same);
            } else {
                active.push(edge);
            }
        }
        let dy = y as f64 + 0.5;
        active.retain(|edge| {
            if y >= edge.end_row {
                return false;
            }
            scanline.crossings.push(polygon_intersection(p, dy, edge.from, edge.to));
            true
        });
        scanline.fill(b, y, nx);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{Coord, FieldDef, FieldType};

    fn layer(geoms: Vec<Geometry>) -> Layer {
        let mut l = Layer::new("t");
        l.schema.add_field(FieldDef::new("v", FieldType::Integer));
        for (i, g) in geoms.into_iter().enumerate() {
            l.features.push(Feature { fid: i as u64, geometry: Some(g), attributes: vec![FieldValue::Integer(i as i64 + 1)] });
        }
        l
    }

    fn grid(cols: usize, rows: usize) -> Grid {
        Grid { geo_transform: [0.0, 1.0, 0.0, rows as f64, 0.0, -1.0], cols, rows, crs: SpatialRef::default() }
    }

    fn pixels(r: &RasterDataset) -> Vec<f64> {
        r.raster.band_to_vec_f64(0)
    }

    #[test]
    fn background_retains_exact_integer_samples_and_metadata() {
        let layers = [layer(vec![Geometry::multi_point(vec![Coord::xy(1.5, 1.5)])])];
        let mut background = rasterize(
            &layers,
            &RasterizeOptions { burn_values: vec![1.0, 2.0], grid: Some(grid(4, 4)), data_type: Some(DataType::U64), ..Default::default() },
        )
        .unwrap();
        let exact = (1_u64 << 60) + 1;
        if let RasterData::U64(v) = &mut background.raster.data {
            v.fill(exact);
        }
        background.raster.metadata.push(("purpose".into(), "elevation".into()));
        background.raster.metadata.push(("STATISTICS_MINIMUM".into(), exact.to_string()));
        background.band_metadata.push(crate::BandMetadata {
            items: vec![("STATISTICS_MINIMUM".into(), exact.to_string()), ("SOURCE".into(), "dem".into())],
            ..Default::default()
        });
        let out = rasterize_on(&background, &layers, &RasterizeOptions { attribute: Some("v".into()), ..Default::default() }).unwrap();
        let RasterData::U64(v) = &out.raster.data else { panic!("type changed") };
        for band in 0..2 {
            for i in 0..16 {
                assert_eq!(v[band * 16 + i], if i == 9 { 1 } else { exact });
            }
        }
        assert_eq!(out.raster.metadata, vec![("purpose".into(), "elevation".into())]);
        assert_eq!(out.band_metadata[0].items, vec![("SOURCE".into(), "dem".into())]);
        assert_eq!(background.raster.metadata.len(), 2);
        assert_eq!(out.geo_transform(), background.geo_transform());
        assert_eq!(out.has_nodata, background.has_nodata);
        let RasterData::U64(v) = &background.raster.data else { unreachable!() };
        assert!(v.iter().all(|v| *v == exact));
    }

    #[test]
    fn background_adds_signed_values_once_per_feature() {
        let layers = [layer(vec![Geometry::line_string(vec![Coord::xy(0.5, 1.5), Coord::xy(3.5, 1.5), Coord::xy(0.5, 1.5)])])];
        let background = rasterize(
            &layers,
            &RasterizeOptions {
                burn_values: vec![10.0],
                init: vec![10.0],
                grid: Some(grid(4, 4)),
                data_type: Some(DataType::F32),
                ..Default::default()
            },
        )
        .unwrap();
        let out =
            rasterize_on(&background, &layers, &RasterizeOptions { burn_values: vec![-2.5], merge: MergeAlg::Add, ..Default::default() })
                .unwrap();
        assert_eq!(pixels(&out), [vec![10.0; 8], vec![7.5; 4], vec![10.0; 4]].concat());
    }

    #[test]
    fn background_refuses_creation_options_and_rotated_grids() {
        let layers = [layer(vec![Geometry::multi_point(vec![Coord::xy(1.5, 1.5)])])];
        let mut background =
            rasterize(&layers, &RasterizeOptions { burn_values: vec![1.0], grid: Some(grid(4, 4)), ..Default::default() }).unwrap();
        let options = RasterizeOptions { burn_values: vec![1.0], ..Default::default() };
        assert!(rasterize_on(&background, &layers, &RasterizeOptions { init: vec![0.0], ..options.clone() }).is_err());
        assert!(rasterize_on(&background, &layers, &RasterizeOptions { burn_values: vec![1.0, 2.0], ..options.clone() }).is_err());
        background.set_geo_transform([0.0, 1.0, 0.1, 4.0, 0.0, -1.0]);
        assert!(rasterize_on(&background, &layers, &options).is_err());
    }

    /// GDAL 3.13.3's GeoTIFF background is nodata unless -init overrides it.
    #[test]
    fn background_uses_nodata_unless_initialized_explicitly() {
        let layers = [layer(vec![Geometry::multi_point(vec![Coord::xy(1.5, 1.5)])])];
        let options = RasterizeOptions {
            burn_values: vec![7.0, 9.0],
            grid: Some(grid(3, 2)),
            data_type: Some(DataType::I16),
            nodata: Some(-1.0),
            ..Default::default()
        };
        let out = rasterize(&layers, &options).unwrap();
        assert_eq!(out.nodata(), Some(-1.0));
        assert_eq!(out.raster.data.to_f64_vec(), [-1.0, 7.0, -1.0, -1.0, -1.0, -1.0, -1.0, 9.0, -1.0, -1.0, -1.0, -1.0]);
        for o in [RasterizeOptions { init: vec![0.0], ..options.clone() }, RasterizeOptions { nodata: None, ..options.clone() }] {
            let out = rasterize(&layers, &o).unwrap();
            assert_eq!(out.raster.data.to_f64_vec(), [0.0, 7.0, 0.0, 0.0, 0.0, 0.0, 0.0, 9.0, 0.0, 0.0, 0.0, 0.0]);
        }
        let out = rasterize(&layers, &RasterizeOptions { merge: MergeAlg::Add, ..options.clone() }).unwrap();
        assert_eq!(pixels(&out), [-1.0, 6.0, -1.0, -1.0, -1.0, -1.0]);
        let out = rasterize(&layers, &RasterizeOptions { nodata: Some(f64::NAN), data_type: Some(DataType::F32), ..options }).unwrap();
        assert!(out.raster.data.to_f64_vec().iter().enumerate().all(|(i, &v)| if i == 1 {
            v == 7.0
        } else if i == 7 {
            v == 9.0
        } else {
            v.is_nan()
        }));
    }

    #[test]
    fn refuses_nodata_outside_the_output_type() {
        let layers = [layer(vec![Geometry::multi_point(vec![Coord::xy(1.5, 1.5)])])];
        for (dtype, nodata) in [
            (DataType::F32, 1e39),
            (DataType::F32, -1e39),
            (DataType::F32, f32::MAX as f64 * (1.0 + f64::EPSILON)),
            (DataType::I16, f64::NAN),
            (DataType::U8, -1.0),
            (DataType::I16, 1.5),
            (DataType::I16, f64::INFINITY),
            (DataType::U64, 2f64.powi(64)),
            (DataType::I64, 2f64.powi(63)),
        ] {
            let options = RasterizeOptions {
                burn_values: vec![7.0],
                grid: Some(grid(3, 2)),
                data_type: Some(dtype),
                nodata: Some(nodata),
                ..Default::default()
            };
            assert!(matches!(rasterize(&layers, &options), Err(Error::InvalidArgument(message)) if message.contains("not representable")));
        }
        for (dtype, nodata) in [
            (DataType::U8, 255.0),
            (DataType::I16, -32768.0),
            (DataType::I64, -2f64.powi(63)),
            (DataType::F32, f32::MAX as f64),
            (DataType::F32, f64::INFINITY),
            (DataType::F64, 1e39),
        ] {
            let options = RasterizeOptions {
                burn_values: vec![7.0],
                grid: Some(grid(3, 2)),
                data_type: Some(dtype),
                nodata: Some(nodata),
                ..Default::default()
            };
            let result = rasterize(&layers, &options).unwrap();
            assert_eq!(pixels(&result)[0], nodata);
            assert_eq!(result.nodata(), Some(nodata));
        }
    }

    /// A ring's points are listed clockwise and closed, whichever way it turns and whether or not it is closed.
    #[test]
    fn rings_are_listed_clockwise_and_closed() {
        let clockwise = [(0.0, 0.0), (0.0, 2.0), (3.0, 2.0), (3.0, 0.0)];
        let mut other = clockwise;
        other.reverse();
        let ring = |points: &[(f64, f64)]| points.iter().map(|&(x, y)| crate::vector::Coord::xy(x, y)).collect::<Vec<_>>();
        for open in [clockwise, other] {
            let list = |points: &[(f64, f64)]| {
                let mut p = Parts::default();
                p.push_ring(&ring(points));
                assert_eq!(p.sizes, [5]);
                p.x.into_iter().zip(p.y).collect::<Vec<_>>()
            };
            let points = list(&open);
            assert_eq!(list(&[&open[..], &open[..1]].concat()), points);
            assert_eq!(points[0], points[4]);
            assert!(is_clockwise(&ring(&points)) && open.iter().all(|p| points.contains(p)), "{points:?}");
        }
    }

    #[test]
    fn polygon_with_hole_by_pixel_centres() {
        let ring = |x0: f64, y0: f64, x1: f64, y1: f64| {
            vec![Coord::xy(x0, y0), Coord::xy(x1, y0), Coord::xy(x1, y1), Coord::xy(x0, y1), Coord::xy(x0, y0)]
        };
        let poly = Geometry::polygon(ring(0.6, 0.6, 5.4, 5.4), vec![ring(2.0, 2.0, 4.0, 4.0)]);
        let o = RasterizeOptions { burn_values: vec![1.0], grid: Some(grid(6, 6)), data_type: Some(DataType::U8), ..Default::default() };
        let r = rasterize(&[layer(vec![poly.clone()])], &o).unwrap();
        // Rows top-down: centres 0.5 and 5.5 are outside; the hole covers centres 2.5 and 3.5.
        #[rustfmt::skip]
        let expected: [i32; 36] = [
            0, 0, 0, 0, 0, 0,
            0, 1, 1, 1, 1, 0,
            0, 1, 0, 0, 1, 0,
            0, 1, 0, 0, 1, 0,
            0, 1, 1, 1, 1, 0,
            0, 0, 0, 0, 0, 0,
        ];
        assert_eq!(pixels(&r), expected.iter().map(|&v| v as f64).collect::<Vec<_>>());
        let o = RasterizeOptions { all_touched: true, ..o };
        let r = rasterize(&[layer(vec![poly])], &o).unwrap();
        assert_eq!(pixels(&r).iter().filter(|&&v| v == 1.0).count(), 36 - 4);
    }

    type FillPolygon = fn(&mut Burner<i16>, i32, i32, &Parts, bool);

    fn draw_polygon_stripes(
        parts: &Parts,
        row0: usize,
        stripe_rows: usize,
        merge: MergeAlg,
        all_touched: bool,
        fill: FillPolygon,
    ) -> [Vec<i16>; 2] {
        let (cols, rows) = (24, 48);
        let ny = (row0 + rows) as i32;
        let mut bands = [vec![-3; cols * rows], vec![10; cols * rows]];
        let [first, second] = &mut bands;
        for (stripe, (a, c)) in first.chunks_mut(cols * stripe_rows).zip(second.chunks_mut(cols * stripe_rows)).enumerate() {
            let add = merge == MergeAlg::Add;
            let mut b = Burner {
                rows: a.len() / cols,
                bufs: vec![a, c],
                row0: row0 + stripe * stripe_rows,
                values: &[3.5, -10.25],
                cols,
                dtype: DataType::I16,
                merge,
                visited: add.then(HashSet::new),
                fill_visited: add,
            };
            if all_touched {
                image_line_all_touched(&mut b, cols as i32, ny, parts, add, true);
            }
            b.fill_visited = false;
            fill(&mut b, cols as i32, ny, parts, add);
        }
        bands
    }

    fn draw_polygon_scalar(b: &mut Burner<i16>, nx: i32, ny: i32, p: &Parts, add: bool) {
        if let Some((miny, maxy)) = polygon_rows(b, ny, p) {
            filled_polygon_scalar(b, nx, p, add, miny, maxy);
        }
    }

    fn draw_polygon_active(b: &mut Burner<i16>, nx: i32, ny: i32, p: &Parts, add: bool) {
        if let Some((miny, maxy)) = polygon_rows(b, ny, p) {
            filled_polygon_active(b, nx, p, add, miny, maxy).unwrap();
        }
    }

    fn compare_polygon_fill(parts: &Parts, row0: usize, fill: FillPolygon) {
        // At large origins, test polygon filling in isolation from the all-touched line walker.
        let all_touched_options: &[bool] = if row0 == 0 { &[false, true] } else { &[false] };
        for merge in [MergeAlg::Replace, MergeAlg::Add] {
            for &all_touched in all_touched_options {
                let expected = draw_polygon_stripes(parts, row0, 48, merge, all_touched, draw_polygon_scalar);
                for stripe_rows in [48, 11, 4] {
                    assert_eq!(
                        draw_polygon_stripes(parts, row0, stripe_rows, merge, all_touched, fill),
                        expected,
                        "row origin {row0}, stripe height {stripe_rows}, {merge:?}, all touched {all_touched}",
                    );
                }
            }
        }
    }

    #[test]
    fn active_edges_match_scalar_at_pixel_centers_and_stripe_boundaries() {
        for row0 in [0, 1 << 30] {
            let y = row0 as f64;
            let left = 6.5_f64;
            let right = 18.5_f64;
            let mut parts = Parts::default();
            // Rings share horizontal spans at row centers. The outer ring is clipped on both sides.
            parts.push([(-4.0, y - 1.0), (26.0, y - 1.0), (right.next_up(), y + 37.5), (-6.0, y + 37.5)].into_iter());
            for (low, high) in [(y + 3.5, y + 10.5), (y + 10.5, y + 20.5), (y + 20.5, y + 24.5)] {
                for (a, c) in [(low.next_down(), high.next_down()), (low, high), (low.next_up(), high.next_up())] {
                    parts.push([(left.next_down(), a), (right, a), (left, c), (2.5, c)].into_iter());
                    parts.push([(right, a), (21.5, a), (21.5, c), (left, c)].into_iter().rev());
                }
            }
            parts.push([(left, y + 10.5)].into_iter());
            parts.push([(left, y + 14.5), (right, y + 14.5), (left, y + 14.5)].into_iter());
            parts.push([(f64::NEG_INFINITY, y + 17.5), (f64::NAN, y + 33.5), (right, y + 33.5)].into_iter());
            compare_polygon_fill(&parts, row0, draw_polygon_active);
        }
    }

    #[test]
    fn active_edges_match_scalar_on_randomized_rings() {
        // A fixed generator exercises varying edge start/end rows and intersection order.
        let mut state = 17_u64;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 32) as u32
        };
        for n in 32..96 {
            let mut parts = Parts::default();
            for (cx, cy, rx, ry) in [(12.0, 24.0, 15.0, 30.0), (12.0, 24.0, 5.0, 8.0), (23.0, 36.0, 8.0, 19.0)] {
                let mut ring: Vec<_> = (0..n)
                    .map(|i| {
                        let angle = std::f64::consts::TAU * f64::from(i) / f64::from(n);
                        let radius = 0.60 + f64::from(next() % 41) / 100.0;
                        let (x, y) = (cx + rx * radius * angle.cos(), cy + ry * radius * angle.sin());
                        (x.floor() + 0.5, y.floor() + 0.5)
                    })
                    .collect();
                if next().is_multiple_of(2) {
                    ring.reverse();
                }
                parts.push(ring.into_iter());
            }
            compare_polygon_fill(&parts, 0, draw_polygon_active);
        }
    }

    #[test]
    fn nonfinite_polygon_rows_retain_scalar_behavior() {
        let mut parts = Parts::default();
        parts.push([(3.0, 2.5)].into_iter().chain((0..40).map(|i| (17.0, f64::from(i) + 0.5))));
        parts.push([(6.0, f64::NAN), (14.0, 28.5), (16.0, f64::INFINITY), (2.0, 4.5)].into_iter());
        compare_polygon_fill(&parts, 0, |b, nx, ny, p, add| filled_polygon(b, nx, ny, p, add));
    }

    #[test]
    fn lines_points_attribute_and_add() {
        let line = Geometry::line_string(vec![Coord::xy(0.5, 0.5), Coord::xy(3.5, 0.5)]);
        let pts = Geometry::multi_point(vec![Coord::xy(0.5, 3.5), Coord::xy(9.0, 9.0)]);
        let o = RasterizeOptions { attribute: Some("V".into()), grid: Some(grid(4, 4)), init: vec![-1.0], ..Default::default() };
        let r = rasterize(&[layer(vec![line.clone(), pts])], &o).unwrap();
        let px = pixels(&r);
        assert_eq!(&px[12..16], &[1.0, 1.0, 1.0, 1.0]);
        assert_eq!(px[0], 2.0);
        assert_eq!(px.iter().filter(|&&v| v == -1.0).count(), 11);
        // Adding: two overlapping lines sum, but a line adds once to each pixel.
        let o = RasterizeOptions { burn_values: vec![2.0], grid: Some(grid(4, 4)), merge: MergeAlg::Add, ..Default::default() };
        let back = Geometry::line_string(vec![Coord::xy(0.5, 0.5), Coord::xy(3.5, 0.5), Coord::xy(0.5, 0.5)]);
        let r = rasterize(&[layer(vec![line, back])], &o).unwrap();
        assert_eq!(&pixels(&r)[12..16], &[4.0, 4.0, 4.0, 4.0]);
    }

    #[test]
    fn grid_like_gdal() {
        let l = layer(vec![Geometry::line_string(vec![Coord::xy(0.0, 0.0), Coord::xy(10.0, 5.0)])]);
        let o = RasterizeOptions { burn_values: vec![1.0], resolution: Some((1.0, 1.0)), ..Default::default() };
        let r = rasterize(std::slice::from_ref(&l), &o).unwrap();
        // The extent grows by half a pixel on each side.
        assert_eq!(r.geo_transform(), [-0.5, 1.0, 0.0, 5.5, 0.0, -1.0]);
        assert_eq!((r.raster.cols, r.raster.rows), (11, 6));
        let o = RasterizeOptions { burn_values: vec![1.0], size: Some((20, 0)), ..Default::default() };
        let r = rasterize(std::slice::from_ref(&l), &o).unwrap();
        assert_eq!((r.raster.cols, r.raster.rows), (20, 10));
        let o = RasterizeOptions { burn_values: vec![1.0], resolution: Some((3.0, 3.0)), target_aligned: true, ..Default::default() };
        let r = rasterize(&[l], &o).unwrap();
        assert_eq!(r.geo_transform(), [0.0, 3.0, 0.0, 6.0, 0.0, -3.0]);
        assert_eq!(cast(2.5, DataType::U8), 3.0);
        assert_eq!(cast(-2.5, DataType::I16), -3.0);
        assert_eq!(cast(300.0, DataType::U8), 255.0);
    }

    #[test]
    fn advance_bresenham_matches_stepwise_loop() {
        for major in 1..=25i64 {
            for minor in 0..=major {
                let minor_err = minor << 1;
                let major_err = minor_err - (major << 1);
                let mut error = minor_err - major;
                let mut minor_steps = 0i64;
                for skip in 1..=major {
                    if error > 0 {
                        minor_steps += 1;
                        error += major_err;
                    } else {
                        error += minor_err;
                    }
                    assert_eq!(
                        advance_bresenham(skip, minor, major),
                        (minor_steps, error),
                        "mismatch for major={major}, minor={minor}, skip={skip}"
                    );
                }
            }
        }
    }

    #[test]
    fn all_touched_clips_steep_line_exiting_bottom_edge() {
        // Clipping a steep segment exiting y >= nyf must shorten x_end back to y == nyf.
        let (x, y, x_end) = clip_all_touched_segment(0.0, 0.0, 5.0, 50.0, 10.0, 10.0, 10.0);
        assert_eq!((x, y), (0.0, 0.0));
        assert!((x_end - 1.0).abs() < 1e-12, "expected x_end=1.0, got {x_end}");
        // Short visible interval near bottom edge stays positive even with huge y_end.
        let slope = (2_000_000_000.0 - 9.999999999) / 1.0;
        let (x, _, x_end) = clip_all_touched_segment(0.0, 9.999999999, 1.0, 2_000_000_000.0, 10.0, 10.0, slope);
        assert!(x_end > x, "expected positive clipped interval, got x={x}, x_end={x_end}");

        // End-to-end rasterization of a steep line exiting y >= ny on a 10 x 10 grid.
        // Pixel coords for grid(10, 10): x_px = x, y_px = 10 - y. With the old sign bug,
        // x_end grew past nx and looped ~2e9 times over out-of-bounds rows; with the fix,
        // clipping stops at y == ny in 10 steps.
        let line = Geometry::line_string(vec![Coord::xy(0.0, 10.0), Coord::xy(1.0, 10.0 - 2_000_000_000.0)]);
        let o = RasterizeOptions { burn_values: vec![1.0], grid: Some(grid(10, 10)), all_touched: true, ..Default::default() };
        let r = rasterize(&[layer(vec![line])], &o).unwrap();
        let px = pixels(&r);
        // Every row in column 0 is touched; column 1 is never reached before y >= 10.
        for row in 0..10 {
            assert_eq!(px[row * 10], 1.0, "row {row} col 0");
            assert_eq!(px[row * 10 + 1], 0.0, "row {row} col 1");
        }
    }

    #[test]
    fn rejects_zero_pixel_size_grid() {
        let mut g = grid(4, 4);
        g.geo_transform[1] = 0.0;
        let l = layer(vec![Geometry::point(1.0, 1.0)]);
        let o = RasterizeOptions { burn_values: vec![1.0], grid: Some(g), ..Default::default() };
        assert!(matches!(rasterize(&[l], &o), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn burned_runs_equal_the_rasterized_mask() {
        // Pixel-space zones as `zonal` places them, a grid of half-unit cells, and a grid tall
        // enough for bands of rows (`scale` pixels a unit).
        for (gt, scale) in
            [([3.0, 1.0, 0.0, -2.0, 0.0, -1.0], 1.0), ([100.0, 0.5, 0.0, 50.0, 0.0, -0.5], 1.0), ([3.0, 0.05, 0.0, -2.0, 0.0, -0.05], 20.0)]
        {
            let (cols, rows) = ((29.0 * scale) as usize, (37.0 * scale) as usize);
            let c = |x: f64, y: f64| Coord::xy(gt[0] + x * scale * gt[1], gt[3] + y * scale * gt[5]);
            let ring = |pts: &[(f64, f64)]| pts.iter().map(|&(x, y)| c(x, y)).collect::<Vec<_>>();
            let square = ring(&[(2.5, 3.5), (12.25, 3.5), (12.25, 14.0), (2.5, 14.0), (2.5, 3.5)]);
            let hole = ring(&[(5.0, 6.0), (9.0, 6.0), (7.0, 11.0), (5.0, 6.0)]);
            let triangle = ring(&[(15.3, 20.1), (28.7, 22.9), (17.2, 35.6), (15.3, 20.1)]);
            let line = vec![c(-4.0, -3.0), c(10.6, 12.2), c(33.0, 40.0)];
            let geometries = [
                Geometry::Point(c(4.5, 7.5)),
                Geometry::Point(c(-1.0, 7.5)),
                Geometry::MultiPoint(vec![c(0.0, 0.0), c(28.9, 36.9), c(29.0, 37.0), c(14.2, 18.8)]),
                Geometry::LineString(line.clone()),
                Geometry::MultiLineString(vec![line.clone(), vec![c(1.5, 30.5), c(26.5, 30.5)], vec![c(20.0, 1.0), c(20.0, 36.0)]]),
                Geometry::polygon(square.clone(), vec![hole.clone()]),
                Geometry::multi_polygon(vec![(square.clone(), vec![hole.clone()]), (triangle.clone(), vec![])]),
                Geometry::GeometryCollection(vec![
                    Geometry::Point(c(25.5, 2.5)),
                    Geometry::LineString(line.clone()),
                    Geometry::polygon(triangle.clone(), vec![]),
                ]),
                // Out of the grid, partly and wholly, and empty.
                Geometry::polygon(ring(&[(-50.0, -40.0), (60.0, -30.0), (55.0, 80.0), (-45.0, 70.0), (-50.0, -40.0)]), vec![]),
                Geometry::polygon(ring(&[(-20.0, 3.0), (-2.0, 3.0), (-2.0, 9.0), (-20.0, 3.0)]), vec![]),
                Geometry::LineString(vec![c(40.0, 1.0), c(45.0, 30.0)]),
                Geometry::polygon(vec![], vec![]),
                Geometry::GeometryCollection(vec![]),
            ];
            for g in &geometries {
                for all_touched in [false, true] {
                    let options = RasterizeOptions {
                        burn_values: vec![1.0],
                        data_type: Some(DataType::U8),
                        all_touched,
                        grid: Some(Grid { cols, rows, geo_transform: gt, crs: SpatialRef::default() }),
                        ..Default::default()
                    };
                    let mask = rasterize(&[layer(vec![g.clone()])], &options).unwrap();
                    let RasterData::U8(expected) = mask.raster.data else { unreachable!() };
                    let runs = burned_runs(g, gt, (cols, rows), all_touched).unwrap();
                    let mut dense = vec![0u8; cols * rows];
                    for &(r, first, last) in &runs {
                        assert!(first <= last && (last as usize) < cols && (r as usize) < rows, "run {r}/{first}..={last}");
                        dense[r as usize * cols + first as usize..=r as usize * cols + last as usize].fill(1);
                    }
                    assert_eq!(dense, expected, "{:?} (all_touched {all_touched})", g.geom_type());
                    // Sorted, and merged: no two runs of a row overlap or touch.
                    for w in runs.windows(2) {
                        assert!(w[0].0 < w[1].0 || w[0].2 + 1 < w[1].1, "runs {:?} not merged", w);
                    }
                    let one = crate::par::with_thread_limit(1, || burned_runs(g, gt, (cols, rows), all_touched)).unwrap();
                    assert_eq!(runs, one, "{:?}: one thread and many differ", g.geom_type());
                }
            }
        }
        let g = Geometry::point(1.0, 1.0);
        assert!(burned_runs(&g, [0.0, 1.0, 0.0, 0.0, 0.0, -1.0], (i32::MAX as usize + 1, 1), false).is_err());
        assert!(burned_runs(&g, [0.0, 1.0, 0.0, 0.0, 0.0, -1.0], (1, i32::MAX as usize + 1), false).is_err());
    }

    #[test]
    fn burned_runs_of_overlapping_parts_stay_as_few_as_one_part() {
        // Many copies of one polygon burn the same pixels again and again: the runs held are
        // merged as they grow, and the result is the one polygon's runs.
        let gt = [0.0, 1.0, 0.0, 0.0, 0.0, -1.0];
        let (cols, rows) = (300, 300);
        let square = vec![
            Coord::xy(10.5, -10.5),
            Coord::xy(250.5, -10.5),
            Coord::xy(250.5, -280.5),
            Coord::xy(10.5, -280.5),
            Coord::xy(10.5, -10.5),
        ];
        let one = burned_runs(&Geometry::polygon(square.clone(), vec![]), gt, (cols, rows), true).unwrap();
        let many = Geometry::multi_polygon(vec![(square, vec![]); 2_000]);
        let runs = burned_runs(&many, gt, (cols, rows), true).unwrap();
        assert_eq!(runs, one);
        assert!(!one.is_empty() && one.len() <= rows);
    }

    fn mixed_fixture_layer() -> Layer {
        let ring = |x0: f64, y0: f64, x1: f64, y1: f64| {
            vec![Coord::xy(x0, y0), Coord::xy(x1, y0), Coord::xy(x1, y1), Coord::xy(x0, y1), Coord::xy(x0, y0)]
        };
        let mut l = Layer::new("mixed");
        crate::crs::SpatialRef::from_epsg(4326).unwrap().apply_to_layer(&mut l);
        l.schema.add_field(FieldDef::new("v", FieldType::Integer));
        l.schema.add_field(FieldDef::new("tag", FieldType::Text));
        l.features.push(Feature {
            fid: 1,
            geometry: Some(Geometry::polygon(ring(-2.0, -1.0, 3.0, 2.0), vec![ring(0.0, 0.0, 1.0, 1.0)])),
            attributes: vec![FieldValue::Integer(5), FieldValue::Text("keep".into())],
        });
        l.features.push(Feature {
            fid: 2,
            geometry: Some(Geometry::line_string(vec![Coord::xy(-2.5, -1.5), Coord::xy(3.5, 2.5)])),
            attributes: vec![FieldValue::Integer(3), FieldValue::Text("keep".into())],
        });
        l.features.push(Feature {
            fid: 3,
            geometry: Some(Geometry::multi_point(vec![Coord::xy(1.2, 0.8), Coord::xy(1.2, 0.8)])),
            attributes: vec![FieldValue::Integer(2), FieldValue::Text("drop".into())],
        });
        l
    }

    #[test]
    fn stream_matches_in_memory_across_formats_and_modes() {
        let dir = tempfile::tempdir().unwrap();
        let l = mixed_fixture_layer();
        let mut paths = vec![dir.path().join("mixed.geojson")];
        crate::write_vector(std::slice::from_ref(&l), paths[0].to_str().unwrap(), &Default::default()).unwrap();
        #[cfg(feature = "sqlite")]
        {
            let p = dir.path().join("mixed.gpkg");
            crate::write_vector(std::slice::from_ref(&l), p.to_str().unwrap(), &Default::default()).unwrap();
            paths.push(p);
        }
        #[cfg(feature = "flatgeobuf")]
        {
            let p = dir.path().join("mixed.fgb");
            crate::write_vector(std::slice::from_ref(&l), p.to_str().unwrap(), &Default::default()).unwrap();
            paths.push(p);
        }
        #[cfg(feature = "parquet")]
        {
            let p = dir.path().join("mixed.parquet");
            crate::write_vector(std::slice::from_ref(&l), p.to_str().unwrap(), &Default::default()).unwrap();
            paths.push(p);
        }
        let shp_layer = {
            // Shapefile cannot mix polygons, lines and points in one file; use polygons for .shp.
            let mut poly = Layer::new("poly");
            crate::crs::SpatialRef::from_epsg(4326).unwrap().apply_to_layer(&mut poly);
            poly.geom_type = Some(GeometryType::Polygon);
            poly.schema.add_field(FieldDef::new("v", FieldType::Integer));
            poly.schema.add_field(FieldDef::new("tag", FieldType::Text));
            poly.features.push(l.features[0].clone());
            poly
        };
        let shp_path = dir.path().join("poly.shp");
        crate::write_vector(&[shp_layer], shp_path.to_str().unwrap(), &Default::default()).unwrap();

        let grid_3857 = Grid {
            geo_transform: [-400_000.0, 20_000.0, 0.0, 400_000.0, 0.0, -20_000.0],
            cols: 40,
            rows: 40,
            crs: SpatialRef::from_epsg(3857).unwrap(),
        };
        let cases = [
            RasterizeOptions { burn_values: vec![1.0], resolution: Some((0.25, 0.25)), ..Default::default() },
            RasterizeOptions { burn_values: vec![1.0], size: Some((24, 0)), all_touched: true, ..Default::default() },
            RasterizeOptions {
                attribute: Some("V".into()),
                where_clause: Some("tag = 'keep'".into()),
                extent: Some((-3.0, -2.0, 4.0, 3.0)),
                size: Some((28, 20)),
                merge: MergeAlg::Add,
                all_touched: true,
                data_type: Some(DataType::F32),
                nodata: Some(-1.0),
                ..Default::default()
            },
            RasterizeOptions {
                burn_values: vec![4.0, 9.0],
                grid: Some(grid_3857.clone()),
                data_type: Some(DataType::I16),
                ..Default::default()
            },
        ];

        for path in &paths {
            let s = path.to_str().unwrap();
            let loaded = crate::open_vector(s, &Default::default()).unwrap();
            for opts in &cases {
                let expected = rasterize(&loaded.layers, opts).unwrap();
                let mut readers = crate::stream::open_layers(s, &Default::default(), crate::stream::DEFAULT_CHUNK).unwrap();
                let actual = rasterize_stream(&mut readers, opts).unwrap();
                assert_eq!(actual.geo_transform(), expected.geo_transform(), "{s}");
                assert_eq!(actual.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{s}");
            }
            let bg = rasterize(
                &loaded.layers,
                &RasterizeOptions {
                    burn_values: vec![10.0, 20.0],
                    grid: Some(grid_3857.clone()),
                    data_type: Some(DataType::F32),
                    ..Default::default()
                },
            )
            .unwrap();
            let bg_opts = RasterizeOptions { attribute: Some("v".into()), merge: MergeAlg::Add, ..Default::default() };
            let expected_bg = rasterize_on(&bg, &loaded.layers, &bg_opts).unwrap();
            let mut readers = crate::stream::open_layers(s, &Default::default(), crate::stream::DEFAULT_CHUNK).unwrap();
            let actual_bg = rasterize_stream_on(&bg, &mut readers, &bg_opts).unwrap();
            assert_eq!(actual_bg.raster.data.to_f64_vec(), expected_bg.raster.data.to_f64_vec(), "bg {s}");
        }

        let shp_str = shp_path.to_str().unwrap();
        let shp_loaded = crate::open_vector(shp_str, &Default::default()).unwrap();
        for opts in &cases {
            let expected = rasterize(&shp_loaded.layers, opts).unwrap();
            let mut readers = crate::stream::open_layers(shp_str, &Default::default(), crate::stream::DEFAULT_CHUNK).unwrap();
            let actual = rasterize_stream(&mut readers, opts).unwrap();
            assert_eq!(actual.geo_transform(), expected.geo_transform(), "shp");
            assert_eq!(actual.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "shp");
        }
    }

    #[test]
    fn stream_tiny_chunks_and_errors_match_whole_layer() {
        let dir = tempfile::tempdir().unwrap();
        let l = mixed_fixture_layer();
        let path = dir.path().join("tiny.geojson");
        crate::write_vector(std::slice::from_ref(&l), path.to_str().unwrap(), &Default::default()).unwrap();
        let opts = RasterizeOptions {
            attribute: Some("v".into()),
            grid: Some(Grid {
                geo_transform: [-400_000.0, 20_000.0, 0.0, 400_000.0, 0.0, -20_000.0],
                cols: 40,
                rows: 40,
                crs: SpatialRef::from_epsg(3857).unwrap(),
            }),
            merge: MergeAlg::Add,
            all_touched: true,
            ..Default::default()
        };
        let expected = rasterize(std::slice::from_ref(&l), &opts).unwrap();
        let mut readers = crate::stream::open_layers(path.to_str().unwrap(), &Default::default(), 1).unwrap();
        readers[0].set_chunk_bytes(1);
        let actual = rasterize_stream(&mut readers, &opts).unwrap();
        assert_eq!(actual.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec());

        // `where_clause` evaluates cleanly alongside CRS reprojection and tiny chunks.
        let where_opts = RasterizeOptions { where_clause: Some("tag = 'keep'".into()), ..opts.clone() };
        let expected_w = rasterize(std::slice::from_ref(&l), &where_opts).unwrap();
        let mut readers = crate::stream::open_layers(path.to_str().unwrap(), &Default::default(), 1).unwrap();
        readers[0].set_chunk_bytes(1);
        let actual_w = rasterize_stream(&mut readers, &where_opts).unwrap();
        assert_eq!(actual_w.raster.data.to_f64_vec(), expected_w.raster.data.to_f64_vec());

        // Missing field fails before mutating an in-place target.
        let mut target = expected.clone();
        let before = target.raster.data.to_f64_vec();
        let mut readers = crate::stream::open_layers(path.to_str().unwrap(), &Default::default(), 1).unwrap();
        let err = rasterize_stream_in_place(
            &mut target,
            &mut readers,
            &RasterizeOptions { attribute: Some("missing".into()), ..Default::default() },
        );
        assert!(matches!(err, Err(Error::InvalidArgument(m)) if m.contains("failed to find field missing")));
        assert_eq!(target.raster.data.to_f64_vec(), before);

        // Empty layer without --te reports the same no-geometries error.
        let empty = Layer::new("empty");
        let empty_path = dir.path().join("empty.geojson");
        crate::write_vector(&[empty], empty_path.to_str().unwrap(), &Default::default()).unwrap();
        let mut readers = crate::stream::open_layers(empty_path.to_str().unwrap(), &Default::default(), 64).unwrap();
        let err = rasterize_stream(
            &mut readers,
            &RasterizeOptions { burn_values: vec![1.0], resolution: Some((1.0, 1.0)), ..Default::default() },
        );
        assert!(matches!(err, Err(Error::InvalidArgument(m)) if m.contains("layers have no geometries")));

        // Grid::like_lazy matches Grid::like without reading pixels.
        let tif_path = dir.path().join("grid.tif");
        crate::write_raster_dataset(&expected, tif_path.to_str().unwrap(), &Default::default()).unwrap();
        let lazy = crate::open_raster_lazy(tif_path.to_str().unwrap()).unwrap();
        assert_eq!(Grid::like_lazy(&lazy), Grid::like(&expected));
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn stream_uses_gpkg_stored_extent_and_allows_explicit_override() {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Layer::new("pts");
        crate::crs::SpatialRef::from_epsg(4326).unwrap().apply_to_layer(&mut l);
        l.features.push(Feature { fid: 1, geometry: Some(Geometry::point(1.25, 2.25)), attributes: vec![] });
        l.features.push(Feature { fid: 2, geometry: Some(Geometry::point(3.25, 4.25)), attributes: vec![] });

        let path = dir.path().join("wide_header.gpkg");
        crate::write_vector(&[l], path.to_str().unwrap(), &Default::default()).unwrap();

        // Widen `gpkg_contents` bounds in place to mirror a GeoPackage whose stored bounds are
        // looser than its current features (e.g. after deletes): matching GDAL's
        // `OGRGeoPackageTableLayer::IGetExtent`, `FeatureReader::extent` uses the stored bounds
        // and explicit `options.extent` overrides them.
        let mut bytes = std::fs::read(&path).unwrap();
        let old: Vec<u8> = [1.25f64, 2.25, 3.25, 4.25].into_iter().flat_map(f64::to_be_bytes).collect();
        let wide: Vec<u8> = [0.0f64, 0.0, 10.0, 10.0].into_iter().flat_map(f64::to_be_bytes).collect();
        let pos = bytes.windows(old.len()).position(|w| w == old).expect("gpkg_contents bounds bytes");
        bytes[pos..pos + wide.len()].copy_from_slice(&wide);
        std::fs::write(&path, bytes).unwrap();

        let mut readers = crate::stream::open_layers(path.to_str().unwrap(), &Default::default(), 64).unwrap();
        assert_eq!(readers[0].extent(64).unwrap(), Some((0.0, 0.0, 10.0, 10.0)));
        let from_header =
            rasterize_stream(&mut readers, &RasterizeOptions { burn_values: vec![1.0], size: Some((10, 10)), ..Default::default() })
                .unwrap();
        assert_eq!(from_header.geo_transform(), [0.0, 1.0, 0.0, 10.0, 0.0, -1.0]);

        let mut readers = crate::stream::open_layers(path.to_str().unwrap(), &Default::default(), 64).unwrap();
        let explicit = rasterize_stream(
            &mut readers,
            &RasterizeOptions { burn_values: vec![1.0], size: Some((4, 4)), extent: Some((1.25, 2.25, 3.25, 4.25)), ..Default::default() },
        )
        .unwrap();
        assert_eq!(explicit.geo_transform(), [1.25, 0.5, 0.0, 4.25, 0.0, -0.5]);
    }

    #[test]
    fn mixed_crs_layers_combine_bounds_in_output_crs() {
        let ring = |x0: f64, y0: f64, x1: f64, y1: f64| {
            vec![Coord::xy(x0, y0), Coord::xy(x1, y0), Coord::xy(x1, y1), Coord::xy(x0, y1), Coord::xy(x0, y0)]
        };
        let mut merc = Layer::new("merc");
        crate::crs::SpatialRef::from_epsg(3857).unwrap().apply_to_layer(&mut merc);
        merc.features.push(Feature {
            fid: 1,
            geometry: Some(Geometry::polygon(ring(0.0, 0.0, 20_000.0, 20_000.0), vec![])),
            attributes: vec![],
        });

        let mut wgs = Layer::new("wgs");
        crate::crs::SpatialRef::from_epsg(4326).unwrap().apply_to_layer(&mut wgs);
        // Roughly x in [111_319, 222_639] m, y in [111_325, 222_684] m in EPSG:3857.
        wgs.features.push(Feature { fid: 1, geometry: Some(Geometry::polygon(ring(1.0, 1.0, 2.0, 2.0), vec![])), attributes: vec![] });

        let out = rasterize(
            &[merc, wgs],
            &RasterizeOptions { burn_values: vec![1.0], resolution: Some((10_000.0, 10_000.0)), ..Default::default() },
        )
        .unwrap();
        let gt = out.geo_transform();
        let xmax = gt[0] + gt[1] * out.raster.cols as f64;
        let ymax = gt[3];
        assert!(xmax > 200_000.0, "expected EPSG:3857 xmax to cover reprojected EPSG:4326 layer, got {xmax}");
        assert!(ymax > 200_000.0, "expected EPSG:3857 ymax to cover reprojected EPSG:4326 layer, got {ymax}");
        // Verify pixels from the second (reprojected) layer were actually burned.
        let col = ((150_000.0 - gt[0]) / gt[1]) as isize;
        let row = ((gt[3] - 150_000.0) / -gt[5]) as isize;
        assert_eq!(out.raster.get(0, row, col), 1.0);
    }
}
