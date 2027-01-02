//! Sample one or more real-valued raster bands at vector points, reprojecting their coordinates
//! for each raster. Sampling is nearest-neighbour (the pixel containing the point).

use std::collections::{BTreeMap, HashMap};

use crate::crs::{SpatialRef, Transformer};
use crate::raster::RasterData;
use crate::{Error, FieldDef, FieldType, FieldValue, Geometry, Layer, LazyRaster, RasterDataset, Result, Window, WindowOptions};

/// Target window byte ceiling for block-grouped lazy point sampling.
const SAMPLE_WINDOW_BYTES: usize = 16 << 20;

/// Fallback block edge in pixels when a [`LazyRaster`] does not report native block dimensions.
const DEFAULT_SAMPLE_BLOCK: usize = 64;

/// One raster band and the name of its output field in [`sample`].
pub struct SampleInput<'a> {
    /// Output field name. Collisions with existing or earlier sample fields get `_2`, `_3`, etc.
    pub field_name: String,
    /// Raster to sample. It is read into memory by the caller.
    pub raster: &'a RasterDataset,
    /// Band, from 1.
    pub band: usize,
}

/// One band to sample from a [`SampleSource`] and its output field name.
#[derive(Debug, Clone)]
pub struct SampleBand {
    /// Output field name. Collisions with existing or earlier sample fields get `_2`, `_3`, etc.
    pub field_name: String,
    /// Band, numbered from 1.
    pub band: usize,
}

/// Maximum number of raster paths preopened eagerly as [`SampleRaster::Open`] handles so
/// multi-layer vector inputs reuse headers and block caches without exceeding descriptor limits.
pub const MAX_PREOPENED_SAMPLE_RASTERS: usize = 64;

/// Raster backing a [`SampleSource`] in [`sample_lazy`] and [`sample_lazy_with_options`].
#[derive(Debug)]
pub enum SampleRaster {
    /// An open [`LazyRaster`] (local or remote COG/GeoTIFF, VRT, Zarr, or `LazyRaster::from(ds)`).
    Open(LazyRaster),
    /// A path or URL opened lazily while that source is sampled and closed immediately after,
    /// keeping open file descriptors bounded across long `@FILE` or wildcard lists.
    Path(String),
}

impl SampleRaster {
    /// Opens `path` lazily when `batch_len <= MAX_PREOPENED_SAMPLE_RASTERS`, or defers opening
    /// as [`SampleRaster::Path`] for larger batches so file descriptors stay bounded.
    pub fn from_path_in_batch(path: String, batch_len: usize) -> Result<Self> {
        if batch_len <= MAX_PREOPENED_SAMPLE_RASTERS {
            Ok(Self::Open(crate::open_raster_lazy_or_whole(&path)?.into_lazy()))
        } else {
            Ok(Self::Path(path))
        }
    }
}

impl From<LazyRaster> for SampleRaster {
    fn from(raster: LazyRaster) -> Self {
        Self::Open(raster)
    }
}

/// One raster source and the bands to sample from it in a single block-grouped pass.
#[derive(Debug)]
pub struct SampleSource {
    /// Raster to sample.
    pub raster: SampleRaster,
    /// Bands to sample from `raster`, in output field order.
    pub bands: Vec<SampleBand>,
}

/// Output controls for [`sample_with_options`] and [`sample_lazy_with_options`]. Defaults retain
/// input geometry and full precision.
#[derive(Debug, Clone, Default)]
pub struct SampleOptions {
    /// Reproject output geometries into this CRS after sampling. The input CRS must be known.
    pub dst_srs: Option<SpatialRef>,
    /// Round only newly sampled values to 0–15 decimal places. Ties round away from zero.
    /// Numeric fields remain floats; trailing zero display depends on the output format.
    pub decimal_places: Option<u8>,
}

fn validate_point_geometries(points: &Layer) -> Result<()> {
    for f in &points.features {
        match &f.geometry {
            Some(Geometry::Point(c)) if c.x.is_finite() && c.y.is_finite() => {}
            None => {}
            Some(Geometry::Point(_)) => return Err(Error::InvalidArgument(format!("feature {} has non-finite XY coordinates", f.fid))),
            _ => {
                return Err(Error::InvalidArgument(format!(
                    "feature {} is not a point; split multipart points with singlepart first",
                    f.fid
                )));
            }
        }
    }
    Ok(())
}

fn build_point_transformer(src: &SpatialRef, dst: &SpatialRef) -> Result<Option<Transformer>> {
    match (src.is_unknown(), dst.is_unknown()) {
        (true, true) => Ok(None),
        (true, false) | (false, true) => Err(Error::Crs("points and raster must both declare a CRS, or both have no CRS".into())),
        _ if src.same_as(dst) => Ok(None),
        _ => Ok(Some(Transformer::new(src, dst)?)),
    }
}

#[inline]
fn sample_pixel_with_nodata(
    data: &RasterData,
    data_type: crate::DataType,
    nodata: Option<f64>,
    int_nodata: Option<i128>,
    idx: usize,
) -> FieldValue {
    match data {
        RasterData::I64(values) => {
            let raw = values[idx];
            let valid = int_nodata.map_or_else(|| crate::histogram::is_valid(raw as f64, nodata, data_type), |nd| i128::from(raw) != nd);
            if valid { FieldValue::Float(raw as f64) } else { FieldValue::Null }
        }
        RasterData::U64(values) => {
            let raw = values[idx];
            let valid = int_nodata.map_or_else(|| crate::histogram::is_valid(raw as f64, nodata, data_type), |nd| i128::from(raw) != nd);
            if valid { FieldValue::Float(raw as f64) } else { FieldValue::Null }
        }
        _ => {
            let v = data.get_f64(idx);
            if v.is_finite() && crate::histogram::is_valid(v, nodata, data_type) { FieldValue::Float(v) } else { FieldValue::Null }
        }
    }
}

#[inline]
fn sample_dataset_pixel(ds: &RasterDataset, band: usize, row: usize, col: usize) -> FieldValue {
    let idx = (band - 1) * ds.raster.rows * ds.raster.cols + row * ds.raster.cols + col;
    sample_pixel_with_nodata(&ds.raster.data, ds.raster.data_type, ds.band_nodata(band), ds.band_integer_nodata(band), idx)
}

fn emit_projection_warning(layer_name: &str, field_name: &str, failures: usize) {
    if failures > 0 {
        let point_label = if failures == 1 { "point" } else { "points" };
        crate::warnings::warn(format!(
            "sample field '{field_name}' in layer '{layer_name}': could not transform {failures} {point_label} into the raster CRS; samples set to null"
        ));
    }
}

/// Maximum number of pixels per lazy sample window for `bytes_per_pixel` under `usable` memory.
fn sample_max_window_pixels(bytes_per_pixel: usize, usable: Option<u64>) -> usize {
    let max_bytes = usable.map_or(SAMPLE_WINDOW_BYTES, |m| usize::try_from(m / 16).unwrap_or(usize::MAX).clamp(4096, SAMPLE_WINDOW_BYTES));
    (max_bytes / bytes_per_pixel.max(1)).max(1)
}

/// Memory-bounded cell `(width, height)` for grouping point coordinates before windowed reads.
fn sample_cell_shape(block_size: Option<(usize, usize)>, bytes_per_pixel: usize, usable: Option<u64>) -> (usize, usize) {
    let max_pixels = sample_max_window_pixels(bytes_per_pixel, usable);
    let (bw, bh) = block_size.map(|(w, h)| (w.max(1), h.max(1))).unwrap_or((DEFAULT_SAMPLE_BLOCK, DEFAULT_SAMPLE_BLOCK));
    if bw.saturating_mul(bh) <= max_pixels {
        return (bw, bh);
    }
    let h = (max_pixels / bw).max(1).min(bh);
    if bw.saturating_mul(h) <= max_pixels {
        return (bw, h);
    }
    let side = (max_pixels as f64).sqrt().floor() as usize;
    let w = side.clamp(1, bw);
    let h = (max_pixels / w).clamp(1, bh);
    (w, h)
}

/// Adds a Float field per input raster band, retaining the points' geometry (including Z/M),
/// attributes, IDs and CRS. Null geometries, nodata, non-finite pixels and out-of-bounds samples
/// yield null fields. A point that cannot be transformed into a raster's CRS also yields a null
/// sample for that raster. Failures to construct a CRS transformation remain errors, as do
/// non-point geometries and non-finite point XY coordinates.
/// Per-point failures record one warning per output field with their count (see
/// [`crate::warnings::take`]); the CLI prints it to standard error.
///
/// Rasters may have different affine grids and CRSs; points are transformed for each raster,
/// leaving their output geometries unchanged. Missing CRSs are allowed only when both point
/// and raster CRS are missing, in which case coordinates are used directly. Complex rasters
/// and geolocation arrays are unsupported. Pixel values are represented as f64.
///
/// ```no_run
/// use terrio::ops::sample::{sample, SampleInput};
/// let points = terrio::open_vector("sites.gpkg", &Default::default())?;
/// let dem = terrio::open_raster("dem.tif")?;
/// let inputs = [SampleInput { field_name: "elevation".into(), raster: &dem, band: 1 }];
/// let sampled = sample(&points.layers[0], &inputs)?;
/// terrio::write_vector(&[sampled], "sampled.gpkg", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn sample(points: &Layer, inputs: &[SampleInput<'_>]) -> Result<Layer> {
    sample_with_options(points, inputs, &SampleOptions::default())
}

/// [`sample`] with optional output CRS and numeric rounding. Sampling always uses the original
/// points, so output reprojection cannot change the pixel selected. Output reprojection failures
/// are errors, even when sampling into an individual raster would have yielded null.
///
/// An in-memory [`RasterDataset`] holds all of its bands in one data type, which their nodata
/// values are compared in; a virtual raster with mixed band types already converted to `Float64`
/// therefore compares nodata with float tolerance here, whereas [`sample_lazy_with_options`]
/// reads and compares each band in its own type.
pub fn sample_with_options(points: &Layer, inputs: &[SampleInput<'_>], options: &SampleOptions) -> Result<Layer> {
    validate_decimal_places(options.decimal_places)?;
    if inputs.is_empty() {
        return Err(Error::InvalidArgument("sampling needs at least one raster band".into()));
    }
    validate_point_geometries(points)?;
    let src = SpatialRef::from_layer(points);
    let mut out = points.clone();
    for input in inputs {
        let ds = input.raster;
        check_raster(ds)?;
        check_band(ds, input.band)?;
        if input.field_name.trim().is_empty() {
            return Err(Error::InvalidArgument("sample field names cannot be empty".into()));
        }
        let dst = ds.crs();
        let ct = build_point_transformer(&src, &dst)?;
        let gt = ds.geo_transform();
        let det = gt[1] * gt[5] - gt[2] * gt[4];
        let name = super::geometry::unique_field(&out, &input.field_name);
        let index = out.schema.len();
        out.schema.add_field(FieldDef::new(name.clone(), FieldType::Float));
        let mut projection_failures = 0usize;
        for f in &mut out.features {
            let value = match &f.geometry {
                Some(Geometry::Point(c)) => {
                    let coords = match &ct {
                        Some(t) => t.transform(c.x, c.y),
                        None => Ok((c.x, c.y)),
                    };
                    let (x, y) = match coords {
                        Ok(xy) => xy,
                        Err(_) => {
                            projection_failures += 1;
                            f.set_by_index(index, FieldValue::Null);
                            continue;
                        }
                    };
                    let (dx, dy) = (x - gt[0], y - gt[3]);
                    let col = ((gt[5] * dx - gt[2] * dy) / det).floor();
                    let row = ((gt[1] * dy - gt[4] * dx) / det).floor();
                    if col >= 0.0 && row >= 0.0 && col < ds.raster.cols as f64 && row < ds.raster.rows as f64 {
                        sample_dataset_pixel(ds, input.band, row as usize, col as usize)
                    } else {
                        FieldValue::Null
                    }
                }
                _ => FieldValue::Null,
            };
            f.attributes.resize(index, FieldValue::Null);
            f.attributes.push(value);
        }
        emit_projection_warning(&points.name, &name, projection_failures);
    }
    finish_output(out, points.schema.len(), options.dst_srs.as_ref(), options.decimal_places)
}

/// [`sample`] over [`SampleSource`]s backed by [`LazyRaster`]s or paths, reading only the touched
/// blocks of the requested bands in row-major block order rather than loading whole rasters into
/// memory.
///
/// ```no_run
/// use terrio::ops::sample::{sample_lazy, SampleBand, SampleRaster, SampleSource};
/// let points = terrio::open_vector("sites.gpkg", &Default::default())?;
/// let mut sources = [SampleSource {
///     raster: SampleRaster::Path("https://example.com/cog.tif".into()),
///     bands: vec![SampleBand { field_name: "cog_b1".into(), band: 1 }],
/// }];
/// let sampled = sample_lazy(&points.layers[0], &mut sources)?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn sample_lazy(points: &Layer, sources: &mut [SampleSource]) -> Result<Layer> {
    sample_lazy_with_options(points, sources, &SampleOptions::default())
}

struct BandSlot {
    orig_band: usize,
    slot_in_group: usize,
    field_idx: usize,
}

struct BandTypeGroup {
    data_type: crate::DataType,
    bands: Vec<usize>,
    slots: Vec<BandSlot>,
}

struct CellHits {
    min_col: usize,
    max_col: usize,
    min_row: usize,
    max_row: usize,
    points: Vec<(usize, usize, usize)>,
}

struct CellRun {
    row_start: usize,
    row_end: usize,
    col_start: usize,
    col_end: usize,
    hits: CellHits,
}

/// Blocks in the rectangular bounding window of two merged cell windows.
fn bounding_block_count(min_col: usize, max_col: usize, min_row: usize, max_row: usize, block: (usize, usize)) -> usize {
    let (bw, bh) = block;
    let rows = max_row / bh - min_row / bh + 1;
    let cols = max_col / bw - min_col / bw + 1;
    rows.saturating_mul(cols)
}

/// The bounding window of two cell windows when it stays in budget.
fn merged_window(
    a: &CellHits,
    b: &CellHits,
    max_pixels: usize,
    block: (usize, usize),
    max_chunks: usize,
) -> Option<(usize, usize, usize, usize)> {
    let min_col = a.min_col.min(b.min_col);
    let max_col = a.max_col.max(b.max_col);
    let min_row = a.min_row.min(b.min_row);
    let max_row = a.max_row.max(b.max_row);
    if (max_col - min_col + 1).saturating_mul(max_row - min_row + 1) > max_pixels {
        return None;
    }
    (bounding_block_count(min_col, max_col, min_row, max_row, block) <= max_chunks.max(1)).then_some((min_col, max_col, min_row, max_row))
}

fn absorb_merged_window(hits: &mut CellHits, shape: (usize, usize, usize, usize), points: Vec<(usize, usize, usize)>) {
    hits.min_col = shape.0;
    hits.max_col = shape.1;
    hits.min_row = shape.2;
    hits.max_row = shape.3;
    hits.points.extend(points);
}

/// Coalesces horizontally contiguous touched cells `(cy, cx)..=(cy, cx_end)` and vertically
/// contiguous runs sharing the same `(col_start, col_end)` cell span whenever their combined
/// bounding window stays within `max_pixels` and `max_chunks` native blocks. Call this only when
/// the cell grid is the native block grid: adjacent touched cells are then adjacent blocks, so a
/// rectangular merge cannot cover an untouched native block.
fn coalesce_cells(cells: BTreeMap<(usize, usize), CellHits>, max_pixels: usize, block: (usize, usize), max_chunks: usize) -> Vec<CellHits> {
    let block = (block.0.max(1), block.1.max(1));
    let mut row_runs: Vec<CellRun> = Vec::with_capacity(cells.len());
    for ((cy, cx), cell) in cells {
        if let Some(last) = row_runs.last_mut()
            && last.row_end == cy
            && last.col_end + 1 == cx
            && let Some(shape) = merged_window(&last.hits, &cell, max_pixels, block, max_chunks)
        {
            last.col_end = cx;
            absorb_merged_window(&mut last.hits, shape, cell.points);
            continue;
        }
        row_runs.push(CellRun { row_start: cy, row_end: cy, col_start: cx, col_end: cx, hits: cell });
    }

    row_runs.sort_by_key(|r| (r.col_start, r.col_end, r.row_start));
    let mut merged: Vec<CellRun> = Vec::with_capacity(row_runs.len());
    for run in row_runs {
        if let Some(last) = merged.last_mut()
            && last.col_start == run.col_start
            && last.col_end == run.col_end
            && last.row_end + 1 == run.row_start
            && let Some(shape) = merged_window(&last.hits, &run.hits, max_pixels, block, max_chunks)
        {
            last.row_end = run.row_end;
            absorb_merged_window(&mut last.hits, shape, run.hits.points);
            continue;
        }
        merged.push(run);
    }
    merged.sort_by_key(|r| (r.row_start, r.col_start));
    merged.into_iter().map(|r| r.hits).collect()
}

/// [`sample_lazy`] with [`SampleOptions`] (output CRS reprojection and numeric rounding).
pub fn sample_lazy_with_options(points: &Layer, sources: &mut [SampleSource], options: &SampleOptions) -> Result<Layer> {
    validate_decimal_places(options.decimal_places)?;
    let total_bands: usize = sources.iter().map(|s| s.bands.len()).sum();
    if total_bands == 0 {
        return Err(Error::InvalidArgument("sampling needs at least one raster band".into()));
    }
    validate_point_geometries(points)?;
    let src = SpatialRef::from_layer(points);
    let mut out = points.clone();

    for source in sources {
        if source.bands.is_empty() {
            continue;
        }
        let mut owned_lazy;
        let lazy: &mut LazyRaster = match &mut source.raster {
            SampleRaster::Open(r) => r,
            SampleRaster::Path(path) => {
                owned_lazy = crate::open_raster_lazy_or_whole(path)?.into_lazy();
                &mut owned_lazy
            }
        };

        let header = lazy.header();
        check_raster(&header)?;
        let mut type_groups: Vec<BandTypeGroup> = Vec::new();
        let mut band_to_group_slot: HashMap<usize, (usize, usize)> = HashMap::with_capacity(source.bands.len());
        for b in &source.bands {
            check_band(&header, b.band)?;
            if b.field_name.trim().is_empty() {
                return Err(Error::InvalidArgument("sample field names cannot be empty".into()));
            }
            let dt = lazy.band_data_type(b.band);
            band_to_group_slot.entry(b.band).or_insert_with(|| {
                let group_idx = type_groups.iter().position(|g| g.data_type == dt).unwrap_or_else(|| {
                    let idx = type_groups.len();
                    type_groups.push(BandTypeGroup { data_type: dt, bands: Vec::new(), slots: Vec::new() });
                    idx
                });
                let slot_in_group = type_groups[group_idx].bands.len();
                type_groups[group_idx].bands.push(b.band);
                (group_idx, slot_in_group)
            });
        }

        let dst = header.crs();
        let ct = build_point_transformer(&src, &dst)?;
        let gt = header.geo_transform();
        let det = gt[1] * gt[5] - gt[2] * gt[4];
        let (cols, rows) = (header.raster.cols, header.raster.rows);

        let mut field_names = Vec::with_capacity(source.bands.len());
        for b in &source.bands {
            let name = super::geometry::unique_field(&out, &b.field_name);
            let field_idx = out.schema.len();
            out.schema.add_field(FieldDef::new(name.clone(), FieldType::Float));
            field_names.push(name);
            let (group_idx, slot_in_group) = band_to_group_slot[&b.band];
            type_groups[group_idx].slots.push(BandSlot { orig_band: b.band, slot_in_group, field_idx });
        }
        let new_len = out.schema.len();
        for f in &mut out.features {
            f.attributes.resize(new_len, FieldValue::Null);
        }

        let mut projection_failures = 0usize;
        let mut hits = Vec::new();
        for (feat_idx, f) in out.features.iter().enumerate() {
            let Some(Geometry::Point(c)) = &f.geometry else { continue };
            let coords = match &ct {
                Some(t) => t.transform(c.x, c.y),
                None => Ok((c.x, c.y)),
            };
            let (x, y) = match coords {
                Ok(xy) => xy,
                Err(_) => {
                    projection_failures += 1;
                    continue;
                }
            };
            let (dx, dy) = (x - gt[0], y - gt[3]);
            let col = ((gt[5] * dx - gt[2] * dy) / det).floor();
            let row = ((gt[1] * dy - gt[4] * dx) / det).floor();
            if col >= 0.0 && row >= 0.0 && col < cols as f64 && row < rows as f64 {
                hits.push((feat_idx, col as usize, row as usize));
            }
        }

        for name in &field_names {
            emit_projection_warning(&points.name, name, projection_failures);
        }

        if hits.is_empty() {
            continue;
        }

        if let Some(ds) = lazy.shared_dataset() {
            for &(feat_idx, col, row) in &hits {
                for group in &type_groups {
                    for slot in &group.slots {
                        out.features[feat_idx].attributes[slot.field_idx] = sample_dataset_pixel(&ds, slot.orig_band, row, col);
                    }
                }
            }
            continue;
        }
        if !lazy.reads_by_window() {
            let full = Window::full(cols, rows);
            for group in &type_groups {
                let win_ds = lazy.read_window(full, &WindowOptions { bands: group.bands.clone(), overview: None })?;
                for &(feat_idx, col, row) in &hits {
                    for slot in &group.slots {
                        out.features[feat_idx].attributes[slot.field_idx] = sample_dataset_pixel(&win_ds, slot.slot_in_group + 1, row, col);
                    }
                }
            }
            continue;
        }

        // `LazyRaster::read_window` checks its output buffer against `lazy.data_type()` as well as
        // the band group's native type, so size cells and coalesced windows against the larger of the two.
        let base_size = lazy.data_type().size_bytes();
        let max_group_bytes =
            type_groups.iter().map(|g| g.bands.len().saturating_mul(g.data_type.size_bytes().max(base_size))).max().unwrap_or(1);
        let max_group_bands = type_groups.iter().map(|g| g.bands.len()).max().unwrap_or(1).max(1);
        let chunk_budget = (crate::cog::MAX_PREFETCH_CHUNKS / max_group_bands).max(1);
        let usable = crate::usable_memory();
        let max_pixels = sample_max_window_pixels(max_group_bytes, usable);
        let native_block = lazy.block_size().map(|(w, h)| (w.max(1), h.max(1)));
        let (mut cell_w, mut cell_h) = sample_cell_shape(native_block, max_group_bytes, usable);
        if chunk_budget < 4 {
            // A cell no larger than its native blocks can still straddle a 2 x 2 corner of them.
            // Extreme band fan-in can leave fewer prefetch chunks than that; pixel cells keep even
            // the first unmerged window within the chunk ceiling.
            (cell_w, cell_h) = (1, 1);
        }
        let mut cells: BTreeMap<(usize, usize), CellHits> = BTreeMap::new();
        for (feat_idx, col, row) in hits {
            let key = (row / cell_h, col / cell_w);
            cells
                .entry(key)
                .and_modify(|cell| {
                    cell.min_col = cell.min_col.min(col);
                    cell.max_col = cell.max_col.max(col);
                    cell.min_row = cell.min_row.min(row);
                    cell.max_row = cell.max_row.max(row);
                    cell.points.push((feat_idx, col, row));
                })
                .or_insert_with(|| CellHits { min_col: col, max_col: col, min_row: row, max_row: row, points: vec![(feat_idx, col, row)] });
        }

        let (bw, bh) = native_block.unwrap_or((cell_w, cell_h));
        // Merge only whole native blocks whose single chunks fit the TIFF chunk limit. A shrunk
        // cell, one of an oversized strip, or a source with no known native grid is read as main
        // would read it: merging such cells can make the row reader's full-width rows cross the
        // limit their separate reads meet, or widen a window over chunks no point needs. Sources
        // that forward the merged windows to other rasters answer for those rasters' limits and
        // refuse to merge what they cannot check.
        let whole_native_cells = native_block.is_some_and(|block| block == (cell_w, cell_h)) && lazy.native_blocks_within_read_limit();
        let merged_cells =
            if whole_native_cells { coalesce_cells(cells, max_pixels, (bw, bh), chunk_budget) } else { cells.into_values().collect() };
        let group_opts: Vec<WindowOptions> = type_groups.iter().map(|g| WindowOptions { bands: g.bands.clone(), overview: None }).collect();

        let mut start = 0usize;
        while start < merged_cells.len() {
            let mut batch_chunks = 0usize;
            let mut end = start;
            while end < merged_cells.len() {
                let c = &merged_cells[end];
                let rows_touched = c.max_row / bh - c.min_row / bh + 1;
                let cols_touched = c.max_col / bw - c.min_col / bw + 1;
                let win_chunks = rows_touched.saturating_mul(cols_touched).max(1);
                if end > start && batch_chunks.saturating_add(win_chunks) > chunk_budget {
                    break;
                }
                batch_chunks = batch_chunks.saturating_add(win_chunks);
                end += 1;
            }
            let batch = &merged_cells[start..end];
            let windows: Vec<Window> =
                batch.iter().map(|c| Window::new(c.min_col, c.min_row, c.max_col - c.min_col + 1, c.max_row - c.min_row + 1)).collect();
            for (group, win_opts) in type_groups.iter().zip(&group_opts) {
                lazy.prefetch_windows(&windows, win_opts)?;
                for (cell, &win) in batch.iter().zip(&windows) {
                    let win_ds = lazy.read_window(win, win_opts)?;
                    for &(feat_idx, col, row) in &cell.points {
                        for slot in &group.slots {
                            out.features[feat_idx].attributes[slot.field_idx] =
                                sample_dataset_pixel(&win_ds, slot.slot_in_group + 1, row - win.y, col - win.x);
                        }
                    }
                }
            }
            start = end;
        }
    }

    finish_output(out, points.schema.len(), options.dst_srs.as_ref(), options.decimal_places)
}

pub(crate) fn validate_decimal_places(decimal_places: Option<u8>) -> Result<()> {
    if decimal_places.is_some_and(|places| places > 15) {
        return Err(Error::InvalidArgument("decimal places must be between 0 and 15".into()));
    }
    Ok(())
}

// Shared by sampling and zonal statistics: preserve source attributes and integer counts,
// round only newly computed float fields, then transform output geometry independently.
pub(crate) fn finish_output(
    mut layer: Layer,
    first_field: usize,
    dst_srs: Option<&SpatialRef>,
    decimal_places: Option<u8>,
) -> Result<Layer> {
    if let Some(places) = decimal_places {
        let factor = 10_f64.powi(i32::from(places));
        for feature in &mut layer.features {
            for value in feature.attributes.iter_mut().skip(first_field) {
                if let FieldValue::Float(v) = value {
                    let scaled = *v * factor;
                    // Avoid a multiply/divide round trip when no fractional digits remain:
                    // it can perturb large or already rounded values by one floating-point step.
                    if scaled.is_finite() && scaled.fract() != 0.0 {
                        *v = scaled.round() / factor;
                    }
                }
            }
        }
    }
    match dst_srs {
        Some(dst) => crate::vector::reproject_layer_owned(layer, dst),
        None => Ok(layer),
    }
}

pub(crate) fn check_band(ds: &RasterDataset, band: usize) -> Result<()> {
    if band == 0 || band > ds.band_count() {
        return Err(Error::InvalidArgument(format!(
            "band {band} does not exist (bands are numbered from 1; the raster has {})",
            ds.band_count()
        )));
    }
    Ok(())
}

pub(crate) fn check_raster(ds: &RasterDataset) -> Result<()> {
    if ds.complex || ds.geolocation.is_some() {
        return Err(Error::Unsupported("this operation needs real-valued raster bands with affine georeferencing".into()));
    }
    check_geo_transform(&ds.geo_transform(), "raster")?;
    if ds.raster.cols == 0 || ds.raster.rows == 0 || ds.band_count() == 0 {
        return Err(Error::InvalidArgument("the raster must have pixels and at least one band".into()));
    }
    Ok(())
}

/// A finite, invertible geotransform and a grid with pixels.
pub(crate) fn check_grid(gt: &[f64; 6], cols: usize, rows: usize) -> Result<()> {
    check_geo_transform(gt, "grid")?;
    if cols == 0 || rows == 0 {
        return Err(Error::InvalidArgument("the grid must have pixels".into()));
    }
    Ok(())
}

/// A finite, invertible geotransform of the `what` (raster or grid) named in the error.
fn check_geo_transform(gt: &[f64; 6], what: &str) -> Result<()> {
    let det = gt[1] * gt[5] - gt[2] * gt[4];
    if gt.iter().any(|v| !v.is_finite()) || det == 0.0 || !det.is_finite() {
        return Err(Error::InvalidArgument(format!("the {what} geotransform must be finite and invertible")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DataType, Feature, Raster, RasterConfig};

    #[test]
    fn sample_cell_shape_bounds_wide_and_multiband_windows_under_memory_limits() {
        // 512x512 tiled COG with 2 Float32 bands (8 B/px, 2 MiB <= 16 MiB) keeps native tile dimensions.
        assert_eq!(sample_cell_shape(Some((512, 512)), 2 * 4, None), (512, 512));

        // 4,096 x 1,024 striped F64 GeoTIFF (32 MiB block) under 24 MiB usable memory (1.5 MiB window budget)
        // shrinks cell height to 48 rows (4,096 * 48 * 8 = 1.5 MiB).
        let (w, h) = sample_cell_shape(Some((4_096, 1_024)), 8, Some(24 << 20));
        assert_eq!((w, h), (4_096, 48));
        assert!(w * h * 8 <= (24 << 20) / 16);

        // Ultra-wide 1,000,000 x 1,024 striped F64 GeoTIFF shrinks both width and height.
        let (uw, uh) = sample_cell_shape(Some((1_000_000, 1_024)), 8, Some(24 << 20));
        assert!(uw <= 512 && uh <= 512);
        assert!(uw * uh * 8 <= (24 << 20) / 16);

        // Extreme 1,000-band F64 raster under minimal budget falls back cleanly to 1x1 pixel reads.
        assert_eq!(sample_cell_shape(Some((512, 512)), 1_000 * 8, Some(4096)), (1, 1));
    }

    #[test]
    fn coalesce_cells_merges_adjacent_touched_runs_within_budget_without_spanning_gaps() {
        let hit = |idx: usize, col: usize, row: usize| CellHits {
            min_col: col,
            max_col: col,
            min_row: row,
            max_row: row,
            points: vec![(idx, col, row)],
        };
        let mut cells = BTreeMap::new();
        // 2x2 block of touched cells at rows 0..=1, cols 0..=1, plus a separate touched cell (0, 3) with gap at (0, 2).
        cells.insert((0, 0), hit(0, 10, 5));
        cells.insert((0, 1), hit(1, 260, 20));
        cells.insert((0, 3), hit(2, 800, 15));
        cells.insert((1, 0), hit(3, 12, 270));
        cells.insert((1, 1), hit(4, 280, 300));

        let merged = coalesce_cells(cells, 512 * 512, (1024, 1024), 64);
        assert_eq!(merged.len(), 2, "2x2 block merges into one window while (0, 3) stays separate across untouched (0, 2)");
        assert_eq!((merged[0].min_col, merged[0].max_col, merged[0].min_row, merged[0].max_row), (10, 280, 5, 300));
        assert_eq!(merged[0].points.len(), 4);
        assert_eq!((merged[1].min_col, merged[1].max_col, merged[1].min_row, merged[1].max_row), (800, 800, 15, 15));

        // Tight pixel budget splits consecutive striped rows once the combined bounding box would exceed `max_pixels`.
        let mut strips = BTreeMap::new();
        strips.insert((0, 0), hit(0, 0, 0));
        strips.insert((1, 0), hit(1, 99, 9));
        strips.insert((2, 0), hit(2, 50, 19));
        // Strips 0+1 span 100 x 10 = 1,000 pixels (<= 1,200); adding strip 2 would span 100 x 20 = 2,000 (> 1,200).
        let split = coalesce_cells(strips, 1_200, (1024, 1024), 64);
        assert_eq!(split.len(), 2);
        assert_eq!((split[0].min_row, split[0].max_row, split[0].points.len()), (0, 9, 2));
        assert_eq!((split[1].min_row, split[1].max_row, split[1].points.len()), (19, 19, 1));
    }

    #[test]
    fn coalesce_cells_merges_whole_native_blocks_within_budget() {
        let hit = |idx: usize, col: usize, row: usize| CellHits {
            min_col: col,
            max_col: col,
            min_row: row,
            max_row: row,
            points: vec![(idx, col, row)],
        };

        // Diagonal whole-block cells do not form a horizontal or vertical run, so they stay
        // separate instead of covering the two untouched blocks between them.
        let mut diagonal = BTreeMap::new();
        diagonal.insert((0, 0), hit(0, 10, 10));
        diagonal.insert((1, 1), hit(1, 280, 1_050));
        let diagonal = coalesce_cells(diagonal, 4_096, (256, 1024), 128);
        assert_eq!(diagonal.len(), 2, "diagonal native blocks are not a contiguous run");

        // A fully touched 2 x 2 rectangle of 256 x 1,024 native tiles merges exactly once.
        let mut filled = BTreeMap::new();
        filled.insert((0, 0), hit(0, 10, 10));
        filled.insert((0, 1), hit(1, 300, 20));
        filled.insert((1, 0), hit(2, 20, 1_030));
        filled.insert((1, 1), hit(3, 280, 1_050));
        let filled = coalesce_cells(filled, 512 * 2048, (256, 1024), 4);
        assert_eq!(filled.len(), 1, "fully covered native blocks merge exactly");
        assert_eq!(filled[0].points.len(), 4);

        // Contiguous one-row strips merge only up to the per-window chunk ceiling.
        let mut strips = BTreeMap::new();
        for row in 0..4 {
            strips.insert((row, 0), hit(row, 128, row));
        }
        let limited = coalesce_cells(strips, 1_000_000, (256, 1), 2);
        assert_eq!(limited.len(), 2, "the third one-row strip exceeds the two-chunk ceiling");
        assert!(limited.iter().all(|c| c.points.len() == 2));
    }

    #[test]
    fn from_path_in_batch_defers_open_past_preopen_ceiling() {
        let deferred = SampleRaster::from_path_in_batch("/nonexistent/deferred.tif".into(), MAX_PREOPENED_SAMPLE_RASTERS + 1).unwrap();
        assert!(matches!(deferred, SampleRaster::Path(p) if p == "/nonexistent/deferred.tif"));
        assert!(SampleRaster::from_path_in_batch("/nonexistent/eager.tif".into(), MAX_PREOPENED_SAMPLE_RASTERS).is_err());
    }

    #[test]
    fn shared_tiff_handles_apply_the_native_block_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows, bands) = (1_024usize, 128usize, 8usize);
        let mut values = vec![0u8; cols * rows * bands];
        for band in 0..bands {
            for row in 0..rows {
                values[band * cols * rows + row * cols] = ((band + row) % 251) as u8;
            }
        }
        let cfg = RasterConfig { cols, rows, bands, data_type: DataType::U8, nodata: 255.0, ..Default::default() };
        let mut ds = RasterDataset::new(Raster::from_data_native(cfg, crate::raster::RasterData::U8(values)).unwrap(), true);
        ds.set_geo_transform([0.0, 1.0, 0.0, rows as f64, 0.0, -1.0]);
        let path = dir.path().join("shared_blocks.tif");
        let write = crate::RasterWriteOptions {
            compression: Some("NONE".into()),
            creation_options: vec![("BLOCKYSIZE".into(), "64".into()), ("INTERLEAVE".into(), "PIXEL".into())],
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &write).unwrap();

        let mut points = Layer::new("pts");
        for (i, row) in [0usize, 64].into_iter().enumerate() {
            points.features.push(Feature {
                fid: (i + 1) as u64,
                geometry: Some(Geometry::point(0.5, rows as f64 - row as f64 - 0.5)),
                attributes: vec![],
            });
        }
        let expected = sample(&points, &[SampleInput { field_name: "v".into(), raster: &ds, band: 1 }]).unwrap();

        // One pixel-interleaved row is exactly the 8 KiB limit; a 64-row strip exceeds it. The
        // adjacent strip cells must stay unmerged so each point's window reads one row. A shared
        // handle delegates the native-block limit to the TIFF reader it wraps instead of treating
        // itself as a non-TIFF source.
        crate::config::with_options(&[(crate::cog::TIFF_MAX_CHUNK_BYTES_OPTION, "8192")], || {
            let direct = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
            let mut direct_sources =
                [SampleSource { raster: SampleRaster::Open(direct), bands: vec![SampleBand { field_name: "v".into(), band: 1 }] }];
            let direct = sample_lazy(&points, &mut direct_sources).unwrap();
            assert_eq!(
                direct.features.iter().map(|f| &f.attributes).collect::<Vec<_>>(),
                expected.features.iter().map(|f| &f.attributes).collect::<Vec<_>>()
            );

            let mut shared_holder = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
            let shared = shared_holder.shared();
            let mut shared_sources =
                [SampleSource { raster: SampleRaster::Open(shared), bands: vec![SampleBand { field_name: "v".into(), band: 1 }] }];
            let shared = sample_lazy(&points, &mut shared_sources).unwrap();
            assert_eq!(
                shared.features.iter().map(|f| &f.attributes).collect::<Vec<_>>(),
                expected.features.iter().map(|f| &f.attributes).collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn planar_chunks_count_one_plane_against_the_native_block_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows, bands) = (1_024usize, 128usize, 8usize);
        let mut values = vec![0u8; cols * rows * bands];
        for band in 0..bands {
            for row in 0..rows {
                values[band * cols * rows + row * cols] = ((band + row) % 251) as u8;
            }
        }
        let cfg = RasterConfig { cols, rows, bands, data_type: DataType::U8, nodata: 255.0, ..Default::default() };
        let ds = RasterDataset::new(Raster::from_data_native(cfg, crate::raster::RasterData::U8(values)).unwrap(), true);
        let write = |interleave: &str, name: &str| {
            let path = dir.path().join(name);
            crate::write_raster_dataset(
                &ds,
                path.to_str().unwrap(),
                &crate::RasterWriteOptions {
                    compression: Some("NONE".into()),
                    creation_options: vec![("BLOCKYSIZE".into(), "64".into()), ("INTERLEAVE".into(), interleave.into())],
                    ..Default::default()
                },
            )
            .unwrap();
            path
        };
        let planar = write("BAND", "planar.tif");
        let pixel = write("PIXEL", "pixel.tif");

        // A 64-row strip is one 64 KiB plane chunk under INTERLEAVE=BAND and one 512 KiB
        // eight-sample chunk under INTERLEAVE=PIXEL. The 100 KiB limit admits the single plane
        // chunk, so only the planar file keeps whole-block coalescing; the chunk limit applies
        // per chunk, not to the sum of a band group's planes.
        crate::config::with_options(&[(crate::cog::TIFF_MAX_CHUNK_BYTES_OPTION, "102400")], || {
            assert!(crate::open_raster_lazy(planar.to_str().unwrap()).unwrap().native_blocks_within_read_limit());
            assert!(!crate::open_raster_lazy(pixel.to_str().unwrap()).unwrap().native_blocks_within_read_limit());
        });
    }

    #[test]
    fn vrt_sources_apply_their_own_native_block_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (1_024usize, 256usize);
        let mut values = vec![0u8; cols * rows];
        for row in 0..rows {
            values[row * cols] = (row + 1) as u8;
        }
        let cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, nodata: 0.0, ..Default::default() };
        let mut ds = RasterDataset::new(Raster::from_data_native(cfg, crate::raster::RasterData::U8(values)).unwrap(), true);
        ds.set_geo_transform([0.0, 1.0, 0.0, rows as f64, 0.0, -1.0]);
        let write = |block_rows: usize, name: &str| {
            let path = dir.path().join(name);
            crate::write_raster_dataset(
                &ds,
                path.to_str().unwrap(),
                &crate::RasterWriteOptions {
                    compression: Some("NONE".into()),
                    creation_options: vec![("BLOCKYSIZE".into(), block_rows.to_string())],
                    ..Default::default()
                },
            )
            .unwrap();
            path
        };
        // One 256-row strip of 256 KiB and sixteen 16 KiB strips.
        let oversized = write(256, "oversized.tif");
        let strips = write(16, "strips.tif");
        let vrt = |tif: &std::path::Path, name: &str| {
            let path = dir.path().join(name);
            std::fs::write(
                &path,
                format!(
                    "<VRTDataset rasterXSize=\"{cols}\" rasterYSize=\"{rows}\"><GeoTransform>0, 1, 0, {rows}, 0, -1</GeoTransform>                    <VRTRasterBand dataType=\"Byte\" band=\"1\"><SimpleSource>                    <SourceFilename relativeToVRT=\"1\">{}</SourceFilename><SourceBand>1</SourceBand>                    <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/><DstRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>                    </SimpleSource></VRTRasterBand></VRTDataset>",
                    tif.file_name().unwrap().to_str().unwrap()
                ),
            )
            .unwrap();
            path
        };
        let oversized_vrt = vrt(&oversized, "oversized.vrt");
        let strips_vrt = vrt(&strips, "strips.vrt");

        let mut points = Layer::new("pts");
        for (i, row) in [0usize, 128].into_iter().enumerate() {
            points.features.push(Feature {
                fid: (i + 1) as u64,
                geometry: Some(Geometry::point(0.5, rows as f64 - row as f64 - 0.5)),
                attributes: vec![],
            });
        }

        // A VRT forwards a merged window to its sources: over the oversized strip the VRT's own
        // 128x128 block says nothing about the source's limit, so its cells do not merge and each
        // 128-row window (128 KiB) stays within the 192 KiB limit that a merged 256-row window
        // (256 KiB) would cross. Over the small strips it merges as the TIFF itself would.
        crate::config::with_options(&[(crate::cog::TIFF_MAX_CHUNK_BYTES_OPTION, "196608")], || {
            let mut over = crate::open_raster_lazy(oversized_vrt.to_str().unwrap()).unwrap();
            assert!(!over.native_blocks_within_read_limit());
            let mut within = crate::open_raster_lazy(strips_vrt.to_str().unwrap()).unwrap();
            assert!(within.native_blocks_within_read_limit());

            let mut sources =
                [SampleSource { raster: SampleRaster::Open(over), bands: vec![SampleBand { field_name: "v".into(), band: 1 }] }];
            let sampled = sample_lazy(&points, &mut sources).unwrap();
            let field = |f: &Feature| f.attributes[0].as_f64();
            assert_eq!(sampled.features.iter().map(field).collect::<Vec<_>>(), vec![Some(1.0), Some(129.0)]);
        });
    }

    #[test]
    fn shrunk_strip_cells_do_not_merge_past_the_row_read_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (1_024usize, 8usize);
        let mut values = vec![0u8; cols * rows];
        for row in 0..rows {
            values[row * cols] = (row + 1) as u8;
        }
        let cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, nodata: 0.0, ..Default::default() };
        let mut ds = RasterDataset::new(Raster::from_data_native(cfg, crate::raster::RasterData::U8(values)).unwrap(), true);
        ds.set_geo_transform([0.0, 1.0, 0.0, rows as f64, 0.0, -1.0]);

        let mut points = Layer::new("pts");
        let point_rows = vec![0usize, 7];
        for (i, row) in point_rows.iter().enumerate() {
            points.features.push(Feature {
                fid: (i + 1) as u64,
                geometry: Some(Geometry::point(0.5, rows as f64 - *row as f64 - 0.5)),
                attributes: vec![],
            });
        }

        // Each 8-row, 8 KiB strip exceeds a 4 KiB chunk limit while remaining within the
        // compressed row reader's 4x decode bound. Under a 64 KiB memory budget the sampler's
        // cells shrink to four rows. The two points are in adjacent cells, at rows 0 and 7;
        // merging them would need eight full-width rows (8 KiB) and fail, while keeping the
        // main-branch cell windows reads one 1 KiB row at a time.
        crate::config::with_options(&[(crate::cog::TIFF_MAX_CHUNK_BYTES_OPTION, "4096")], || {
            crate::dataset::fallible::with_usable_memory(Some(64 << 10), || {
                for compression in ["NONE", "DEFLATE"] {
                    let path = dir.path().join(format!("one_strip_{compression}.tif"));
                    let write = crate::RasterWriteOptions {
                        compression: Some(compression.into()),
                        creation_options: vec![("BLOCKYSIZE".into(), rows.to_string())],
                        ..Default::default()
                    };
                    crate::write_raster_dataset(&ds, path.to_str().unwrap(), &write).unwrap();
                    let mut sources = [SampleSource {
                        raster: SampleRaster::Path(path.to_str().unwrap().to_string()),
                        bands: vec![SampleBand { field_name: "v".into(), band: 1 }],
                    }];
                    let got = sample_lazy(&points, &mut sources).unwrap();
                    for (feature, row) in got.features.iter().zip(&point_rows) {
                        assert_eq!(feature.attributes, vec![FieldValue::Float((row + 1) as f64)], "{compression}");
                    }
                }
            });
        });
    }

    #[test]
    fn wide_striped_raster_samples_lazily_under_memory_limit_and_skips_out_of_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (4_096, 1_024);
        let mut values = vec![-999.0; cols * rows];
        values[10 * cols + 25] = 12.5;
        values[900 * cols + 3_900] = 87.25;
        let cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::F64, nodata: -999.0, ..Default::default() };
        let mut ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), true);
        ds.set_geo_transform([0.0, 1.0, 0.0, rows as f64, 0.0, -1.0]);

        let mut points = Layer::new("pts");
        for (i, (x, y)) in
            [(25.5, rows as f64 - 10.5), (3_900.5, rows as f64 - 900.5), (10.5, rows as f64 - 10.5), (-5.0, -5.0)].into_iter().enumerate()
        {
            points.features.push(Feature { fid: (i + 1) as u64, geometry: Some(Geometry::point(x, y)), attributes: vec![] });
        }
        let expected = sample(&points, &[SampleInput { field_name: "r_b1".into(), raster: &ds, band: 1 }]).unwrap();

        let tiled_path = dir.path().join("wide_tiled.tif");
        let tiled_opts = crate::RasterWriteOptions {
            creation_options: [("TILED", "YES"), ("BLOCKXSIZE", "256"), ("BLOCKYSIZE", "1024"), ("COMPRESS", "DEFLATE")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, tiled_path.to_str().unwrap(), &tiled_opts).unwrap();

        let single_chunk_path = dir.path().join("wide_single_chunk.tif");
        let single_chunk_opts = crate::RasterWriteOptions {
            creation_options: [("BLOCKYSIZE", "1024"), ("COMPRESS", "DEFLATE")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, single_chunk_path.to_str().unwrap(), &single_chunk_opts).unwrap();
        drop(ds);

        let tiled_str = tiled_path.to_str().unwrap();
        let single_chunk_str = single_chunk_path.to_str().unwrap();
        // Whole raster is 32 MiB (> 24 MiB usable memory limit); each 256 x 1,024 tile is 2 MiB.
        crate::dataset::fallible::with_usable_memory(Some(24 << 20), || {
            assert!(matches!(crate::open_raster(tiled_str), Err(Error::ResourceLimit(_))));

            let mut sources = [SampleSource {
                raster: SampleRaster::Path(tiled_str.to_string()),
                bands: vec![SampleBand { field_name: "r_b1".into(), band: 1 }],
            }];
            let got = sample_lazy(&points, &mut sources).unwrap();
            for (a, b) in got.features.iter().zip(&expected.features) {
                assert_eq!(a.attributes, b.attributes);
            }

            // Prove decoding even 1x1 pixel of the single-chunk 32 MiB strip exceeds 24 MiB,
            // while an out-of-bounds point layer performs zero chunk reads and returns Null.
            let mut single_lazy = crate::open_raster_lazy(single_chunk_str).unwrap();
            assert!(matches!(single_lazy.read_window(Window::new(0, 0, 1, 1), &WindowOptions::default()), Err(Error::ResourceLimit(_))));
            let mut outside = Layer::new("out");
            outside.features.push(Feature { fid: 1, geometry: Some(Geometry::point(-10.0, -10.0)), attributes: vec![] });
            let mut out_sources =
                [SampleSource { raster: SampleRaster::Open(single_lazy), bands: vec![SampleBand { field_name: "r_b1".into(), band: 1 }] }];
            let out_sampled = sample_lazy(&outside, &mut out_sources).unwrap();
            assert_eq!(out_sampled.features[0].attributes, vec![FieldValue::Null]);
        });
    }
}
