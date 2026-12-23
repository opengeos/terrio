// SPDX-FileCopyrightText: Copyright (c) 2018, Oslandia <infos at oslandia dot com>
// SPDX-FileCopyrightText: Copyright (c) 2003, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2003, Applied Coherent Technology Corporation, www.actgate.com
// SPDX-FileCopyrightText: Copyright (c) 2007-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.12.2:
//     alg/marching_squares/square.h
//     alg/marching_squares/utility.h
//     alg/marching_squares/level_generator.h
//   GDAL v3.13.2:
//     alg/marching_squares/square.h (polygon borders)
//     alg/marching_squares/level_generator.h (exponential levels)
//     alg/marching_squares/segment_merger.h (polygon rings; line emission row by row)
//     alg/marching_squares/contour_generator.h (rows fed one at a time)
//     alg/marching_squares/polygon_ring_appender.h
//     alg/contour.cpp (GDALContourGenerateEx level setup and polygon writer)
//   Reference version: GDAL 3.13.2. These files, alg/marching_squares/contour_generator.h and
//   alg/marching_squares/point.h are byte-identical in GDAL 3.13.3, which the tests and
//   conformance comparisons also run against.

//! Contour lines and polygons from a raster band, read a row at a time. The marching-squares
//! interpolation, nodata subdivision, line and ring assembly and polygon level setup follow
//! GDAL's `alg/marching_squares` and `GDALContourGenerateEx` (MIT, Copyright 2018 Oslandia and
//! the GDAL authors; see `NOTICE`).

use crate::vector::{Coord, Ring};
use crate::{Error, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer, RasterDataset, Result};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// Options for [`contour`]. Bands start at 1. Supply an interval, an exponential base, fixed
/// levels, or fixed levels with one of the other two.
#[derive(Debug, Clone)]
pub struct ContourOptions {
    /// Band from 1; default 1.
    pub band: usize,
    /// Positive elevation interval. Levels are `offset + k * interval`.
    pub interval: Option<f64>,
    /// Offset for interval levels; default 0.
    pub offset: f64,
    /// Exponential levels `exp_base^k` for integers `k >= 0`, as `gdal_contour -e`. The base
    /// must be finite and greater than 1; it cannot be combined with an interval or an offset.
    pub exp_base: Option<f64>,
    /// Additional fixed elevation levels; sorted and deduplicated internally. A first level of
    /// `f64::MIN` stands for the raster's minimum and a last level of `f64::MAX` for its maximum,
    /// as `gdal_contour -fl MIN ... MAX`.
    pub levels: Vec<f64>,
    /// Override the dataset's nodata value.
    pub nodata: Option<f64>,
    /// Include declared nodata values as data. Non-finite samples are always excluded.
    pub ignore_nodata: bool,
    /// Put elevation in every vertex's Z coordinate: the level of a line, or the upper level of
    /// a polygon.
    pub with_z: bool,
    /// Elevation field of lines; default `ELEV`. Cannot be empty or `ID`. Unused for polygons.
    pub field_name: String,
    /// Write polygons between consecutive levels instead of lines, as `gdal_contour -p`.
    pub polygons: bool,
    /// Lower-level field of polygons (`gdal_contour -amin`); default `ELEV_MIN`.
    pub min_field_name: String,
    /// Upper-level field of polygons (`gdal_contour -amax`); default `ELEV_MAX`.
    pub max_field_name: String,
    /// Output layer name; default `contour`.
    pub layer_name: String,
}

impl Default for ContourOptions {
    fn default() -> Self {
        Self {
            band: 1,
            interval: None,
            offset: 0.0,
            exp_base: None,
            levels: Vec::new(),
            nodata: None,
            ignore_nodata: false,
            with_z: false,
            field_name: "ELEV".into(),
            polygons: false,
            min_field_name: "ELEV_MIN".into(),
            max_field_name: "ELEV_MAX".into(),
            layer_name: "contour".into(),
        }
    }
}

/// Parses a fixed contour level as `gdal_contour -fl` reads it: a number, or `min`/`max` in any
/// case for the raster's minimum or maximum. Those two return the `f64::MIN` and `f64::MAX`
/// placeholders that [`ContourOptions::levels`] reads, as GDAL's `FIXED_LEVELS` does.
pub fn parse_level(text: &str) -> Result<f64> {
    match text.trim() {
        t if t.eq_ignore_ascii_case("min") => Ok(f64::MIN),
        t if t.eq_ignore_ascii_case("max") => Ok(f64::MAX),
        t => t.parse().map_err(|_| Error::InvalidArgument(format!("invalid contour level '{t}'"))),
    }
}

/// Extracts contour lines, or with [`ContourOptions::polygons`] the polygons between consecutive
/// levels, preserving the raster's CRS and full affine geotransform. Values are interpolated
/// between pixel centres, extending to pixel edges at raster/nodata boundaries as GDAL does.
/// Exact-level values use GDAL's 1e-6 perturbation and saddle cells use its fixed connectivity.
///
/// The band is contoured a row at a time, as `GDALContourGenerateEx` does (reference GDAL
/// 3.13.2). Lines follow `gdal_contour`: each has `ID` and elevation attributes and is written as
/// soon as no later row can extend it, so lines come in GDAL's order, direction and vertex order.
/// Polygons follow `gdal_contour -p`: one multipolygon per band, in ascending level order, with
/// `ID` and lower/upper level attributes, and the same rings, vertex order and part order as GDAL.
/// Interval and exponential levels add bands bounded by the raster's minimum and maximum; fixed
/// levels alone bound bands on both sides, so values below the first or above the last level are
/// left out. As in GDAL, a band's lower level is the upper level of the previous band that
/// produced a ring, and a value equal to a level belongs to the band above it.
///
/// The raster's range is its `STATISTICS_MINIMUM`/`MAXIMUM` metadata when both are present, or
/// else its finite values other than the band's declared nodata, as GDAL's
/// `GDALGetRasterMinimum`/`GDALComputeRasterMinMax` (a nodata override or `ignore_nodata` does
/// not change it). At most 100,000 levels are allowed. Complex rasters and geolocation arrays are
/// unsupported. [`contour_lazy`] contours a raster read by window, giving the same output.
///
/// ```no_run
/// use terrio::ops::contour::{contour, ContourOptions};
/// let dem = terrio::open_raster("dem.tif")?;
/// let lines = contour(&dem, &ContourOptions { interval: Some(10.0), ..Default::default() })?;
/// let bands = contour(&dem, &ContourOptions { interval: Some(10.0), polygons: true, layer_name: "contour_bands".into(), ..Default::default() })?;
/// terrio::write_vector(&[lines, bands], "contours.gpkg", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn contour(ds: &RasterDataset, options: &ContourOptions) -> Result<Layer> {
    Source::Whole(ds).layer(options)
}

/// The raster contoured: in memory, or read by window in strips of `rows` rows.
enum Source<'a> {
    Whole(&'a RasterDataset),
    Strips { src: &'a mut crate::LazyRaster, header: &'a RasterDataset, rows: usize },
}

impl Source<'_> {
    /// The output layer without its features, once the raster and the options are checked.
    fn schema(&self, options: &ContourOptions) -> Result<Layer> {
        let ds = match self {
            Self::Whole(ds) => ds,
            Self::Strips { header, .. } => header,
        };
        super::sample::check_raster(ds)?;
        super::sample::check_band(ds, options.band)?;
        output_layer(ds, options)
    }

    /// Passes each contour to `emit` once it is finished, in output order.
    fn features(self, options: &ContourOptions, emit: &mut dyn FnMut(Feature) -> Result<()>) -> Result<()> {
        match self {
            Self::Whole(ds) => contour_in_memory(ds, options, emit),
            Self::Strips { src, header, rows } => contour_in_strips(src, header, options, rows, emit),
        }
    }

    /// The contours as a layer.
    fn layer(self, options: &ContourOptions) -> Result<Layer> {
        let mut out = self.schema(options)?;
        self.features(options, &mut |f| {
            out.features.push(f);
            Ok(())
        })?;
        Ok(out)
    }
}

/// The contours of a raster in memory, passed to `emit`.
fn contour_in_memory(ds: &RasterDataset, options: &ContourOptions, emit: &mut dyn FnMut(Feature) -> Result<()>) -> Result<()> {
    let r = &ds.raster;
    let n = r.cols * r.rows;
    let samples = (options.band - 1) * n..options.band * n;
    let rows = |each: &mut dyn FnMut(super::BandView) -> Result<()>| {
        for y in 0..r.rows {
            let start = samples.start + y * r.cols;
            each(super::BandView::of_samples(&r.data, start..start + r.cols))?;
        }
        Ok(())
    };
    generate(ds, options, rows, emit)
}

/// [`contour`] of a raster read by window: the band is read a strip of rows at a time while the
/// previous strip is contoured, so the raster is never held whole. A strip holds about 8 MiB of
/// values, or a row of the raster's blocks when that is larger and at most 64 MiB; at most three
/// strips are in flight. Without `STATISTICS_MINIMUM`/`MAXIMUM` metadata, levels from an
/// interval, an exponential base, `min`/`max` placeholders or polygon bands need the band's range
/// first: it is read in a pass of its own. Memory holds the strips in flight, the lines and
/// polygon rings not yet closed, and the output layer; polygon rings are nested once the last row
/// is read, as in GDAL. The output is that of [`contour`] on the whole raster. A raster already in
/// memory is contoured in place, and a source whose windows do not give its whole read's values
/// (a VRT of resampled sources, see [`crate::LazyRaster::reads_by_window`]) is read whole first.
///
/// ```no_run
/// use terrio::ops::contour::{contour_lazy, ContourOptions};
/// let mut dem = terrio::open_raster_lazy("dem.tif")?;
/// let lines = contour_lazy(&mut dem, &ContourOptions { interval: Some(10.0), ..Default::default() })?;
/// terrio::write_vector(&[lines], "contours.gpkg", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn contour_lazy(src: &mut crate::LazyRaster, options: &ContourOptions) -> Result<Layer> {
    with_source(src, options.band, |source| source.layer(options))
}

/// Contours a raster as [`contour_lazy`] and writes the layer to `path`, each line as soon as it is
/// finished, so that neither the raster nor the output layer is held in memory: only the strips in
/// flight, the lines not yet finished and the few chunks of about 16 MiB waiting to be written.
/// GeoPackage and FlatGeobuf outputs also keep the bounds of each line for their spatial index.
/// With [`ContourOptions::polygons`], the rings of every band are held until the last row is read,
/// as in GDAL, and the bands are then written one at a time.
///
/// The file is that of [`crate::write_vector`] on the layer of [`contour_lazy`] (the pages of a
/// GeoParquet file may be split elsewhere). GeoPackage,
/// FlatGeobuf, GeoJSON, GeoJSON text sequence, CSV, Shapefile and GeoParquet outputs are written
/// this way. The layer is built whole first for other formats, for options that need every feature
/// (`sort_by_bbox`, `preserve_fid`), when `path` is the raster's own file or the raster cannot list
/// its input files (such as a tile archive), and when a failure partway would lose what is already
/// at `path` (an existing Shapefile, a hard-linked file). An existing file is replaced once the new
/// one is complete.
///
/// ```no_run
/// use terrio::ops::contour::{contour_to_path, ContourOptions};
/// let mut dem = terrio::open_raster_lazy("dem.tif")?;
/// let options = ContourOptions { interval: Some(10.0), ..Default::default() };
/// contour_to_path(&mut dem, &options, "contours.gpkg", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
///
/// # Errors
///
/// Those of [`contour_lazy`] and of writing the output (a Shapefile holds at most 4 GB), and
/// [`Error::ResourceLimit`] when a GeoParquet output written this way gets more than 2^31 contours,
/// whose IDs its 32-bit column cannot hold.
pub fn contour_to_path(src: &mut crate::LazyRaster, options: &ContourOptions, path: &str, write: &crate::VectorWriteOptions) -> Result<()> {
    write_contours(src, options, path, write, CHUNK_BYTES)
}

/// The bytes of features [`contour_to_path`] gathers before writing them.
const CHUNK_BYTES: usize = 16 << 20;

/// [`contour_to_path`] in chunks of about `chunk` bytes of features.
fn write_contours(
    src: &mut crate::LazyRaster,
    options: &ContourOptions,
    path: &str,
    write: &crate::VectorWriteOptions,
    chunk: usize,
) -> Result<()> {
    // A source that cannot list its files (a tile archive) may be the output: it is written whole.
    let own = src.input_paths().map_or(true, |inputs| super::strips::overwrites(path, &inputs));
    with_source(src, options.band, |source| {
        let schema = source.schema(options)?;
        let output = if own { None } else { crate::stream::ChunkedOutput::new(path, write)? };
        let Some(output) = output else {
            return crate::write_vector(&[source.layer(options)?], path, write);
        };
        output.write(&schema, |send| {
            let (mut features, mut held) = (Vec::new(), 0);
            source.features(options, &mut |f| {
                held += feature_bytes(&f);
                features.push(f);
                if held < chunk {
                    return Ok(());
                }
                held = 0;
                send(std::mem::take(&mut features))
            })?;
            if features.is_empty() { Ok(()) } else { send(features) }
        })
    })
}

/// About the bytes a contour takes in memory.
fn feature_bytes(f: &Feature) -> usize {
    let coords = f.geometry.as_ref().map_or(0, crate::vector::coord_count);
    size_of::<Feature>() + f.attributes.len() * size_of::<FieldValue>() + coords * size_of::<Coord>()
}

/// Runs `run` on `src`: read by window when its windows give its whole read's values, or whole.
fn with_source<T>(src: &mut crate::LazyRaster, band: usize, run: impl FnOnce(Source) -> Result<T>) -> Result<T> {
    if let Some(ds) = src.shared_dataset() {
        return run(Source::Whole(&ds));
    }
    // A source whose windows are not its whole read's (a VRT of resampled sources) is read whole,
    // as `translate` reads it.
    if !src.reads_by_window() {
        return run(Source::Whole(&src.read()?));
    }
    let header = src.header();
    super::sample::check_raster(&header)?;
    super::sample::check_band(&header, band)?;
    let rows = lazy_strip_rows(src, band);
    run(Source::Strips { src, header: &header, rows })
}

/// The rows of each strip [`contour_lazy`] reads of `band` of `src`, aligned to the rows of the
/// blocks its reads decode (a Zarr store's chunks, a VRT's sources' blocks).
fn lazy_strip_rows(src: &mut crate::LazyRaster, band: usize) -> usize {
    let size = src.band_data_type(band).size_bytes();
    contour_strip_rows(src.width(), size, src.row_alignment())
}

/// The rows of each strip [`contour_lazy`] reads from a raster `width` pixels wide, of values of
/// `value_size` bytes in blocks `block_height` rows tall.
///
/// Strips follow the raster's rows of blocks only while a row of blocks holds at most 64 MiB, so
/// that the three strips in flight hold at most about 192 MiB of values. Taller blocks (4096-row
/// tiles of a wide raster) are read in strips of about 8 MiB, decoding again the blocks a strip
/// edge splits.
fn contour_strip_rows(width: usize, value_size: usize, block_height: Option<usize>) -> usize {
    let size = value_size.max(1);
    let row = width.saturating_mul(size);
    let block = block_height.filter(|&h| h.saturating_mul(row) <= CONTOUR_BLOCK_ROW_BYTES);
    super::strips::small_strip_rows(width, 1, size, block)
}

/// The most bytes of values in a row of blocks that [`contour_lazy`]'s strips are aligned to.
const CONTOUR_BLOCK_ROW_BYTES: usize = 64 << 20;

/// The contours of a raster read by window, in strips of `strip` rows, passed to `emit`.
fn contour_in_strips(
    src: &mut crate::LazyRaster,
    header: &RasterDataset,
    options: &ContourOptions,
    strip: usize,
    emit: &mut dyn FnMut(Feature) -> Result<()>,
) -> Result<()> {
    let (w, h, strip) = (src.width(), src.height(), strip.max(1));
    let read = crate::WindowOptions { bands: vec![options.band], ..Default::default() };
    let rows = |each: &mut dyn FnMut(super::BandView) -> Result<()>| {
        let src = &mut *src;
        super::strips::pipelined(
            h.div_ceil(strip),
            |i| {
                let y = i * strip;
                src.read_window(crate::Window::new(0, y, w, strip.min(h - y)), &read)
            },
            |_, strip| {
                let r = &strip.raster;
                for y in 0..r.rows {
                    each(super::BandView::of_samples(&r.data, y * w..(y + 1) * w))?;
                }
                Ok(())
            },
        )
    };
    generate(header, options, rows, emit)
}

/// The layer the contours of `ds` go to, without features, once the options are checked.
fn output_layer(ds: &RasterDataset, options: &ContourOptions) -> Result<Layer> {
    let reserved = |name: &str| name.trim().is_empty() || name.eq_ignore_ascii_case("ID");
    if options.polygons {
        if reserved(&options.min_field_name)
            || reserved(&options.max_field_name)
            || options.min_field_name.eq_ignore_ascii_case(&options.max_field_name)
        {
            return Err(Error::InvalidArgument(
                "the minimum and maximum elevation fields must be nonempty, distinct and different from ID".into(),
            ));
        }
    } else if reserved(&options.field_name) {
        return Err(Error::InvalidArgument("the elevation field must be nonempty and different from ID".into()));
    }
    if options.ignore_nodata && options.nodata.is_some() {
        return Err(Error::InvalidArgument("nodata and ignore_nodata cannot be used together".into()));
    }
    if !options.offset.is_finite()
        || options.levels.iter().any(|v| !v.is_finite())
        || options.interval.is_some_and(|v| !v.is_finite() || v <= 0.0)
    {
        return Err(Error::InvalidArgument(
            "contour levels and offset must be finite, and the interval must be positive and finite".into(),
        ));
    }
    if let Some(base) = options.exp_base {
        if !base.is_finite() || base <= 1.0 {
            return Err(Error::InvalidArgument("the exponential base must be finite and greater than 1".into()));
        }
        if options.interval.is_some() || options.offset != 0.0 {
            return Err(Error::InvalidArgument("an exponential base cannot be combined with an interval or an offset".into()));
        }
    }
    if options.interval.is_none() && options.exp_base.is_none() && options.levels.is_empty() {
        return Err(Error::InvalidArgument("give an interval or an exponential base, or at least one fixed contour level".into()));
    }
    let mut out = Layer::new(options.layer_name.clone());
    ds.crs().apply_to_layer(&mut out);
    out.schema.add_field(FieldDef::new("ID", FieldType::Integer));
    if options.polygons {
        out.geom_type = Some(GeometryType::MultiPolygon);
        out.schema.add_field(FieldDef::new(&options.min_field_name, FieldType::Float));
        out.schema.add_field(FieldDef::new(&options.max_field_name, FieldType::Float));
    } else {
        out.geom_type = Some(GeometryType::LineString);
        out.schema.add_field(FieldDef::new(&options.field_name, FieldType::Float));
    }
    Ok(out)
}

/// Passes the contours of band `options.band` of `ds` to `emit`, each once it is finished. The
/// pixels (absent from a header) are read by `rows`: each call passes the band's rows to its
/// callback in order, from the first. The options are those [`output_layer`] checked.
fn generate(
    ds: &RasterDataset,
    options: &ContourOptions,
    mut rows: impl FnMut(&mut dyn FnMut(super::BandView) -> Result<()>) -> Result<()>,
    emit: &mut dyn FnMut(Feature) -> Result<()>,
) -> Result<()> {
    let r = &ds.raster;
    // GDALContourGenerateEx compares Float32 nodata at the band's stored precision, clamping a
    // finite value outside the Float32 range to it (`GDALAdjustValueToDataType`).
    let stored = |v: f64| match r.data_type {
        crate::DataType::F32 if v.is_finite() => v.clamp(-f32::MAX as f64, f32::MAX as f64) as f32 as f64,
        crate::DataType::F32 => v as f32 as f64,
        _ => v,
    };
    let nodata = if options.ignore_nodata { None } else { options.nodata.or_else(|| ds.band_nodata(options.band)) };
    let nodata = nodata.map(stored);

    let mut fixed = options.levels.clone();
    fixed.sort_by(f64::total_cmp);
    fixed.dedup();
    // Fixed lines need no range, and write nothing without a valid pixel as GDAL does: the pass
    // reading the range is skipped. Every other case writes nothing when no pixel is valid.
    let placeholder = fixed.first() == Some(&f64::MIN) || fixed.last() == Some(&f64::MAX);
    let needs_range = options.polygons || options.interval.is_some() || options.exp_base.is_some() || placeholder;
    let (minimum, maximum) = if needs_range {
        match value_range(ds, options.band, stored, &mut rows)? {
            Some(range) => range,
            None => return Ok(()),
        }
    } else {
        (f64::NAN, f64::NAN)
    };
    // `-fl MIN` and `-fl MAX` stand for the raster's range.
    if fixed.first() == Some(&f64::MIN) {
        fixed[0] = minimum;
    }
    if let Some(last) = fixed.last_mut().filter(|v| **v == f64::MAX) {
        *last = maximum;
    }
    let generated = |lo: f64, hi: f64| match (options.interval, options.exp_base) {
        (Some(interval), _) => interval_levels(lo, hi, options.offset, interval),
        (_, Some(base)) => exponential_levels(lo, hi, base),
        _ => Ok(Vec::new()),
    };
    let (mut levels, lowest, top) = if options.polygons {
        let (mut lo, mut hi) = (minimum, maximum);
        if let (Some(&first), Some(&last)) = (fixed.first(), fixed.last()) {
            // The fixed level just below the minimum and the one just above the maximum bound the
            // outermost bands; a maximum equal to the last level is nudged up so that its pixels
            // stay inside the last band.
            if first < lo
                && let Some(i) = (1..fixed.len()).find(|&i| fixed[i] >= lo)
            {
                lo = fixed[i - 1];
            }
            if last > hi
                && let Some(i) = (1..fixed.len()).rev().find(|&i| fixed[i] <= hi)
            {
                hi = fixed[i + 1];
            }
            if last == hi {
                hi = hi.next_up();
            }
        }
        let mut levels = fixed;
        if options.interval.is_some() || options.exp_base.is_some() {
            levels.extend(generated(lo, hi)?);
            levels.extend([lo, hi]);
        }
        (levels, lo, hi)
    } else {
        let mut levels = fixed;
        levels.extend(generated(minimum, maximum)?);
        (levels, minimum, maximum)
    };
    levels.sort_by(f64::total_cmp);
    levels.dedup_by(|a, b| *a == *b);
    if levels.len() > 100_000 {
        return Err(Error::InvalidArgument("at most 100000 contour levels are supported".into()));
    }
    if levels.is_empty() {
        return Ok(());
    }
    let mut count = 0i64;
    let mut contour = |geometry: Geometry, levels: &[f64]| {
        let id = count;
        count += 1;
        let values = levels.iter().map(|&v| FieldValue::Float(v));
        let attributes = std::iter::once(FieldValue::Integer(id)).chain(values).collect();
        emit(Feature { fid: id as u64 + 1, geometry: Some(geometry), attributes })
    };
    let gt = ds.geo_transform();
    let coord = |p: Position, z: f64| {
        let (x, y) = super::apply_gt(&gt, p.0, p.1);
        if options.with_z { Coord::xyz(x, y, z) } else { Coord::xy(x, y) }
    };
    let valid = |v: f64| v.is_finite() && nodata.is_none_or(|nd| v != nd);
    if options.polygons {
        let mut generator = Generator::new(r.cols, &levels, Polygonizer::new(levels.clone(), top));
        rows(&mut |row| {
            generator.feed(Some(row), valid);
            Ok(())
        })?;
        generator.feed(None, valid);
        generator.sink.finish(lowest, |lower, upper, parts| {
            let ring = |points: Vec<Position>| {
                let mut coords: Vec<Coord> = points.into_iter().map(|p| coord(p, upper)).collect();
                if coords.len() > 1 && coords.first() == coords.last() {
                    coords.pop();
                }
                Ring(coords)
            };
            let parts = parts.into_iter().map(|(exterior, holes)| (ring(exterior), holes.into_iter().map(ring).collect())).collect();
            contour(Geometry::MultiPolygon(parts), &[lower, upper])
        })?;
    } else {
        let mut generator = Generator::new(r.cols, &levels, LineMerger::new(levels.len()));
        let mut write = |lines: &mut Vec<(usize, VecDeque<Position>)>| {
            for (slot, line) in lines.drain(..) {
                let level = levels[slot];
                let coords = line.into_iter().map(|p| coord(p, level)).collect();
                contour(Geometry::LineString(coords), &[level])?;
            }
            Ok(())
        };
        rows(&mut |row| {
            generator.feed(Some(row), valid);
            write(&mut generator.sink.done)
        })?;
        generator.feed(None, valid);
        generator.sink.finish();
        write(&mut generator.sink.done)?;
    }
    Ok(())
}

/// The band's range as `GDALContourGenerateEx` reads it: `STATISTICS_MINIMUM`/`MAXIMUM` metadata
/// (`GDALGetRasterMinimum`/`Maximum`), or else the finite values other than the band's declared
/// nodata (`GDALComputeRasterMinMax`), read from `rows`. `None` when no value is valid.
fn value_range(
    ds: &RasterDataset,
    band: usize,
    stored: impl Fn(f64) -> f64,
    rows: &mut impl FnMut(&mut dyn FnMut(super::BandView) -> Result<()>) -> Result<()>,
) -> Result<Option<(f64, f64)>> {
    let items = ds.band_metadata.get(band - 1).map(|m| m.items.as_slice()).unwrap_or_default();
    let statistic =
        |key: &str| items.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite());
    if let (Some(min), Some(max)) = (statistic("STATISTICS_MINIMUM"), statistic("STATISTICS_MAXIMUM")) {
        return Ok(Some((min, max)));
    }
    let nodata = ds.band_nodata(band).map(stored);
    let (mut minimum, mut maximum) = (f64::INFINITY, f64::NEG_INFINITY);
    rows(&mut |row| {
        for i in 0..row.len() {
            let v = row.get(i);
            if v.is_finite() && nodata.is_none_or(|nd| v != nd) {
                minimum = minimum.min(v);
                maximum = maximum.max(v);
            }
        }
        Ok(())
    })?;
    Ok((minimum <= maximum).then_some((minimum, maximum)))
}

fn too_many_levels() -> Error {
    Error::InvalidArgument("the levels and raster range produce too many or unrepresentable contour levels".into())
}

/// GDAL's `IntervalLevelRangeIterator::range(min, max)`: `offset + k * interval` within the range.
/// A minimum above the maximum, as `STATISTICS_*` metadata can give, is swapped as GDAL does.
fn interval_levels(minimum: f64, maximum: f64, offset: f64, interval: f64) -> Result<Vec<f64>> {
    let (minimum, maximum) = if minimum > maximum { (maximum, minimum) } else { (minimum, maximum) };
    if minimum == maximum {
        return Ok(Vec::new());
    }
    let mut first = ((minimum - offset) / interval).ceil();
    first = ((fudge(minimum, offset + first * interval) - offset) / interval).ceil();
    let mut end = ((maximum - offset) / interval).floor() + 1.0;
    end = ((fudge(maximum, offset + end * interval) - offset) / interval).floor() + 1.0;
    if !first.is_finite()
        || !end.is_finite()
        || first.abs() > (1u64 << 53) as f64
        || end.abs() > (1u64 << 53) as f64
        || end - first > 100_000.0
    {
        return Err(too_many_levels());
    }
    (0..(end - first).max(0.0) as usize)
        .map(|i| {
            let v = offset + (first + i as f64) * interval;
            if v.is_finite() { Ok(v) } else { Err(Error::InvalidArgument("contour level overflow".into())) }
        })
        .collect()
}

/// GDAL's `ExponentialLevelRangeIterator::range(min, max)`: `base^(k-1)` for indices `k >= 1`
/// within the range (levels `1, base, base^2, ...`). An inverted range is swapped as GDAL does.
fn exponential_levels(minimum: f64, maximum: f64, base: f64) -> Result<Vec<f64>> {
    let (minimum, maximum) = if minimum > maximum { (maximum, minimum) } else { (minimum, maximum) };
    if minimum == maximum {
        return Ok(Vec::new());
    }
    let ln = base.ln();
    let index = |v: f64| if (i32::MIN as f64..i32::MAX as f64).contains(&v) { Ok(v as i64) } else { Err(too_many_levels()) };
    let first_index = |v: f64| if v < 1.0 { Ok(1) } else { index((v.ln() / ln).ceil() + 1.0) };
    let end_index = |v: f64| if v < 1.0 { Ok(0) } else { index((v.ln() / ln).floor() + 2.0) };
    let level = |i: i64| if i <= 0 { 0.0 } else { base.powf((i - 1) as f64) };
    let mut first = first_index(minimum)?;
    let adjusted = fudge(minimum, level(first));
    if adjusted > minimum {
        first = first_index(adjusted)?;
    }
    let mut end = end_index(maximum)?;
    let adjusted = fudge(maximum, level(end));
    if adjusted > maximum {
        end = end_index(adjusted)?;
    }
    if end > first + 100_000 {
        return Err(too_many_levels());
    }
    (first..end).map(|i| Ok(level(i)).and_then(|v| if v.is_finite() { Ok(v) } else { Err(too_many_levels()) })).collect()
}

#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
    v: f64,
}
type Position = (f64, f64);

fn fudge(value: f64, level: f64) -> f64 {
    if (level - value).abs() < 1e-6 { value + 1e-6 } else { value }
}

fn midpoint(a: Point, b: Point) -> Point {
    Point {
        x: (a.x + b.x) * 0.5,
        y: (a.y + b.y) * 0.5,
        v: if a.v.is_nan() {
            b.v
        } else if b.v.is_nan() {
            a.v
        } else {
            (a.v + b.v) * 0.5
        },
    }
}

/// Receives the oriented segments of each level slot. Polygon slots also receive the copy of
/// each contour segment for the band above it and the segments along raster/nodata borders.
trait Sink {
    const POLYGONIZE: bool;
    fn segment(&mut self, slot: usize, start: Position, end: Position);
    /// Called after each row of squares (GDAL's `SegmentMerger::endOfLine`).
    fn end_of_row(&mut self) {}
}

/// GDAL's `ContourGenerator`: squares between consecutive rows, the band's rows fed in order.
struct Generator<'a, S> {
    levels: &'a [f64],
    /// The previous and current rows, invalid values as NaN, with a NaN column on either side.
    previous: Vec<f64>,
    current: Vec<f64>,
    row: usize,
    sink: S,
}

impl<'a, S: Sink> Generator<'a, S> {
    fn new(cols: usize, levels: &'a [f64], sink: S) -> Self {
        Self { levels, previous: vec![f64::NAN; cols + 2], current: vec![f64::NAN; cols + 2], row: 0, sink }
    }

    /// Processes the squares between the previous row and `row`, or the row of NaN below the
    /// raster when `None` (GDAL's `feedLine_`).
    fn feed(&mut self, row: Option<super::BandView>, valid: impl Fn(f64) -> bool) {
        let cols = self.current.len() - 2;
        match row {
            Some(row) => {
                for (c, out) in self.current[1..=cols].iter_mut().enumerate() {
                    let v = row.get(c);
                    *out = if valid(v) { v } else { f64::NAN };
                }
            }
            None => self.current.fill(f64::NAN),
        }
        let y = self.row as f64 - 0.5;
        for i in 0..=cols {
            let x = i as f64 - 0.5;
            let square = [
                Point { x, y, v: self.previous[i] },
                Point { x: x + 1.0, y, v: self.previous[i + 1] },
                Point { x, y: y + 1.0, v: self.current[i] },
                Point { x: x + 1.0, y: y + 1.0, v: self.current[i + 1] },
            ];
            process_square(square, 0, false, self.levels, &mut self.sink);
        }
        std::mem::swap(&mut self.previous, &mut self.current);
        self.row += 1;
        self.sink.end_of_row();
    }
}

/// GDAL's `SegmentMerger` for lines: a line is written once a row of squares has not extended it,
/// or when joining two lines closes it.
struct LineMerger {
    mergers: Vec<Merger>,
    /// Lines written and not yet taken, with their level slot, in GDAL's order.
    done: Vec<(usize, VecDeque<Position>)>,
}

impl LineMerger {
    fn new(levels: usize) -> Self {
        Self { mergers: (0..levels).map(|_| Merger::new(false)).collect(), done: Vec::new() }
    }

    /// Queues the lines left after the last row, by level and in list order, for writing.
    fn finish(&mut self) {
        for (slot, merger) in self.mergers.iter_mut().enumerate() {
            self.done.extend(std::mem::take(&mut merger.lines).into_values().map(|line| (slot, line.points)));
        }
    }
}

impl Sink for LineMerger {
    const POLYGONIZE: bool = false;
    fn segment(&mut self, slot: usize, start: Position, end: Position) {
        if let Some(line) = self.mergers[slot].add(start, end) {
            self.done.push((slot, line));
        }
    }

    fn end_of_row(&mut self) {
        for (slot, merger) in self.mergers.iter_mut().enumerate() {
            self.done.extend(merger.take_unmerged().into_iter().map(|line| (slot, line)));
        }
    }
}

// Borders of a subdivided square that face nodata, as GDAL's `Square` bit flags.
const LEFT: u8 = 1;
const LOWER: u8 = 2;
const RIGHT: u8 = 4;
const UPPER: u8 = 8;

/// GDAL's `FixedLevelRangeIterator::range`: the indices of the levels crossed between two values.
fn level_range(levels: &[f64], a: f64, b: f64) -> (usize, usize) {
    let (low, high) = if a > b { (b, a) } else { (a, b) };
    let first = levels.partition_point(|&l| l < fudge(low, l));
    if low == high {
        return (first, first);
    }
    (first, levels.partition_point(|&l| l <= fudge(high, l)).max(first))
}

/// One square of four pixel centres stored as NW, NE, SW, SE (GDAL's `Square::process`).
fn process_square<S: Sink>(p: [Point; 4], borders: u8, split: bool, levels: &[f64], sink: &mut S) {
    let nan = |i: usize| p[i].v.is_nan();
    let n = (0..4).filter(|&i| nan(i)).count();
    if n == 4 {
        return;
    }
    let flag = |missing: bool, border: u8| if missing { border } else { 0 };
    if n > 0 {
        let center = Point {
            x: (p[0].x + p[3].x) * 0.5,
            y: (p[0].y + p[3].y) * 0.5,
            v: [p[2], p[0], p[3], p[1]].iter().map(|p| if p.v.is_nan() { 0.0 } else { p.v }).sum::<f64>() / (4 - n) as f64,
        };
        let (top, left, bottom, right) = (midpoint(p[0], p[1]), midpoint(p[0], p[2]), midpoint(p[2], p[3]), midpoint(p[1], p[3]));
        for (corner, child, child_borders) in [
            (0, [p[0], top, left, center], flag(nan(1), RIGHT) | flag(nan(2), LOWER)),
            (1, [top, p[1], center, right], flag(nan(3), LOWER) | flag(nan(0), LEFT)),
            (2, [left, center, p[2], bottom], flag(nan(3), RIGHT) | flag(nan(0), UPPER)),
            (3, [center, right, bottom, p[3]], flag(nan(2), LEFT) | flag(nan(1), UPPER)),
        ] {
            if !nan(corner) {
                process_square(child, child_borders, true, levels, sink);
            }
        }
        return;
    }
    if S::POLYGONIZE && borders != 0 {
        // A border between two values belongs, piece by piece, to the bands it crosses: the piece
        // up to level L goes to L's slot and the rest to the slot past the last crossed level.
        for border in [UPPER, LEFT, RIGHT, LOWER] {
            if borders & border == 0 {
                continue;
            }
            let (a, b, edge) = match border {
                LEFT => (p[0], p[2], 0),
                LOWER => (p[2], p[3], 1),
                RIGHT => (p[3], p[1], 2),
                _ => (p[1], p[0], 3),
            };
            let (mut last, mut end) = ((a.x, a.y), (b.x, b.y));
            if a.v > b.v {
                std::mem::swap(&mut last, &mut end);
            }
            let reverse = a.v > b.v && (border == UPPER || border == LEFT);
            let (first, past) = level_range(levels, a.v, b.v);
            for (i, &level) in levels.iter().enumerate().take(past).skip(first) {
                let next = interpolate(p, edge, level, !split);
                if reverse {
                    sink.segment(i, next, last)
                } else {
                    sink.segment(i, last, next)
                }
                last = next;
            }
            if reverse { sink.segment(past, end, last) } else { sink.segment(past, last, end) }
        }
    }
    let low = p.iter().map(|p| p.v).fold(f64::INFINITY, f64::min);
    let high = p.iter().map(|p| p.v).fold(f64::NEG_INFINITY, f64::max);
    let (first, end) = level_range(levels, low, high);
    for (i, &level) in levels.iter().enumerate().take(end).skip(first) {
        // Case bits use GDAL's NW, SW, SE, NE order; p is stored as NW, NE, SW, SE.
        let bits = u8::from(level < fudge(p[0].v, level))
            | (u8::from(level < fudge(p[2].v, level)) << 1)
            | (u8::from(level < fudge(p[3].v, level)) << 2)
            | (u8::from(level < fudge(p[1].v, level)) << 3);
        // Edges are 0 left, 1 lower, 2 right and 3 upper; values above the level lie to the
        // right of each oriented segment.
        let pairs: &[(usize, usize)] = match bits {
            0 | 15 => &[],
            1 => &[(3, 0)],
            2 => &[(0, 1)],
            4 => &[(1, 2)],
            8 => &[(2, 3)],
            3 => &[(3, 1)],
            6 => &[(0, 2)],
            12 => &[(1, 3)],
            9 => &[(2, 0)],
            14 => &[(0, 3)],
            13 => &[(1, 0)],
            11 => &[(2, 1)],
            7 => &[(3, 2)],
            5 | 10 => &[(0, 1), (2, 3)],
            _ => unreachable!(),
        };
        for &(a, b) in pairs {
            let a = interpolate(p, a, level, !split);
            let b = interpolate(p, b, level, !split);
            sink.segment(i, a, b);
            if S::POLYGONIZE {
                // The same segment also bounds the band above the level.
                sink.segment(i + 1, a, b);
            }
        }
    }
}

fn interpolate(p: [Point; 4], edge: usize, level: f64, split: bool) -> Position {
    let (mut a, mut b, horizontal) = match edge {
        0 => (p[2], p[0], false),
        1 => (p[2], p[3], true),
        2 => (p[3], p[1], false),
        _ => (p[0], p[1], true),
    };
    if split {
        let mid = midpoint(a, b);
        let (fa, fm) = (fudge(a.v, level), fudge(mid.v, level));
        if (fa < level && level < fm) || (fa > level && level > fm) {
            b = mid;
        } else {
            a = mid;
        }
    }
    let fa = fudge(a.v, level);
    let ratio = (level - fa) / (fudge(b.v, level) - fa);
    if horizontal { (a.x * (1.0 - ratio) + b.x * ratio, a.y) } else { (a.x, a.y * (1.0 - ratio) + b.y * ratio) }
}

fn key(p: Position) -> (u64, u64) {
    (if p.0 == 0.0 { 0 } else { p.0.to_bits() }, if p.1 == 0.0 { 0 } else { p.1.to_bits() })
}

/// GDAL's `SegmentMerger` for one level slot. Lines are kept in creation order, which is GDAL's
/// list order (a merge keeps the earlier list position), and found through their end points
/// instead of GDAL's linear scan; the first matching line in list order and GDAL's order of
/// end-point tests are preserved, so lines and rings start and run as GDAL's do.
struct Merger {
    /// Whether rings close as soon as a segment joins a line's two ends (GDAL's `polygonize`).
    polygonize: bool,
    lines: BTreeMap<usize, Line>,
    next: usize,
    fronts: HashMap<(u64, u64), Vec<usize>>,
    backs: HashMap<(u64, u64), Vec<usize>>,
}

/// GDAL's `LineStringEx`: a line and whether the current row extended it.
struct Line {
    points: VecDeque<Position>,
    merged: bool,
}

impl Merger {
    fn new(polygonize: bool) -> Self {
        Self { polygonize, lines: BTreeMap::new(), next: 0, fronts: HashMap::new(), backs: HashMap::new() }
    }

    fn ends(&self, id: usize) -> (Position, Position) {
        let line = &self.lines[&id].points;
        (line[0], line[line.len() - 1])
    }

    fn index(&mut self, id: usize) {
        let (front, back) = self.ends(id);
        self.fronts.entry(key(front)).or_default().push(id);
        self.backs.entry(key(back)).or_default().push(id);
    }

    fn unindex(&mut self, id: usize) {
        let (front, back) = self.ends(id);
        for (map, point) in [(&mut self.fronts, front), (&mut self.backs, back)] {
            if let Some(ids) = map.get_mut(&key(point)) {
                ids.retain(|&i| i != id);
                if ids.is_empty() {
                    map.remove(&key(point));
                }
            }
        }
    }

    /// The first line in list order, after `after` when given, with an end point in `points`.
    /// GDAL's loop takes the first line with any matching end, testing each line's four ends
    /// before the next line; the caller then applies GDAL's test order to the line found here.
    fn first(&self, after: Option<usize>, points: [(bool, Position); 4]) -> Option<usize> {
        points
            .into_iter()
            .filter_map(|(front, p)| if front { self.fronts.get(&key(p)) } else { self.backs.get(&key(p)) })
            .flatten()
            .copied()
            .filter(|&id| after.is_none_or(|a| id > a))
            .min()
    }

    /// Adds a segment; returns the line it closes into a ring, to be written.
    fn add(&mut self, start: Position, end: Position) -> Option<VecDeque<Position>> {
        if start == end {
            return None;
        }
        let Some(it) = self.first(None, [(false, end), (true, end), (false, start), (true, start)]) else {
            let id = self.next;
            self.next += 1;
            self.lines.insert(id, Line { points: VecDeque::from([start, end]), merged: true });
            self.index(id);
            return None;
        };
        self.unindex(it);
        let line = self.lines.get_mut(&it)?;
        line.merged = true;
        let points = &mut line.points;
        if points.back() == Some(&end) {
            points.push_back(start);
        } else if points.front() == Some(&end) {
            points.push_front(start);
        } else if points.back() == Some(&start) {
            points.push_back(end);
        } else {
            points.push_front(end);
        }
        if self.polygonize && points.front() == points.back() {
            return self.lines.remove(&it).map(|line| line.points);
        }
        let (front, back) = self.ends(it);
        // A segment joins at most two lines; GDAL only looks at lines after the first match.
        let Some(other) = self.first(Some(it), [(true, back), (false, front), (false, back), (true, front)]) else {
            self.index(it);
            return None;
        };
        self.unindex(other);
        let (mut line, mut next) = (self.lines.remove(&it)?.points, self.lines.remove(&other)?.points);
        let (id, merged) = if line.back() == next.front() {
            line.pop_back();
            line.append(&mut next);
            (it, line)
        } else if next.back() == line.front() {
            line.pop_front();
            next.append(&mut line);
            (other, next)
        } else if line.back() == next.back() {
            line.pop_back();
            line.extend(next.into_iter().rev());
            (it, line)
        } else {
            line.pop_front();
            for p in next {
                line.push_front(p);
            }
            (it, line)
        };
        if merged.front() == merged.back() {
            return Some(merged);
        }
        self.lines.insert(id, Line { points: merged, merged: true });
        self.index(id);
        None
    }

    /// Removes and returns, in list order, the lines the last row did not extend, and marks the
    /// others as not extended (GDAL's `endOfLine` and `beginningOfLine` for lines).
    fn take_unmerged(&mut self) -> Vec<VecDeque<Position>> {
        let stale: Vec<usize> = self
            .lines
            .iter_mut()
            .filter_map(|(&id, line)| {
                let stale = !line.merged;
                line.merged = false;
                stale.then_some(id)
            })
            .collect();
        stale
            .into_iter()
            .filter_map(|id| {
                self.unindex(id);
                self.lines.remove(&id).map(|line| line.points)
            })
            .collect()
    }
}

/// A ring and the rings directly inside it (GDAL's `PolygonRingAppender::Ring`).
struct RingNode {
    points: Vec<Position>,
    /// Smallest and largest y of `points`.
    y_span: (f64, f64),
    children: Vec<RingNode>,
}

impl RingNode {
    fn new(points: Vec<Position>) -> Self {
        let y_span = points.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| (lo.min(p.1), hi.max(p.1)));
        Self { points, y_span, children: Vec::new() }
    }

    /// Whether `y` is within the half-open y-span `[min, max)` that [`inside`] can count a
    /// crossing in; outside it the winding number is zero.
    fn spans(&self, y: f64) -> bool {
        self.y_span.0 <= y && y < self.y_span.1
    }
}

/// Whether the first point of `ring` is inside `other`, by winding number.
fn inside(ring: &[Position], other: &[Position]) -> bool {
    let c = ring[0];
    let left = |p0: Position, p1: Position| (p1.0 - p0.0) * (c.1 - p0.1) - (c.0 - p0.0) * (p1.1 - p0.1) > 0.0;
    let mut winding = 0;
    for w in other.windows(2) {
        let (p1, p2) = (w[0], w[1]);
        if p1.1 <= c.1 {
            if p2.1 > c.1 && left(p1, p2) {
                winding += 1;
            }
        } else if p2.1 <= c.1 && !left(p1, p2) {
            winding -= 1;
        }
    }
    winding != 0
}

/// `std::partition` as libc++ and libstdc++ implement it for bidirectional iterators: elements
/// satisfying `keep` move to the front; returns the start of the rest.
fn partition<T>(v: &mut [T], keep: impl Fn(&T) -> bool) -> usize {
    let (mut first, mut last) = (0, v.len());
    loop {
        loop {
            if first == last {
                return first;
            }
            if !keep(&v[first]) {
                break;
            }
            first += 1;
        }
        loop {
            last -= 1;
            if first == last {
                return first;
            }
            if keep(&v[last]) {
                break;
            }
        }
        v.swap(first, last);
        first += 1;
    }
}

/// Nests a ring under the innermost ring containing it, adopting the rings it contains.
///
/// A ring's first point outside another ring's y-span crosses none of its edges under the
/// half-open rule of [`inside`], so the span is tested first. This skips the winding test without
/// changing any result, which keeps the nesting fast for bands fragmented into many rings.
fn nest(mut list: &mut Vec<RingNode>, points: Vec<Position>) {
    let y = points[0].1;
    while let Some(i) = list.iter().position(|r| r.spans(y) && inside(&points, &r.points)) {
        list = &mut list[i].children;
    }
    let mut node = RingNode::new(points);
    let split = partition(list, |r| !(node.spans(r.points[0].1) && inside(&r.points, &node.points)));
    node.children.extend(list.drain(split..));
    list.push(node);
}

type Part = (Vec<Position>, Vec<Vec<Position>>);

/// Rings at even depths are exteriors with their children as holes, written a sibling list at a
/// time before the rings nested in those holes (GDAL's recursive `processTree`). An explicit
/// stack keeps deeply nested bands, such as many concentric annuli, off the call stack.
fn parts(tree: Vec<RingNode>, out: &mut Vec<Part>) {
    let mut pending = vec![tree];
    while let Some(tree) = pending.pop() {
        let mut nested = Vec::new();
        for r in tree {
            let mut holes = Vec::new();
            for child in r.children {
                holes.push(child.points);
                nested.push(child.children);
            }
            out.push((r.points, holes));
        }
        pending.extend(nested.into_iter().rev());
    }
}

/// A level as a map key; levels are finite and -0 is stored as 0.
#[derive(Clone, Copy, PartialEq)]
struct LevelKey(f64);
impl Eq for LevelKey {}
impl PartialOrd for LevelKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for LevelKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// GDAL's polygon pipeline: a `SegmentMerger` per level slot feeding a `PolygonRingAppender`.
/// Slot `i` collects the band below `levels[i]`; the first slot (below the lowest level) and the
/// last (above the highest) are skipped, as GDAL skips them.
struct Polygonizer {
    levels: Vec<f64>,
    top: f64,
    mergers: Vec<Merger>,
    rings: BTreeMap<LevelKey, Vec<RingNode>>,
}

impl Polygonizer {
    fn new(levels: Vec<f64>, top: f64) -> Self {
        let mergers = (0..=levels.len()).map(|_| Merger::new(true)).collect();
        Self { levels, top, mergers, rings: BTreeMap::new() }
    }

    fn level(&self, slot: usize) -> f64 {
        // std::map<double> keys: -0 and 0 are the same level.
        let v = self.levels.get(slot).copied().unwrap_or(self.top);
        if v == 0.0 { 0.0 } else { v }
    }

    fn skipped(&self, slot: usize) -> bool {
        slot == 0 || slot == self.levels.len()
    }

    /// A line reaching the ring appender: a skipped slot still records its level.
    fn add_line(&mut self, slot: usize, line: VecDeque<Position>) {
        let skipped = self.skipped(slot);
        let rings = self.rings.entry(LevelKey(self.level(slot))).or_default();
        if !skipped && !line.is_empty() {
            nest(rings, line.into());
        }
    }

    /// Passes each band to `band`, as (lower level, upper level, parts), in ascending order. A
    /// band's lower level is the level of the previous entry, starting from `lowest`.
    fn finish(mut self, lowest: f64, mut band: impl FnMut(f64, f64, Vec<Part>) -> Result<()>) -> Result<()> {
        // Lines that never closed are written as they are, in slot and list order.
        for slot in 0..self.mergers.len() {
            if self.skipped(slot) {
                continue;
            }
            for line in std::mem::take(&mut self.mergers[slot].lines).into_values() {
                self.add_line(slot, line.points);
            }
        }
        let mut current = lowest;
        for (LevelKey(level), tree) in self.rings {
            let lower = std::mem::replace(&mut current, level);
            let mut collected = Vec::new();
            parts(tree, &mut collected);
            if !collected.is_empty() {
                band(lower, level, collected)?;
            }
        }
        Ok(())
    }
}

impl Sink for Polygonizer {
    const POLYGONIZE: bool = true;
    fn segment(&mut self, slot: usize, start: Position, end: Position) {
        if let Some(ring) = self.mergers[slot].add(start, end) {
            self.add_line(slot, ring);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DEM with a peak, a pit, saddles, exact-level ties and nodata pixels.
    fn dem() -> RasterDataset {
        let (cols, rows) = (37usize, 29usize);
        let values: Vec<f64> = (0..rows * cols)
            .map(|i| {
                let (x, y) = ((i % cols) as f64, (i / cols) as f64);
                if (i * 7) % 23 == 0 { -9999. } else { ((x / 4.).sin() + (y / 3.).cos()) * 10. + (x * y % 5.).round() }
            })
            .collect();
        let cfg = crate::RasterConfig { cols, rows, bands: 1, data_type: crate::DataType::F32, nodata: -9999., ..Default::default() };
        let mut r = RasterDataset::new(crate::Raster::from_data(cfg, values).unwrap(), true);
        r.set_geo_transform([500., 2., 0.25, 900., 0.1, -2.]);
        r
    }

    /// The layer of a raster read by window in strips of `rows` rows.
    fn strips_layer(src: &mut crate::LazyRaster, header: &RasterDataset, options: &ContourOptions, rows: usize) -> Layer {
        Source::Strips { src, header, rows }.layer(options).unwrap()
    }

    #[test]
    fn strips_of_any_height_give_the_in_memory_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        let path = path.to_str().unwrap();
        let ds = dem();
        crate::write_raster_dataset(&ds, path, &Default::default()).unwrap();
        let mut src = crate::open_raster_lazy(path).unwrap();
        assert!(src.shared_dataset().is_none());
        let header = src.header();
        for options in [
            ContourOptions { interval: Some(2.5), with_z: true, ..Default::default() },
            ContourOptions { levels: vec![-3., 0., 0.5, 7.], ..Default::default() },
            ContourOptions { interval: Some(4.), offset: 1., polygons: true, ..Default::default() },
            ContourOptions { levels: vec![f64::MIN, 0., 6., f64::MAX], polygons: true, with_z: true, ..Default::default() },
            ContourOptions { exp_base: Some(2.), ignore_nodata: true, polygons: true, ..Default::default() },
        ] {
            let expected = contour(&ds, &options).unwrap();
            assert!(!expected.features.is_empty());
            for strip in [1, 2, 5, 29, 100] {
                let out = strips_layer(&mut src, &header, &options, strip);
                // Features hold no `PartialEq`: their debug text compares every value, bit for bit.
                assert_eq!(format!("{:?}", out.features), format!("{:?}", expected.features), "{options:?} in strips of {strip} rows");
                assert_eq!(format!("{:?}", out.schema.fields()), format!("{:?}", expected.schema.fields()));
                assert_eq!(out.geom_type, expected.geom_type);
            }
            assert_eq!(format!("{:?}", contour_lazy(&mut src, &options).unwrap().features), format!("{:?}", expected.features));
        }
    }

    /// The files `path` consists of, by name.
    fn files(path: &std::path::Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
        let stem = path.file_stem().unwrap();
        let entries = std::fs::read_dir(path.parent().unwrap()).unwrap().map(|e| e.unwrap().path());
        let mut files: Vec<_> = entries
            .filter(|p| p.file_stem() == Some(stem))
            .map(|p| {
                let mut bytes = std::fs::read(&p).unwrap();
                // A GeoPackage records when it was written, to the second.
                crate::stream::tests::blank_timestamps(&mut bytes);
                (p.extension().unwrap().to_owned(), bytes)
            })
            .collect();
        files.sort();
        files
    }

    #[test]
    fn chunks_of_any_size_write_the_file_of_the_whole_layer() {
        let dir = tempfile::tempdir().unwrap();
        let tif = dir.path().join("dem.tif");
        let tif = tif.to_str().unwrap();
        let ds = dem();
        crate::write_raster_dataset(&ds, tif, &Default::default()).unwrap();
        let formats = ["geojson", "geojsonl", "csv", "shp", "gpkg", "fgb", "parquet", "kml"];
        let formats = formats
            .into_iter()
            .filter(|e| crate::formats::VectorDriver::for_extension(&format!("a.{e}")).unwrap().missing_feature().is_none());
        for (k, ext) in formats.enumerate() {
            for (n, options) in [
                ContourOptions { interval: Some(2.5), ..Default::default() },
                ContourOptions {
                    interval: Some(2.5),
                    with_z: true,
                    field_name: "z".into(),
                    layer_name: "a b".into(),
                    ..Default::default()
                },
                ContourOptions { interval: Some(4.), polygons: true, with_z: true, ..Default::default() },
                // No line: an empty layer.
                ContourOptions { levels: vec![1e6], ..Default::default() },
            ]
            .iter()
            .enumerate()
            {
                let name = |way: &str| {
                    let folder = dir.path().join(format!("{way}{k}{n}"));
                    std::fs::create_dir_all(&folder).unwrap();
                    folder.join(format!("out.{ext}"))
                };
                // GeoParquet pages end where chunks do: its features are compared, not its bytes.
                let same = |a: &std::path::Path, b: &std::path::Path| {
                    let features = |p: &std::path::Path| {
                        let layers = crate::open_vector(p.to_str().unwrap(), &Default::default()).unwrap().layers;
                        layers.iter().map(|l| format!("{:?} {:?} {:?}", l.schema.fields(), l.geom_type, l.features)).collect::<Vec<_>>()
                    };
                    if ext == "parquet" { features(a) == features(b) } else { files(a) == files(b) }
                };
                let whole = name("whole");
                crate::write_vector(&[contour(&ds, options).unwrap()], whole.to_str().unwrap(), &Default::default()).unwrap();
                for chunk in [1, 5000, usize::MAX] {
                    let path = name(&format!("chunk{chunk}-"));
                    let mut lazy = crate::open_raster_lazy(tif).unwrap();
                    write_contours(&mut lazy, options, path.to_str().unwrap(), &Default::default(), chunk).unwrap();
                    assert!(same(&path, &whole), "{ext}, {options:?}, chunks of {chunk} bytes");
                    // Again over the file written, from the raster in memory.
                    let mut memory = crate::LazyRaster::from(ds.clone());
                    write_contours(&mut memory, options, path.to_str().unwrap(), &Default::default(), chunk).unwrap();
                    assert!(same(&path, &whole), "{ext}, {options:?}, chunks of {chunk} bytes over a file");
                }
            }
        }
    }

    /// A raster whose last rows cannot be read: its first strips give contours before the failure.
    #[test]
    fn a_failed_read_leaves_the_output_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let tif = dir.path().join("dem.tif");
        let side = 64;
        let values = (0..side * side).map(|i| ((i % side) as f64 - 30.).hypot((i / side % 16) as f64 - 8.)).collect();
        let cfg = crate::RasterConfig { cols: side, rows: side, bands: 1, data_type: crate::DataType::F32, ..Default::default() };
        let ds = RasterDataset::new(crate::Raster::from_data(cfg, values).unwrap(), false);
        let write = crate::RasterWriteOptions {
            compression: Some("DEFLATE".into()),
            creation_options: vec![("BLOCKYSIZE".into(), "8".into())],
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, tif.to_str().unwrap(), &write).unwrap();
        let options = ContourOptions { levels: vec![3., 5.], ..Default::default() };
        let mut bytes = std::fs::read(&tif).unwrap();
        let tail = bytes.len() * 3 / 4;
        bytes[tail..].fill(0xff);
        std::fs::write(&tif, bytes).unwrap();
        let run = |path: &std::path::Path| {
            let mut src = crate::open_raster_lazy(tif.to_str().unwrap()).unwrap();
            let header = src.header();
            let mut sent = 0;
            // Strips of 8 rows, a chunk a line: the output is begun before the read fails.
            let path = path.to_str().unwrap();
            let output = crate::stream::ChunkedOutput::new(path, &Default::default()).unwrap().unwrap();
            let schema = output_layer(&header, &options).unwrap();
            let done = output.write(&schema, |send| {
                contour_in_strips(&mut src, &header, &options, 8, &mut |f| {
                    sent += 1;
                    send(vec![f])
                })
            });
            assert!(done.is_err() && sent > 1, "{path}: {done:?} after {sent} lines");
        };
        let mut kept = 0;
        for ext in ["geojson", "csv", "shp", "gpkg", "fgb", "parquet"] {
            if crate::formats::VectorDriver::for_extension(&format!("a.{ext}")).unwrap().missing_feature().is_some() {
                continue;
            }
            let path = dir.path().join(format!("new_{ext}.{ext}"));
            run(&path);
            assert!(files(&path).is_empty(), "{ext}");
            if ext != "shp" {
                std::fs::write(&path, "kept").unwrap();
                run(&path);
                assert_eq!(std::fs::read(&path).unwrap(), b"kept", "{ext}");
                kept += 1;
            }
        }
        // An existing Shapefile, whatever the case of its extensions, or a part of one is written
        // whole, once every contour is known.
        for (k, ext) in ["shp", "SHP", "dbf", "Prj", "qix"].into_iter().enumerate() {
            std::fs::write(dir.path().join(format!("old{k}.{ext}")), "kept").unwrap();
            let shp = dir.path().join(format!("old{k}.shp"));
            assert!(crate::stream::ChunkedOutput::new(shp.to_str().unwrap(), &Default::default()).unwrap().is_none(), "{ext}");
        }
        // The raster, the outputs kept and the Shapefile parts: no temporary file is left.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), kept + 6);
    }

    #[test]
    fn an_integer_wider_than_the_columns_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.shp");
        let options = ContourOptions { interval: Some(2.5), ..Default::default() };
        let layer = contour(&dem(), &options).unwrap();
        let schema = output_layer(&dem(), &options).unwrap();
        let output = crate::stream::ChunkedOutput::new(path.to_str().unwrap(), &Default::default()).unwrap().unwrap();
        let mut wide = layer.features[1].clone();
        wide.attributes[0] = FieldValue::Integer(i64::from(i32::MAX) + 1);
        let failed = output
            .write(&schema, |send| {
                send(vec![layer.features[0].clone()])?;
                send(vec![wide])
            })
            .unwrap_err();
        assert!(matches!(failed, Error::ResourceLimit(_)), "{failed}");
        assert!(!path.exists());
    }

    /// Levels past 32 bits are real numbers, which no output column narrows: only IDs are refused.
    #[test]
    fn levels_beyond_32_bits_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let values = (0..32 * 32).map(|i| (i / 32) as f64 * 1e9).collect();
        let cfg = crate::RasterConfig { cols: 32, rows: 32, bands: 1, data_type: crate::DataType::F64, ..Default::default() };
        let ds = RasterDataset::new(crate::Raster::from_data(cfg, values).unwrap(), false);
        let options = ContourOptions { levels: vec![0.5e9, 1.5e9, 5.5e9, 20.5e9], ..Default::default() };
        let expected = contour(&ds, &options).unwrap();
        assert_eq!(expected.features.len(), 4);
        for ext in ["shp", "parquet"] {
            if crate::formats::VectorDriver::for_extension(&format!("a.{ext}")).unwrap().missing_feature().is_some() {
                continue;
            }
            let path = dir.path().join(format!("out.{ext}"));
            let path = path.to_str().unwrap();
            write_contours(&mut crate::LazyRaster::from(ds.clone()), &options, path, &Default::default(), 1).unwrap();
            let read = crate::open_vector(path, &Default::default()).unwrap().layers.remove(0);
            let levels = |l: &Layer| l.features.iter().map(|f| f.attributes[1].as_f64().unwrap()).collect::<Vec<_>>();
            assert_eq!(levels(&read), levels(&expected), "{ext}");
        }
    }

    #[test]
    fn a_writer_that_fails_reports_its_own_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing/out.geojson");
        let mut src = crate::LazyRaster::from(dem());
        let options = ContourOptions { interval: Some(2.5), ..Default::default() };
        let failed = write_contours(&mut src, &options, path.to_str().unwrap(), &Default::default(), 1).unwrap_err();
        assert!(matches!(failed, Error::Io(_)), "{failed}");
    }

    /// A Zarr store is contoured a strip of rows at a time, as its windows are read alone, with
    /// the output of its whole read.
    #[cfg(feature = "zarr")]
    #[test]
    fn strips_of_a_zarr_store_give_the_in_memory_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.zarr");
        let path = path.to_str().unwrap();
        let mut ds = dem();
        // The Zarr writer stores north-up grids only.
        ds.set_geo_transform([500., 2., 0., 900., 0., -2.]);
        crate::write_raster_dataset(&ds, path, &crate::RasterWriteOptions { tile_size: Some(8), ..Default::default() }).unwrap();
        let mut src = crate::open_raster_lazy(path).unwrap();
        assert!(src.shared_dataset().is_none() && src.reads_by_window());
        let header = src.header();
        let whole = crate::open_raster(path).unwrap();
        for options in [
            ContourOptions { interval: Some(2.5), with_z: true, ..Default::default() },
            ContourOptions { interval: Some(4.), offset: 1., polygons: true, ..Default::default() },
        ] {
            let expected = contour(&whole, &options).unwrap();
            assert!(!expected.features.is_empty());
            assert_eq!(format!("{:?}", expected.features), format!("{:?}", contour(&ds, &options).unwrap().features));
            for strip in [1, 5, 8, 100] {
                let out = strips_layer(&mut src, &header, &options, strip);
                assert_eq!(format!("{:?}", out.features), format!("{:?}", expected.features), "{options:?} in strips of {strip} rows");
            }
            assert_eq!(format!("{:?}", contour_lazy(&mut src, &options).unwrap().features), format!("{:?}", expected.features));
        }
    }

    /// Strips of a Zarr store follow its rows of chunks (it has no blocks), so that each chunk is
    /// decoded once: 8 MiB strips of a store 1 MiB wide in 64-row chunks would decode each eight
    /// times.
    #[cfg(feature = "zarr")]
    #[test]
    fn strips_of_a_zarr_store_follow_its_rows_of_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.zarr");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("zarr.json"),
            r#"{"zarr_format": 3, "node_type": "array", "shape": [256, 1048576], "data_type": "uint8",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [64, 1048576]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
            "codecs": [{"name": "bytes"}], "dimension_names": ["y", "x"]}"#,
        )
        .unwrap();
        let mut src = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        assert_eq!(lazy_strip_rows(&mut src, 1), 64);
    }

    #[test]
    fn strips_follow_rows_of_blocks_up_to_64_mib() {
        // A row of 256-row Float32 blocks 1000 wide holds 1 MB: strips hold whole rows of blocks,
        // as many as fit in about 8 MiB.
        assert_eq!(contour_strip_rows(1000, 4, Some(256)), 2048);
        // A row of blocks larger than about 8 MiB but at most 64 MiB is one strip.
        assert_eq!(contour_strip_rows(16_384, 4, Some(1024)), 1024);
        assert_eq!(contour_strip_rows(16_384, 4, Some(1025)), (8 << 20) / (16_384 * 4));
        // 4096-row Float64 tiles of a raster 100,000 wide (3.2 GB a row of blocks) are not followed.
        assert_eq!(contour_strip_rows(100_000, 8, Some(4096)), (8 << 20) / 800_000);
        // Untiled, and a zero value size, give strips of about 8 MiB of at least one row.
        assert_eq!(contour_strip_rows(1000, 1, None), (8 << 20) / 1000);
        assert_eq!(contour_strip_rows(usize::MAX, 0, Some(16)), 1);
    }

    #[test]
    fn a_source_not_read_by_window_gives_its_whole_reads_contours() {
        // A VRT of a resampled source: its windows do not give its whole read's values.
        let dir = tempfile::tempdir().unwrap();
        let tif = dir.path().join("dem.tif");
        let tif = tif.to_str().unwrap();
        crate::write_raster_dataset(&dem(), tif, &Default::default()).unwrap();
        let vrt = dir.path().join("lanczos.vrt");
        std::fs::write(
            &vrt,
            format!(
                "<VRTDataset rasterXSize=\"20\" rasterYSize=\"15\"><VRTRasterBand dataType=\"Float32\" band=\"1\">\
                 <NoDataValue>-9999</NoDataValue><ComplexSource resampling=\"lanczos\"><SourceFilename relativeToVRT=\"0\">{tif}</SourceFilename>\
                 <SourceBand>1</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"37\" ySize=\"29\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"20\" ySize=\"15\"/></ComplexSource></VRTRasterBand></VRTDataset>"
            ),
        )
        .unwrap();
        let mut src = crate::open_raster_lazy(vrt.to_str().unwrap()).unwrap();
        assert!(!src.reads_by_window());
        let whole = src.read().unwrap();
        for options in [
            ContourOptions { interval: Some(2.5), ..Default::default() },
            ContourOptions { interval: Some(4.), polygons: true, ..Default::default() },
        ] {
            let expected = contour(&whole, &options).unwrap();
            assert!(!expected.features.is_empty());
            assert_eq!(format!("{:?}", contour_lazy(&mut src, &options).unwrap().features), format!("{:?}", expected.features));
        }
    }

    #[test]
    fn strips_of_a_later_band_give_its_in_memory_output() {
        // Band 2 is the DEM and band 1 a ramp: a strip read must hold only the selected band.
        let dem = dem();
        let (cols, rows) = (dem.raster.cols, dem.raster.rows);
        let mut values: Vec<f64> = (0..cols * rows).map(|i| (i % cols) as f64 * 3.).collect();
        values.extend((0..cols * rows).map(|i| dem.raster.data.get_f64(i)));
        let cfg = crate::RasterConfig { cols, rows, bands: 2, data_type: crate::DataType::F32, nodata: -9999., ..Default::default() };
        let mut ds = RasterDataset::new(crate::Raster::from_data(cfg, values).unwrap(), true);
        ds.set_geo_transform(dem.geo_transform());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bands.tif");
        let path = path.to_str().unwrap();
        crate::write_raster_dataset(&ds, path, &Default::default()).unwrap();
        let mut src = crate::open_raster_lazy(path).unwrap();
        let header = src.header();
        for options in [
            ContourOptions { band: 2, interval: Some(2.5), ..Default::default() },
            ContourOptions { band: 2, interval: Some(4.), polygons: true, ..Default::default() },
        ] {
            let expected = contour(&ds, &options).unwrap();
            assert_eq!(
                format!("{:?}", expected.features),
                format!("{:?}", contour(&dem, &ContourOptions { band: 1, ..options.clone() }).unwrap().features)
            );
            for strip in [1, 3, 29] {
                let out = strips_layer(&mut src, &header, &options, strip);
                assert_eq!(format!("{:?}", out.features), format!("{:?}", expected.features), "{options:?} in strips of {strip} rows");
            }
        }
    }
}
