// SPDX-FileCopyrightText: Copyright (c) 2008, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2009-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2015, Sean Gillies <sean@mapbox.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.12.2:
//     alg/rasterfill.cpp

//! Fill raster holes with GDAL's four-quadrant interpolation and optional 3×3 smoothing.
//!
//! Adapted from GDAL 3.12.2's `alg/rasterfill.cpp` (MIT; see NOTICE). Searches and
//! smoothing use Float32 samples as GDAL does. Original valid samples are copied exactly.

use crate::raster::RasterData;
use crate::{Error, RasterDataset, Result};

/// How values surrounding a hole are combined.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Interpolation {
    /// Inverse-distance weighting of the closest sample in each quadrant.
    #[default]
    InverseDistance,
    /// The nearest quadrant sample, with GDAL's tie-breaking order.
    Nearest,
}

impl Interpolation {
    /// Parses `inv_dist` or `nearest`, case-insensitively.
    pub fn parse(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().as_str() {
            "inv_dist" => Ok(Self::InverseDistance),
            "nearest" => Ok(Self::Nearest),
            _ => Err(Error::InvalidArgument(format!("unknown fill interpolation '{name}' (inv_dist, nearest)"))),
        }
    }
}

/// Options for [`fill_nodata`].
#[derive(Debug, Clone)]
pub struct FillNodataOptions<'a> {
    /// The band to fill, from 1. The output contains only this band.
    pub band: usize,
    /// Validity mask, row by row: zero marks holes; nonzero marks donors.
    /// Overrides nodata. Without it, [`fill_nodata`] and [`fill_nodata_in_place`] use the selected
    /// band's nodata, while [`fill_nodata_lazy`] uses the source's per-dataset validity mask when
    /// present and otherwise falls back to the band's nodata. A caller with a lazy raster can also
    /// pass its [`crate::LazyRaster::read_mask`] result explicitly.
    pub mask: Option<&'a [u8]>,
    /// Maximum search distance in pixels (100 by default); 0 searches the whole image.
    pub max_distance: f64,
    /// Interpolation method.
    pub interpolation: Interpolation,
    /// Number of 3×3 mean-filter passes on filled pixels. First/last rows are
    /// unchanged, matching GDAL. Original valid pixels are never smoothed.
    pub smoothing_iterations: usize,
}

impl Default for FillNodataOptions<'_> {
    fn default() -> Self {
        Self { band: 1, mask: None, max_distance: 100.0, interpolation: Interpolation::default(), smoothing_iterations: 0 }
    }
}

/// Converts band 1 of a validity-mask raster to bytes, as GDAL reads a mask.
/// Rejects a different size. The georeferencing is deliberately ignored.
pub fn raster_mask(mask: &RasterDataset, width: usize, height: usize) -> Result<Vec<u8>> {
    if mask.complex || mask.raster.bands == 0 || (mask.raster.cols, mask.raster.rows) != (width, height) {
        return Err(Error::InvalidArgument("the mask must be a real raster of the input's size".into()));
    }
    Ok(super::proximity::read_ints(mask, 1, crate::raster::DataType::U8).into_iter().map(|v| v as u8).collect())
}

/// Converts band 1 of a lazy validity-mask raster to bytes without reading extra bands.
/// Rejects a different size. The georeferencing is deliberately ignored.
///
/// # Errors
///
/// Returns [`Error::InvalidArgument`] if the mask is complex, has zero bands, or differs in
/// dimensions from `width` × `height`, or propagates read errors from `mask`.
pub fn raster_mask_lazy(mask: &mut crate::LazyRaster, width: usize, height: usize) -> Result<Vec<u8>> {
    if mask.is_complex() || mask.band_count() == 0 || (mask.width(), mask.height()) != (width, height) {
        return Err(Error::InvalidArgument("the mask must be a real raster of the input's size".into()));
    }
    let ds = mask.read_window(crate::Window::full(width, height), &crate::WindowOptions { bands: vec![1], overview: None })?;
    raster_mask(&ds, width, height)
}

/// Which pixels of a band (from 1) are valid: those that are not zero in `mask`, or else not nodata.
pub(super) fn valid_pixels(ds: &RasterDataset, band: usize, mask: Option<&[u8]>) -> Vec<bool> {
    let r = &ds.raster;
    let n = r.cols * r.rows;
    let start = (band - 1) * n;
    match mask {
        Some(m) => m.iter().map(|v| *v != 0).collect(),
        None => match ds.band_nodata(band) {
            Some(nd) if super::is_integer(r.data_type) => {
                let (lo, hi) = super::type_range(r.data_type);
                if !nd.is_finite() || nd.fract() != 0.0 || nd < lo || nd > hi {
                    vec![true; n]
                } else {
                    // Compare 64-bit samples in their own type: f64 would merge
                    // adjacent integers above 2^53 and incorrectly fill donors.
                    fn mask<T: crate::pixel::Pixel + Sync>(v: &[T], nd: f64) -> Vec<bool> {
                        let nd = T::from_f64(nd);
                        let mut out = vec![false; v.len()];
                        let len = crate::par::chunk_len(out.len(), 1 << 16);
                        crate::par::chunks_mut(&mut out, len, |i, chunk| {
                            let src = &v[i * len..i * len + chunk.len()];
                            for (dst, val) in chunk.iter_mut().zip(src) {
                                *dst = *val != nd;
                            }
                        });
                        out
                    }
                    crate::pixel::with_data!(&r.data, v => mask(&v[start..start + n], nd))
                }
            }
            Some(nd) => super::sieve::nodata_mask_view(super::BandView::of(r, band - 1), nd, r.data_type),
            None => vec![true; n],
        },
    }
}

/// A raster of one band, with the georeferencing of `ds` and the nodata, description, unit, scale,
/// offset and metadata items of a band (from 1), but its statistics. With `classes`, for values of
/// the band's own type, also its color interpretation, color table, categories and attribute table.
pub(super) fn single_band(ds: &RasterDataset, band: usize, data: RasterData, classes: bool) -> Result<RasterDataset> {
    let mut out = super::derived(ds, data, 1)?;
    let mut profile = ds.profile().derive_for_band_subset(&[band]);
    profile.strip_band_statistics();
    let nodata = ds.band_nodata(band);
    profile.has_nodata = nodata.is_some();
    profile.nodata = nodata.unwrap_or(ds.raster.nodata);
    profile.band_nodata.clear();
    profile.integer_nodata = ds.band_integer_nodata(band);
    profile.band_integer_nodata.clear();
    if !classes {
        profile.color_table.clear();
    }
    if let Some(m) = ds.band_metadata.get(band - 1) {
        let mut kept = crate::BandMetadata {
            description: m.description.clone(),
            scale: m.scale,
            offset: m.offset,
            unit: m.unit.clone(),
            items: m.items.iter().filter(|(key, _)| !key.starts_with("STATISTICS_")).cloned().collect(),
            ..Default::default()
        };
        if classes {
            kept.color_interp.clone_from(&m.color_interp);
            kept.categories.clone_from(&m.categories);
            kept.rat.clone_from(&m.rat);
        }
        profile.band_metadata = vec![kept];
    } else {
        profile.band_metadata.clear();
    }
    profile.apply_same_grid_to(&mut out);
    Ok(out.unreferenced_as(ds))
}

fn check_options(complex: bool, cols: usize, rows: usize, bands: usize, o: &FillNodataOptions<'_>) -> Result<()> {
    if complex {
        return Err(Error::Unsupported("fill nodata requires real-valued bands".into()));
    }
    if o.band == 0 || o.band > bands || cols == 0 || rows == 0 {
        return Err(Error::InvalidArgument("fill nodata needs a nonempty raster and an existing band (from 1)".into()));
    }
    if !o.max_distance.is_finite() || o.max_distance < 0.0 {
        return Err(Error::InvalidArgument("maximum search distance must be finite and nonnegative".into()));
    }
    if o.mask.is_some_and(|m| cols.checked_mul(rows) != Some(m.len())) {
        return Err(Error::InvalidArgument("the mask's size differs from the raster's".into()));
    }
    if rows > u32::MAX as usize {
        return Err(Error::Unsupported("fill nodata supports up to 4294967295 rows".into()));
    }
    Ok(())
}

/// Fills holes in one band using GDAL's four-quadrant search. Returns a single-band
/// raster with the source's type, nodata and georeferencing, and what describes the band
/// (description, unit, scale, offset, color table...), as `gdal raster fill-nodata` gives
/// (GDAL 3.13.4, which drops the unit) but without its statistics. Pixels without donors
/// within the search fringe are unchanged. As in GDAL, nearest interpolation
/// writes zero when a quadrant candidate lies just beyond the distance limit
/// (but less than one pixel beyond it). Complex bands are rejected.
///
/// ```no_run
/// use terrio::ops::fill_nodata::{fill_nodata, FillNodataOptions};
/// let src = terrio::open_raster("dem.tif")?;
/// let filled = fill_nodata(&src, &FillNodataOptions::default())?;
/// terrio::write_raster_dataset(&filled, "filled.tif", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn fill_nodata(ds: &RasterDataset, o: &FillNodataOptions<'_>) -> Result<RasterDataset> {
    fill_nodata_in_bands(ds, o, None)
}

/// Fills holes in one band of `ds` in place using GDAL's four-quadrant search, leaving all other
/// bands untouched and clearing stale `STATISTICS_*` items from the modified band.
///
/// # Errors
///
/// Returns an error if `ds` is complex, `o.band` is out of range, dimensions are empty or exceed
/// `u32::MAX` rows, `o.max_distance` is negative or non-finite, or `o.mask` length differs from
/// `cols * rows`.
///
/// # Examples
///
/// ```no_run
/// use terrio::ops::fill_nodata::{fill_nodata_in_place, FillNodataOptions};
/// let mut ds = terrio::open_raster("dem.tif")?;
/// fill_nodata_in_place(&mut ds, &FillNodataOptions::default())?;
/// terrio::write_raster_dataset(&ds, "filled.tif", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn fill_nodata_in_place(ds: &mut RasterDataset, o: &FillNodataOptions<'_>) -> Result<()> {
    fill_nodata_in_place_bands(ds, o, None)
}

/// Reads only `o.band` (plus `src`'s per-dataset validity mask when `o.mask` is `None`) and
/// fills its holes in place, returning the single-band result.
///
/// Uses `o.mask` when provided, otherwise `src`'s per-dataset validity mask if present, otherwise
/// `o.band`'s nodata value.
///
/// # Errors
///
/// Propagates validation errors from [`fill_nodata_in_place`] as well as I/O errors from reading
/// `src` or its validity mask.
pub fn fill_nodata_lazy(src: &mut crate::LazyRaster, o: &FillNodataOptions<'_>) -> Result<RasterDataset> {
    let (w, h) = (src.width(), src.height());
    check_options(src.is_complex(), w, h, src.band_count(), o)?;
    let window = crate::Window::full(w, h);
    let src_mask = if o.mask.is_none() { src.read_mask(window, None)? } else { None };
    let mask = o.mask.or(src_mask.as_deref());
    let header = src.whole_read_header();
    let data = src.read_window_samples(window, &crate::WindowOptions { bands: vec![o.band], overview: None })?;
    let mut out = single_band(&header, o.band, data, true)?;
    fill_nodata_in_place(&mut out, &FillNodataOptions { band: 1, mask, ..*o })?;
    Ok(out)
}

/// [`fill_nodata`], searching bands of `rows` rows in parallel (by default about 16 bands per
/// thread, at most one per 8 rows, or one band when the raster has fewer than 8 rows).
fn fill_nodata_in_bands(ds: &RasterDataset, o: &FillNodataOptions<'_>, rows: Option<usize>) -> Result<RasterDataset> {
    let r = &ds.raster;
    check_options(ds.complex, r.cols, r.rows, r.bands, o)?;
    let n = r.cols * r.rows;
    let start = (o.band - 1) * n;
    // Copy only the selected band, rather than cloning every input band and
    // immediately discarding the others (important for large multispectral inputs).
    let mut out = single_band(ds, o.band, crate::pixel::map_data!(&r.data, v => v[start..start + n].to_vec()), true)?;
    fill_nodata_in_place_bands(&mut out, &FillNodataOptions { band: 1, ..*o }, rows)?;
    Ok(out)
}

/// [`fill_nodata_in_place`], searching bands of `rows` rows in parallel.
fn fill_nodata_in_place_bands(ds: &mut RasterDataset, o: &FillNodataOptions<'_>, rows: Option<usize>) -> Result<()> {
    let (w, h) = (ds.raster.cols, ds.raster.rows);
    check_options(ds.complex, w, h, ds.raster.bands, o)?;
    let original = valid_pixels(ds, o.band, o.mask);
    if original.iter().all(|v| *v) || original.iter().all(|v| !*v) {
        return Ok(());
    }
    let n = w * h;
    let start = (o.band - 1) * n;
    let dt = ds.raster.data_type;
    let band_nodata = ds.band_nodata(o.band);
    let view = super::BandView::of(&ds.raster, o.band - 1);
    // The band as Float32, as GDAL smooths it. When smoothing is disabled, `values` is only
    // read at `filled[p]` slots written by `Search::fill_rows`, so pre-populating donor values
    // and keeping `valid` can be skipped.
    let mut values = vec![0.0f32; n];
    if o.smoothing_iterations > 0 {
        let sample_chunk = crate::par::chunk_len(n, 1 << 16);
        crate::par::chunks_mut(&mut values, sample_chunk, |i, dst| {
            let base = i * sample_chunk;
            for (k, slot) in dst.iter_mut().enumerate() {
                *slot = view.get(base + k) as f32;
            }
        });
    }
    let mut valid = (o.smoothing_iterations > 0).then(|| original.clone());
    let max = if o.max_distance == 0.0 { w.max(h) as f64 + 1.0 } else { o.max_distance };
    // A donor beyond the image diagonal can never improve a result. Bounding the
    // scan also avoids converting an unbounded user distance to an integer.
    let limit = max.floor().min(w.max(h) as f64 + 1.0) as usize;
    let mut filled = vec![false; n];
    // Each row's search reads the donors above it (`top`) and, in each column, the nearest original
    // donor below it, which a scan from the last row builds up. Bands of rows are searched in
    // parallel. Each starts from the nearest original donors below it, recorded by one scan from the
    // last row beforehand, so each pixel sees exactly the donors that a single scan would give it.
    // A record holds one `u32` row per column: at most one band per 8 rows (one band when `h < 8`)
    // keeps the records under an eighth of `top` for multi-band rasters.
    let rows = rows
        .unwrap_or_else(|| {
            let threads = crate::par::threads();
            h.div_ceil((threads * 16).min(h / 8).max(1))
        })
        .clamp(1, h);
    // Nearest original donor at or above each pixel, within `max` rows (`NONE` for none): a row
    // per column, from a scan of each band of rows starting from the nearest donors above it.
    // Values always come from original donors: interpolated pixels must not propagate into the
    // second scan.
    let mut last = vec![NONE; w];
    let mut above = Vec::with_capacity(h.div_ceil(rows));
    for y in 0..h {
        if y % rows == 0 {
            above.push(last.clone());
        }
        for x in 0..w {
            if original[y * w + x] {
                last[x] = y as u32;
            }
        }
    }
    let mut top = vec![NONE; n];
    crate::par::for_each_owned_coarse(top.chunks_mut(rows * w).zip(above).collect(), |i, (top, mut last)| {
        for (k, top) in top.chunks_mut(w).enumerate() {
            let y = i * rows + k;
            for (x, top) in top.iter_mut().enumerate() {
                if original[y * w + x] {
                    last[x] = y as u32;
                }
                if last[x] != NONE && (y - last[x] as usize) as f64 <= max {
                    *top = last[x];
                }
            }
        }
    });
    let mut starts = Vec::with_capacity(h.div_ceil(rows));
    let mut last = vec![NONE; w];
    for y in (0..h).rev() {
        if (y + 1) % rows == 0 || y + 1 == h {
            starts.push(last.clone());
        }
        for x in 0..w {
            if original[y * w + x] {
                last[x] = y as u32;
            }
        }
    }
    drop(last);
    starts.reverse();
    let bands: Vec<_> = match valid.as_deref_mut() {
        Some(valid_slice) => values
            .chunks_mut(rows * w)
            .zip(valid_slice.chunks_mut(rows * w))
            .zip(filled.chunks_mut(rows * w))
            .zip(starts)
            .map(|(((v, a), f), below)| (v, Some(a), f, below))
            .collect(),
        None => {
            values.chunks_mut(rows * w).zip(filled.chunks_mut(rows * w)).zip(starts).map(|((v, f), below)| (v, None, f, below)).collect()
        }
    };
    let search =
        Search { w, max, limit, interpolation: o.interpolation, data_type: dt, band: view, original: &original, top: &top, height: h };
    crate::par::for_each_owned_coarse(bands, |i, (values, valid, filled, below)| {
        search.fill_rows(i * rows, below, values, valid, filled);
    });
    // Free search index buffers before optional smoothing clones `values`.
    drop(top);
    drop(original);
    if !filled.iter().any(|f| *f) {
        return Ok(());
    }
    if let Some(m) = ds.band_metadata.get_mut(o.band - 1) {
        m.items.retain(|(key, _)| !key.starts_with("STATISTICS_"));
    }
    // An implicit nodata mask is recomputed from the interpolated band by GDAL.
    // An explicit mask instead keeps the donor flags set by the search (notably
    // for zero values in nearest interpolation's search fringe).
    if let Some(mut valid) = valid {
        if o.mask.is_none() {
            match band_nodata {
                Some(nd) => {
                    let chunk = crate::par::chunk_len(n, 1 << 16);
                    crate::par::chunks_mut(&mut valid, chunk, |i, dst| {
                        let base = i * chunk;
                        for (k, slot) in dst.iter_mut().enumerate() {
                            *slot = super::gdal_nodata_valid(values[base + k] as f64, nd, dt);
                        }
                    });
                }
                None => valid.fill(true),
            }
        }
        for _ in 0..o.smoothing_iterations {
            let mut next = values.clone();
            crate::par::chunks_mut_coarse(&mut next, rows * w, |i, next| {
                for (k, next) in next.chunks_mut(w).enumerate() {
                    let y = i * rows + k;
                    if y == 0 || y + 1 >= h {
                        continue;
                    }
                    for (x, next) in next.iter_mut().enumerate() {
                        let p = y * w + x;
                        if !filled[p] {
                            continue;
                        }
                        let (mut sum, mut count) = (0f32, 0f32);
                        for cy in y - 1..=y + 1 {
                            for cx in x.saturating_sub(1)..=x.saturating_add(1).min(w - 1) {
                                if valid[cy * w + cx] {
                                    sum += values[cy * w + cx];
                                    count += 1.0;
                                }
                            }
                        }
                        if count > 0.0 {
                            *next = sum / count;
                        }
                    }
                }
            });
            values = next;
        }
    }
    // The filled pixels, in the band's type (`convert_value` rounds and saturates integers).
    fn write<T: crate::pixel::Pixel + Send>(out: &mut [T], values: &[f32], filled: &[bool], dt: crate::raster::DataType) {
        let len = crate::par::chunk_len(out.len(), 1 << 16);
        crate::par::chunks_mut(out, len, |i, out| {
            for (k, out) in out.iter_mut().enumerate() {
                let p = i * len + k;
                if filled[p] {
                    *out = T::from_f64(super::convert_value(values[p] as f64, dt));
                }
            }
        });
    }
    crate::pixel::with_data!(&mut ds.raster.data, v => write(&mut v[start..start + n], &values, &filled, dt));
    Ok(())
}

/// Sentinel row index meaning no donor has been found in a column yet.
const NONE: u32 = u32::MAX;

/// The search of [`fill_nodata`] over a band of rows.
struct Search<'a> {
    w: usize,
    max: f64,
    limit: usize,
    interpolation: Interpolation,
    data_type: crate::raster::DataType,
    /// The band's original donor values.
    band: super::BandView<'a>,
    original: &'a [bool],
    top: &'a [u32],
    /// The raster's height.
    height: usize,
}

impl Search<'_> {
    /// Fills the rows from `y0` of `values`, `valid` and `filled` (whole rows), from the last up.
    /// `below` holds, for each column, the row of the nearest original donor below the band.
    fn fill_rows(&self, y0: usize, mut below: Vec<u32>, values: &mut [f32], mut valid: Option<&mut [bool]>, filled: &mut [bool]) {
        let Self { w, max, limit, interpolation, data_type, band, original, top, height } = *self;
        let (off, end) = (y0 * w, y0 + values.len() / w);
        for y in (y0..end).rev() {
            for x in 0..w {
                let p = y * w + x;
                if original[p] {
                    continue;
                }
                let mut distances = [max + 1.0; 4];
                let mut samples = [0f32; 4];
                let mut search = limit;
                let mut step = 0;
                while step <= search {
                    let left = x.saturating_sub(step);
                    let right = x.saturating_add(step).min(w - 1);
                    for (q, cx, cy) in
                        [(0, left, top[y * w + left]), (1, left, below[left]), (2, right, top[y * w + right]), (3, right, below[right])]
                    {
                        if cy == NONE || (step == 0 && q >= 2) {
                            continue;
                        }
                        let cy = cy as usize;
                        let dx = cx as f64 - x as f64;
                        let dy = cy as f64 - y as f64;
                        let sq = dx * dx + dy * dy;
                        if sq < distances[q] * distances[q] {
                            distances[q] = sq.sqrt();
                            samples[q] = band.get(cy * w + cx) as f32;
                        }
                    }
                    if step != 0 && step & 3 == 0 {
                        search = distances.iter().copied().fold(0.0, f64::max).floor().min(w.max(height) as f64 + 1.0) as usize;
                    }
                    step += 1;
                }
                let mut accepted = true;
                let result = match interpolation {
                    Interpolation::Nearest => {
                        let mut best = max + 1.0;
                        let mut value = None;
                        for q in 0..4 {
                            if distances[q] < best {
                                best = distances[q];
                                value = Some(samples[q]);
                            }
                        }
                        // GDAL marks a candidate in the one-pixel search fringe as
                        // filled, writes zero, but excludes it from smoothing donors.
                        value.map(|v| {
                            if best <= max {
                                v
                            } else {
                                accepted = false;
                                0.0
                            }
                        })
                    }
                    Interpolation::InverseDistance => {
                        let (mut weights, mut sum) = (0.0, 0.0);
                        for q in 0..4 {
                            if distances[q] <= max {
                                let weight = 1.0 / distances[q];
                                weights += weight;
                                sum += samples[q] as f64 * weight;
                            }
                        }
                        (weights > 0.0).then_some((sum / weights) as f32)
                    }
                };
                if let Some(value) = result {
                    // GDAL stores the interpolation into the destination type before smoothing.
                    values[p - off] = super::convert_value(value as f64, data_type) as f32;
                    if let Some(valid) = valid.as_deref_mut() {
                        valid[p - off] = accepted;
                    }
                    filled[p - off] = true;
                }
            }
            // Only rows strictly below y belong to the lower quadrants.
            for x in 0..w {
                if original[y * w + x] {
                    below[x] = y as u32;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{Grid, build_raster, convert_value};
    use crate::raster::DataType;

    fn source(values: Vec<f64>, w: usize, h: usize, nodata: Option<f64>) -> RasterDataset {
        build_raster(
            Grid { width: w, height: h, geo_transform: [0.0, 1.0, 0.0, h as f64, 0.0, -1.0] },
            vec![values],
            DataType::F32,
            nodata,
            &Default::default(),
            convert_value,
        )
        .unwrap()
    }

    #[test]
    fn gdal_quadrants_and_ties() {
        let ds = source(vec![0., 1., 2., 3., -9999., 5., 6., 7., 8.], 3, 3, Some(-9999.));
        let options = FillNodataOptions { max_distance: 1.0, ..Default::default() };
        let filled = fill_nodata(&ds, &options).unwrap();
        assert_eq!(super::super::band_f64(&filled.raster, 0), vec![0., 1., 2., 3., (13.0f32 / 3.0) as f64, 5., 6., 7., 8.]);
        let nearest = fill_nodata(&ds, &FillNodataOptions { interpolation: Interpolation::Nearest, ..options }).unwrap();
        assert_eq!(nearest.raster.get(0, 1, 1), 1.0);
        assert_eq!(ds.raster.get(0, 1, 1), -9999.0);
    }

    #[test]
    fn masks_distance_nan_and_edges() {
        let ds = source(vec![9., 0., 0., 0., 0., 0.], 6, 1, None);
        let mask = [1, 0, 0, 0, 0, 0];
        let filled = fill_nodata(&ds, &FillNodataOptions { mask: Some(&mask), max_distance: 2.0, ..Default::default() }).unwrap();
        assert_eq!(super::super::band_f64(&filled.raster, 0), vec![9., 9., 9., 0., 0., 0.]);
        let filled = fill_nodata(&ds, &FillNodataOptions { mask: Some(&mask), max_distance: 0.0, ..Default::default() }).unwrap();
        assert_eq!(super::super::band_f64(&filled.raster, 0), vec![9.; 6]);
        let ds = source(vec![f64::NAN, 7., f64::NAN], 1, 3, Some(f64::NAN));
        let filled = fill_nodata(&ds, &Default::default()).unwrap();
        assert_eq!(super::super::band_f64(&filled.raster, 0), vec![7.; 3]);
        let empty = fill_nodata(&ds, &FillNodataOptions { mask: Some(&[0, 0, 0]), smoothing_iterations: 2, ..Default::default() }).unwrap();
        assert!(empty.raster.get(0, 0, 0).is_nan());
        assert_eq!(empty.raster.get(0, 1, 0), 7.0);
    }

    #[test]
    fn preserves_typed_donors_and_rotated_grid() {
        let mut ds = source(vec![1., 0., 3.], 3, 1, Some(0.));
        ds.raster.data = RasterData::U64(vec![9_007_199_254_740_993, 0, 9_007_199_254_740_995]);
        ds.raster.data_type = DataType::U64;
        ds.affine = Some([3., 2., 1., 4., 1., -2.]);
        let filled = fill_nodata(&ds, &FillNodataOptions { smoothing_iterations: 3, ..Default::default() }).unwrap();
        assert_eq!(filled.affine, ds.affine);
        let RasterData::U64(v) = &filled.raster.data else {
            panic!("dtype changed");
        };
        assert_eq!(v[0], 9_007_199_254_740_993);
        assert_eq!(v[2], 9_007_199_254_740_995);
        ds.raster.nodata = 9_007_199_254_740_992.0;
        let unchanged = fill_nodata(&ds, &FillNodataOptions::default()).unwrap();
        let RasterData::U64(v) = &unchanged.raster.data else {
            panic!("dtype changed");
        };
        assert_eq!(v, &[9_007_199_254_740_993, 0, 9_007_199_254_740_995]);
    }

    #[test]
    fn keeps_what_describes_the_band() {
        let config = crate::RasterConfig { cols: 3, rows: 1, bands: 2, data_type: crate::DataType::U8, nodata: 0.0, ..Default::default() };
        let mut ds = RasterDataset::new(crate::Raster::from_data(config, vec![7.0, 7.0, 7.0, 1.0, 0.0, 1.0]).unwrap(), true);
        let table = vec![[0, 0, 0, 255], [9, 8, 7, 255]];
        let described = crate::BandMetadata {
            description: Some("t2m".into()),
            scale: Some(0.1),
            offset: Some(5.0),
            unit: Some("K".into()),
            color_interp: Some("Palette".into()),
            categories: vec!["sea".into(), "land".into()],
            items: vec![("SENSOR".into(), "a".into())],
            ..Default::default()
        };
        let mut source = described.clone();
        source.color_table.clone_from(&table);
        source.items.push(("STATISTICS_MEAN".into(), "4.7".into()));
        ds.band_metadata = vec![Default::default(), source];
        ds.raster.metadata = [("BAND_1#time", "10"), ("BAND_2#time", "20")].map(|(k, v)| (k.into(), v.into())).to_vec();
        ds.gcps = vec![crate::Gcp { pixel: 1.0, line: 2.0, x: 3.0, y: 4.0, ..Default::default() }];
        let filled = fill_nodata(&ds, &FillNodataOptions { band: 2, ..Default::default() }).unwrap();
        assert_eq!((filled.raster.data_type, filled.raster.data.to_f64_vec()), (crate::DataType::U8, vec![1.0; 3]));
        assert_eq!((filled.band_metadata, filled.color_table, filled.gcps), (vec![described], table, ds.gcps));
        assert_eq!(filled.raster.metadata, [("BAND_1#time".to_string(), "20".to_string())]);
    }

    /// Sequential single-scan reference (the pre-band algorithm) used to pin outputs independently
    /// of `above`/`starts` band splitting, `u32` donor tables, and parallel chunk helpers.
    fn single_scan_reference(ds: &RasterDataset, o: &FillNodataOptions<'_>) -> Vec<u64> {
        let r = &ds.raster;
        let (w, h) = (r.cols, r.rows);
        let n = w * h;
        let raw = super::super::band_f64(r, o.band - 1);
        let band_nodata = ds.band_nodata(o.band);
        let mut valid: Vec<bool> = match o.mask {
            Some(m) => m.iter().map(|v| *v != 0).collect(),
            None => match band_nodata {
                Some(nd) => super::super::sieve::nodata_mask(&raw, nd, r.data_type),
                None => vec![true; n],
            },
        };
        if valid.iter().all(|v| *v) || valid.iter().all(|v| !*v) {
            return raw.iter().map(|v| v.to_bits()).collect();
        }
        let original = valid.clone();
        let mut values: Vec<f32> = raw.iter().map(|v| *v as f32).collect();
        let max = if o.max_distance == 0.0 { w.max(h) as f64 + 1.0 } else { o.max_distance };
        let limit = max.floor().min(w.max(h) as f64 + 1.0) as usize;
        let mut top = vec![usize::MAX; n];
        let mut last = vec![usize::MAX; w];
        for y in 0..h {
            for x in 0..w {
                if original[y * w + x] {
                    last[x] = y;
                }
                if last[x] != usize::MAX && (y - last[x]) as f64 <= max {
                    top[y * w + x] = last[x];
                }
            }
        }
        last.fill(usize::MAX);
        let mut filled = vec![false; n];
        for y in (0..h).rev() {
            for x in 0..w {
                let p = y * w + x;
                if original[p] {
                    continue;
                }
                let mut distances = [max + 1.0; 4];
                let mut samples = [0f32; 4];
                let mut search = limit;
                let mut step = 0;
                while step <= search {
                    let left = x.saturating_sub(step);
                    let right = x.saturating_add(step).min(w - 1);
                    for (q, cx, cy) in
                        [(0, left, top[y * w + left]), (1, left, last[left]), (2, right, top[y * w + right]), (3, right, last[right])]
                    {
                        if cy == usize::MAX || (step == 0 && q >= 2) {
                            continue;
                        }
                        let dx = cx as f64 - x as f64;
                        let dy = cy as f64 - y as f64;
                        let sq = dx * dx + dy * dy;
                        if sq < distances[q] * distances[q] {
                            distances[q] = sq.sqrt();
                            samples[q] = raw[cy * w + cx] as f32;
                        }
                    }
                    if step != 0 && step & 3 == 0 {
                        search = distances.iter().copied().fold(0.0, f64::max).floor().min(w.max(h) as f64 + 1.0) as usize;
                    }
                    step += 1;
                }
                let mut accepted = true;
                let result = match o.interpolation {
                    Interpolation::Nearest => {
                        let mut best = max + 1.0;
                        let mut value = None;
                        for q in 0..4 {
                            if distances[q] < best {
                                best = distances[q];
                                value = Some(samples[q]);
                            }
                        }
                        value.map(|v| {
                            if best <= max {
                                v
                            } else {
                                accepted = false;
                                0.0
                            }
                        })
                    }
                    Interpolation::InverseDistance => {
                        let (mut weights, mut sum) = (0.0, 0.0);
                        for q in 0..4 {
                            if distances[q] <= max {
                                let weight = 1.0 / distances[q];
                                weights += weight;
                                sum += samples[q] as f64 * weight;
                            }
                        }
                        (weights > 0.0).then_some((sum / weights) as f32)
                    }
                };
                if let Some(value) = result {
                    values[p] = convert_value(value as f64, r.data_type) as f32;
                    valid[p] = accepted;
                    filled[p] = true;
                }
            }
            for x in 0..w {
                if original[y * w + x] {
                    last[x] = y;
                }
            }
        }
        if o.mask.is_none() {
            valid = match band_nodata {
                Some(nd) => super::super::sieve::nodata_mask(&values.iter().map(|v| *v as f64).collect::<Vec<_>>(), nd, r.data_type),
                None => vec![true; n],
            };
        }
        for _ in 0..o.smoothing_iterations {
            let mut next = values.clone();
            for y in 1..h.saturating_sub(1) {
                for x in 0..w {
                    let p = y * w + x;
                    if !filled[p] {
                        continue;
                    }
                    let (mut sum, mut count) = (0f32, 0f32);
                    for cy in y - 1..=y + 1 {
                        for cx in x.saturating_sub(1)..=x.saturating_add(1).min(w - 1) {
                            if valid[cy * w + cx] {
                                sum += values[cy * w + cx];
                                count += 1.0;
                            }
                        }
                    }
                    if count > 0.0 {
                        next[p] = sum / count;
                    }
                }
            }
            values = next;
        }
        let mut out_data = crate::pixel::map_data!(&r.data, v => v[(o.band - 1) * n..o.band * n].to_vec());
        crate::pixel::with_data!(&mut out_data, v => {
            for p in 0..n {
                if filled[p] {
                    v[p] = crate::pixel::Pixel::from_f64(convert_value(values[p] as f64, r.data_type));
                }
            }
        });
        let out_raster = crate::raster::Raster {
            cols: w,
            rows: h,
            bands: 1,
            x_min: r.x_min,
            y_min: r.y_min,
            cell_size_x: r.cell_size_x,
            cell_size_y: r.cell_size_y,
            nodata: band_nodata.unwrap_or(r.nodata),
            data_type: r.data_type,
            crs: r.crs.clone(),
            metadata: r.metadata.clone(),
            data: out_data,
        };
        super::super::band_f64(&out_raster, 0).iter().map(|v| v.to_bits()).collect()
    }

    /// Bands of any height, searched in parallel at any thread count, give what the independent
    /// single-scan reference gives: random holes and voids several rows tall, NaN, -9999 and
    /// integer nodata, masks, both interpolations, distances that do and do not reach across
    /// bands, smoothing, and rasters of one row or one column.
    #[test]
    fn bands_of_rows_match_one_scan() {
        let mut state = 0x9e37_79b9_u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let bits = |d: &RasterDataset| super::super::band_f64(&d.raster, 0).iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        for case in 0..64 {
            let (w, h) = match case {
                0 => (1, 37),
                1 => (37, 1),
                2 => (1, 1),
                _ => (1 + next() as usize % 40, 1 + next() as usize % 50),
            };
            let (data_type, nodata) =
                [(DataType::F32, f64::NAN), (DataType::F32, -9999.0), (DataType::I16, -9999.0), (DataType::U8, 255.0)][case % 4];
            let hole = next() % 4 + 1;
            let values: Vec<f64> = (0..w * h)
                .map(|i| if next() % 8 < hole || (i / w) % 9 < hole as usize / 2 { nodata } else { (next() % 250) as f64 })
                .collect();
            let grid = Grid { width: w, height: h, geo_transform: [0.0, 1.0, 0.0, h as f64, 0.0, -1.0] };
            let ds = build_raster(grid, vec![values], data_type, Some(nodata), &Default::default(), convert_value).unwrap();
            let mask: Vec<u8> = (0..w * h).map(|_| u8::from(next() % 3 != 0)).collect();
            for (interpolation, max_distance, smoothing_iterations, mask) in [
                (Interpolation::InverseDistance, 100.0, 0, None),
                (Interpolation::InverseDistance, 3.0, 2, None),
                (Interpolation::Nearest, 0.0, 1, None),
                (Interpolation::Nearest, 2.5, 0, Some(&mask[..])),
                (Interpolation::InverseDistance, 5.0, 3, Some(&mask[..])),
            ] {
                let o = FillNodataOptions { mask, max_distance, interpolation, smoothing_iterations, ..Default::default() };
                let expected = single_scan_reference(&ds, &o);
                assert!(
                    bits(&fill_nodata_in_bands(&ds, &o, Some(h)).unwrap()) == expected,
                    "case {case}, {w} x {h}, single band vs reference, {o:?}"
                );
                for rows in [1, 2, 3, 7, h / 2 + 1, h + 5] {
                    assert!(
                        bits(&fill_nodata_in_bands(&ds, &o, Some(rows)).unwrap()) == expected,
                        "case {case}, {w} x {h}, bands of {rows}, {o:?}"
                    );
                }
                for threads in [1, 2, 3, 8] {
                    let filled = crate::par::with_thread_limit(threads, || fill_nodata(&ds, &o)).unwrap();
                    assert!(bits(&filled) == expected, "case {case}, {threads} threads, {o:?}");
                }
            }
        }
    }

    #[test]
    fn rejects_invalid_options() {
        let ds = source(vec![1.], 1, 1, None);
        for distance in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(fill_nodata(&ds, &FillNodataOptions { max_distance: distance, ..Default::default() }).is_err());
        }
        assert!(fill_nodata(&ds, &FillNodataOptions { band: 0, ..Default::default() }).is_err());
        assert!(fill_nodata(&ds, &FillNodataOptions { mask: Some(&[]), ..Default::default() }).is_err());
        assert!(Interpolation::parse("cubic").is_err());
    }

    #[test]
    fn fill_nodata_in_place_matches_fill_nodata_on_single_and_multiband() {
        let config = crate::RasterConfig { cols: 4, rows: 3, bands: 3, data_type: DataType::F32, nodata: -9999.0, ..Default::default() };
        let b1 = vec![10.0; 12];
        let b2 = vec![1.0, -9999.0, 3.0, 4.0, 5.0, -9999.0, 7.0, 8.0, 9.0, 10.0, -9999.0, 12.0];
        let b3 = vec![20.0; 12];
        let mut raw = Vec::new();
        raw.extend_from_slice(&b1);
        raw.extend_from_slice(&b2);
        raw.extend_from_slice(&b3);
        let mut ds = RasterDataset::new(crate::Raster::from_data(config, raw).unwrap(), true);
        ds.band_metadata = vec![
            crate::BandMetadata { items: vec![("STATISTICS_MEAN".into(), "10".into())], ..Default::default() },
            crate::BandMetadata {
                description: Some("b2".into()),
                items: vec![("STATISTICS_MEAN".into(), "6".into()), ("KEEP".into(), "yes".into())],
                ..Default::default()
            },
            crate::BandMetadata::default(),
        ];

        for (interpolation, smoothing_iterations) in [(Interpolation::InverseDistance, 0), (Interpolation::Nearest, 2)] {
            let opts = FillNodataOptions { band: 2, max_distance: 4.0, interpolation, smoothing_iterations, ..Default::default() };
            let expected = fill_nodata(&ds, &opts).unwrap();
            let mut in_place = ds.clone();
            fill_nodata_in_place(&mut in_place, &opts).unwrap();

            assert_eq!(super::super::band_f64(&in_place.raster, 0), b1);
            assert_eq!(super::super::band_f64(&in_place.raster, 2), b3);
            assert_eq!(
                super::super::band_f64(&in_place.raster, 1).iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                super::super::band_f64(&expected.raster, 0).iter().map(|v| v.to_bits()).collect::<Vec<_>>()
            );
            assert_eq!(in_place.band_metadata[1].items, vec![("KEEP".into(), "yes".into())]);
            assert_eq!(in_place.band_metadata[0].items, vec![("STATISTICS_MEAN".into(), "10".into())]);
        }

        // Unchanged bands (no holes, no donors, or holes beyond max_distance) keep STATISTICS_*.
        let mut untouched = ds.clone();
        fill_nodata_in_place(&mut untouched, &FillNodataOptions { band: 1, ..Default::default() }).unwrap();
        assert_eq!(untouched.band_metadata[0].items, vec![("STATISTICS_MEAN".into(), "10".into())]);

        let mut no_donors = ds.clone();
        fill_nodata_in_place(&mut no_donors, &FillNodataOptions { band: 2, mask: Some(&[0; 12]), ..Default::default() }).unwrap();
        assert_eq!(no_donors.band_metadata[1].items, vec![("STATISTICS_MEAN".into(), "6".into()), ("KEEP".into(), "yes".into())]);

        let mut too_far = ds.clone();
        fill_nodata_in_place(&mut too_far, &FillNodataOptions { band: 2, max_distance: 0.5, ..Default::default() }).unwrap();
        assert_eq!(
            super::super::band_f64(&too_far.raster, 1).iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            b2.iter().map(|v| (*v as f32 as f64).to_bits()).collect::<Vec<_>>()
        );
        assert_eq!(too_far.band_metadata[1].items, vec![("STATISTICS_MEAN".into(), "6".into()), ("KEEP".into(), "yes".into())]);
    }

    #[test]
    fn fill_nodata_lazy_matches_eager_and_preserves_band_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("multi.tif");
        let masked_path = dir.path().join("masked.tif");
        let mask_path = dir.path().join("mask.tif");

        let custom_wkt = concat!(
            r#"PROJCS["Custom_Albers","#,
            r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],"#,
            r#"PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],"#,
            r#"PROJECTION["Albers_Conic_Equal_Area"],"#,
            r#"PARAMETER["standard_parallel_1",29.5],PARAMETER["standard_parallel_2",45.5],"#,
            r#"PARAMETER["latitude_of_center",23],PARAMETER["longitude_of_center",-96],"#,
            r#"PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]"#
        );
        let config = crate::RasterConfig {
            cols: 5,
            rows: 4,
            bands: 2,
            data_type: DataType::U8,
            nodata: 0.0,
            crs: crate::raster::CrsInfo { epsg: None, wkt: Some(custom_wkt.into()), proj4: None },
            metadata: vec![("SOURCE_TAG".into(), "sensor".into()), ("AREA_OR_POINT".into(), "Point".into())],
            ..Default::default()
        };
        let b1 = vec![99.0; 20];
        let b2 = vec![
            10.0, 0.0, 30.0, 40.0, 50.0, //
            20.0, 0.0, 0.0, 60.0, 70.0, //
            30.0, 40.0, 50.0, 0.0, 80.0, //
            40.0, 50.0, 60.0, 70.0, 90.0,
        ];
        let mut raw = b1;
        raw.extend_from_slice(&b2);
        let mut ds = RasterDataset::new(crate::Raster::from_data(config, raw).unwrap(), true);
        ds.set_geo_transform([10.0, 2.0, 0.5, 50.0, -0.5, -2.0]);
        ds.band_metadata = vec![
            crate::BandMetadata::default(),
            crate::BandMetadata {
                description: Some("target".into()),
                unit: Some("m".into()),
                scale: Some(0.5),
                offset: Some(1.0),
                color_table: vec![[1, 2, 3, 255], [4, 5, 6, 255]],
                items: vec![("BAND_TAG".into(), "b2".into())],
                ..Default::default()
            },
        ];
        ds.metadata_domains.push((None, "CUSTOM".into(), vec![("KEY".into(), "val".into())]));
        crate::write_raster_dataset(&ds, src_path.to_str().unwrap(), &Default::default()).unwrap();

        let mask_cfg = crate::RasterConfig { cols: 5, rows: 4, bands: 2, data_type: DataType::U8, nodata: 0.0, ..Default::default() };
        let mut mask_vals = vec![1.0; 20];
        mask_vals[1] = 0.0;
        mask_vals[6] = 0.0;
        mask_vals.extend(vec![0.0; 20]);
        let mask_ds = RasterDataset::new(crate::Raster::from_data(mask_cfg, mask_vals).unwrap(), false);
        crate::write_raster_dataset(&mask_ds, mask_path.to_str().unwrap(), &Default::default()).unwrap();

        let internal_mask: Vec<u8> = (0..20).map(|i| if i == 2 || i == 7 { 0 } else { 255 }).collect();
        let masked_opts = crate::RasterWriteOptions { mask: Some(internal_mask.clone()), ..Default::default() };
        crate::write_raster_dataset(&ds, masked_path.to_str().unwrap(), &masked_opts).unwrap();

        let eager_src = crate::open_raster(src_path.to_str().unwrap()).unwrap();
        let eager_mask = raster_mask(&crate::open_raster(mask_path.to_str().unwrap()).unwrap(), 5, 4).unwrap();
        let lazy_mask = raster_mask_lazy(&mut crate::open_raster_lazy(mask_path.to_str().unwrap()).unwrap(), 5, 4).unwrap();
        assert_eq!(lazy_mask, eager_mask);

        // `whole_read_header` matches `read()` CRS (including non-EPSG WKT), metadata, and domains.
        let mut lazy_check = crate::open_raster_lazy(src_path.to_str().unwrap()).unwrap();
        let header = lazy_check.whole_read_header();
        let whole = lazy_check.read().unwrap();
        assert_eq!(header.raster.crs, whole.raster.crs);
        assert_eq!(header.raster.metadata, whole.raster.metadata);
        assert_eq!(header.metadata_domains, whole.metadata_domains);

        // Packed 1-bit TIFF without PAM metadata: `whole_read_header` keeps synthesized `NBITS=1`.
        let packed_cfg = crate::RasterConfig { cols: 8, rows: 1, bands: 1, data_type: DataType::U8, nodata: 0.0, ..Default::default() };
        let packed_ds =
            RasterDataset::new(crate::Raster::from_data(packed_cfg, vec![1.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0]).unwrap(), false);
        let packed_opts = crate::RasterWriteOptions { creation_options: vec![("NBITS".into(), "1".into())], ..Default::default() };
        let packed_bytes = crate::memory::write_raster_bytes(&packed_ds, "packed.tif", &packed_opts).unwrap();
        let mut packed_lazy = crate::LazyRaster::from_tiff_bytes(packed_bytes).unwrap().unwrap();
        let packed_header = packed_lazy.whole_read_header();
        let packed_whole = packed_lazy.read().unwrap();
        assert_eq!(packed_header.band_sample_bits(0), Some(1));
        assert_eq!(packed_header.metadata_domains, packed_whole.metadata_domains);

        for (mask_opt, smoothing_iterations) in [(None, 0), (None, 1), (Some(lazy_mask.as_slice()), 0), (Some(lazy_mask.as_slice()), 1)] {
            let opts = FillNodataOptions { band: 2, mask: mask_opt, smoothing_iterations, ..Default::default() };
            let eager = fill_nodata(&eager_src, &opts).unwrap();
            let lazy = fill_nodata_lazy(&mut crate::open_raster_lazy(src_path.to_str().unwrap()).unwrap(), &opts).unwrap();
            assert_eq!(lazy.raster.data.to_f64_vec(), eager.raster.data.to_f64_vec());
            assert_eq!(lazy.raster.crs, eager.raster.crs);
            assert_eq!(lazy.raster.metadata, eager.raster.metadata);
            assert_eq!(lazy.affine, eager.affine);
            assert_eq!(lazy.band_nodata, eager.band_nodata);
            assert_eq!(lazy.band_metadata, eager.band_metadata);
            assert_eq!(lazy.color_table, eager.color_table);
        }

        // Source with an internal validity mask: `fill_nodata_lazy` applies it when `mask: None`,
        // matching eager `fill_nodata` with that mask for both `smoothing_iterations == 0` and `> 0`.
        for smoothing_iterations in [0, 2] {
            let eager_masked = fill_nodata(
                &eager_src,
                &FillNodataOptions { band: 2, mask: Some(&internal_mask), smoothing_iterations, ..Default::default() },
            )
            .unwrap();
            let lazy_masked = fill_nodata_lazy(
                &mut crate::open_raster_lazy(masked_path.to_str().unwrap()).unwrap(),
                &FillNodataOptions { band: 2, smoothing_iterations, ..Default::default() },
            )
            .unwrap();
            assert_eq!(lazy_masked.raster.data.to_f64_vec(), eager_masked.raster.data.to_f64_vec());
        }

        // Verify via SparseFile that a 4-band planar-separate GeoTIFF only fetches the selected band.
        let (sw, sh) = (128, 128);
        let plane = sw * sh;
        let mut bands_data = vec![10.0; plane * 4];
        bands_data[plane + 10] = 0.0;
        let sparse_cfg = crate::RasterConfig { cols: sw, rows: sh, bands: 4, data_type: DataType::F32, nodata: 0.0, ..Default::default() };
        let sparse_ds = RasterDataset::new(crate::Raster::from_data(sparse_cfg, bands_data).unwrap(), true);
        let write_planar = crate::RasterWriteOptions {
            creation_options: vec![("INTERLEAVE".into(), "BAND".into()), ("COMPRESS".into(), "NONE".into())],
            ..Default::default()
        };
        let bytes = crate::memory::write_raster_bytes(&sparse_ds, "planar.tif", &write_planar).unwrap();
        let file = crate::sparse::SparseFile::with_block_size(bytes.len() as u64, 4096);
        let mut lazy = crate::sparse::read_with(
            &file,
            32,
            |o, n| Ok(bytes[o as usize..(o + n) as usize].to_vec()),
            || crate::LazyRaster::from_sparse(file.clone()).transpose().expect("tiff"),
        )
        .unwrap();
        let after_open = file.fetched().0;
        let filled = crate::sparse::read_with(
            &file,
            32,
            |o, n| Ok(bytes[o as usize..(o + n) as usize].to_vec()),
            || fill_nodata_lazy(&mut lazy, &FillNodataOptions { band: 2, ..Default::default() }),
        )
        .unwrap();
        let band_bytes_fetched = file.fetched().0 - after_open;
        let single_band_bytes = (plane * 4) as u64;
        assert!(
            band_bytes_fetched < single_band_bytes * 2,
            "expected only band 2 (~{single_band_bytes} B) to be fetched, got {band_bytes_fetched} B of {} B",
            bytes.len()
        );
        assert_eq!(filled.raster.get(0, 0, 10), 10.0);

        // And `raster_mask_lazy` fetches only band 1 of a 4-band planar-separate mask.
        let mask_file = crate::sparse::SparseFile::with_block_size(bytes.len() as u64, 4096);
        let mut lazy_mask_src = crate::sparse::read_with(
            &mask_file,
            32,
            |o, n| Ok(bytes[o as usize..(o + n) as usize].to_vec()),
            || crate::LazyRaster::from_sparse(mask_file.clone()).transpose().expect("tiff"),
        )
        .unwrap();
        let mask_after_open = mask_file.fetched().0;
        let fetched_mask = crate::sparse::read_with(
            &mask_file,
            32,
            |o, n| Ok(bytes[o as usize..(o + n) as usize].to_vec()),
            || raster_mask_lazy(&mut lazy_mask_src, sw, sh),
        )
        .unwrap();
        let mask_bytes_fetched = mask_file.fetched().0 - mask_after_open;
        assert!(
            mask_bytes_fetched < single_band_bytes * 2,
            "expected only band 1 (~{single_band_bytes} B) to be fetched for mask, got {mask_bytes_fetched} B of {} B",
            bytes.len()
        );
        assert_eq!(fetched_mask.len(), plane);
    }

    /// `unscale` reads a netCDF band's packing from the items.
    #[test]
    fn a_raster_in_memory_keeps_its_dataset_items() {
        let config = crate::RasterConfig { cols: 3, rows: 1, data_type: DataType::F32, nodata: 0.0, ..Default::default() };
        let mut ds = RasterDataset::new(crate::Raster::from_data(config, vec![1.0, 0.0, 3.0]).unwrap(), true);
        let packing = format!("{}BAND_1_SCALE", crate::info::INTERNAL);
        ds.raster.metadata = vec![("SENSOR".into(), "ETM".into()), (packing, "0.5".into())];
        let mut lazy = crate::LazyRaster::from(ds.clone());
        let read = lazy.read().unwrap();
        assert_eq!(read.raster.metadata, ds.raster.metadata);
        assert_eq!(lazy.whole_read_header().raster.metadata, ds.raster.metadata);
        assert_eq!(crate::ops::pixel::band_scale_offset(&read, 1), (0.5, 0.0));
        let filled = fill_nodata_lazy(&mut lazy, &FillNodataOptions::default()).unwrap();
        assert_eq!(filled.raster.metadata, fill_nodata(&ds, &FillNodataOptions::default()).unwrap().raster.metadata);
        assert!(filled.raster.metadata.contains(&("SENSOR".into(), "ETM".into())));
    }

    #[test]
    fn fill_nodata_lazy_remaps_internal_packing_for_selected_band() {
        let config = crate::RasterConfig { cols: 3, rows: 1, bands: 2, data_type: DataType::F32, nodata: 0.0, ..Default::default() };
        let mut ds = RasterDataset::new(crate::Raster::from_data(config, vec![1.0, 0.0, 3.0, 2.0, 0.0, 4.0]).unwrap(), true);
        ds.raster.metadata = vec![
            (format!("{}BAND_1_SCALE", crate::info::INTERNAL), "2".into()),
            (format!("{}BAND_2_OFFSET", crate::info::INTERNAL), "5".into()),
        ];
        let mut lazy = crate::LazyRaster::from(ds.clone());
        let filled = fill_nodata_lazy(&mut lazy, &FillNodataOptions { band: 2, ..Default::default() }).unwrap();
        assert_eq!(crate::ops::pixel::band_scale_offset(&filled, 1), (1.0, 5.0));
        assert_eq!(filled.raster.metadata, fill_nodata(&ds, &FillNodataOptions { band: 2, ..Default::default() }).unwrap().raster.metadata);
    }
}
