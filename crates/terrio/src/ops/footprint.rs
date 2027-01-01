//! Exact valid-data raster footprints, with boundaries on pixel edges.

use super::polygonize::{PolygonizeOptions, polygonize};
use crate::raster::RasterData;
use crate::{
    DataType, Error, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer, LazyRaster, RasterConfig, RasterDataset,
    Result, Window, WindowOptions,
};

/// Target byte budget per streamed strip when memory is unconstrained.
const FOOTPRINT_STRIP_BYTES: usize = 64 << 20;

/// Options for [`footprint`] and [`footprint_lazy`]. Validity uses declared per-band nodata and
/// finite values; an optional explicit mask can further restrict it. Implicit alpha bands and
/// external mask files are not interpreted as masks.
#[derive(Debug, Clone, Default)]
pub struct FootprintOptions {
    /// Bands from 1; empty means all bands.
    pub bands: Vec<usize>,
    /// Require every selected band to be valid, rather than at least one.
    pub intersection: bool,
    /// Optional mask on exactly the input grid and CRS. Only finite, nonzero, non-nodata pixels
    /// of its first band are included.
    pub mask: Option<RasterDataset>,
    /// Emit one polygon feature per connected region instead of one multipolygon.
    pub singlepart: bool,
    /// Text fields copied to every output feature, in the supplied order.
    /// Names must be nonempty, have no surrounding whitespace, and be unique (case-insensitively).
    pub attributes: Vec<(String, String)>,
}

fn validate_attributes(attributes: &[(String, String)]) -> Result<()> {
    let mut names = std::collections::HashSet::new();
    for (name, _) in attributes {
        if name.trim().is_empty() || name.trim() != name || !names.insert(name.to_lowercase()) {
            return Err(Error::InvalidArgument(format!("footprint attribute names must be nonempty, unpadded and unique: '{name}'")));
        }
    }
    Ok(())
}

fn selected_bands(ds: &RasterDataset, requested: &[usize]) -> Result<Vec<usize>> {
    if requested.is_empty() {
        return Ok((1..=ds.raster.bands).collect());
    }
    let mut seen = std::collections::HashSet::with_capacity(requested.len().min(ds.raster.bands));
    let mut unique = Vec::with_capacity(requested.len().min(ds.raster.bands));
    for &band in requested {
        super::sample::check_band(ds, band)?;
        if seen.insert(band) {
            unique.push(band);
        }
    }
    Ok(unique)
}

fn check_mask_header(ds: &RasterDataset, mask: &RasterDataset) -> Result<()> {
    super::sample::check_raster(mask)?;
    super::sample::check_band(mask, 1)?;
    let same_crs = (mask.crs().is_unknown() && ds.crs().is_unknown()) || mask.crs().same_as(&ds.crs());
    if mask.geo_transform() != ds.geo_transform() || (mask.raster.cols, mask.raster.rows) != (ds.raster.cols, ds.raster.rows) || !same_crs {
        return Err(Error::InvalidArgument("the mask must have the input raster's grid and CRS".into()));
    }
    Ok(())
}

#[inline]
fn is_valid_int64(v_i128: i128, v_f64: f64, nodata: Option<f64>, int_nodata: Option<i128>, data_type: DataType, nonzero: bool) -> bool {
    (!nonzero || v_i128 != 0) && int_nodata.map_or_else(|| crate::histogram::is_valid(v_f64, nodata, data_type), |nd| v_i128 != nd)
}

#[inline]
fn is_valid_sample(
    data: &RasterData,
    idx: usize,
    nodata: Option<f64>,
    int_nodata: Option<i128>,
    data_type: DataType,
    require_nonzero: bool,
) -> bool {
    match data {
        RasterData::I64(values) => {
            let v = values[idx];
            is_valid_int64(i128::from(v), v as f64, nodata, int_nodata, data_type, require_nonzero)
        }
        RasterData::U64(values) => {
            let v = values[idx];
            is_valid_int64(i128::from(v), v as f64, nodata, int_nodata, data_type, require_nonzero)
        }
        _ => {
            let v = data.get_f64(idx);
            v.is_finite() && (!require_nonzero || v != 0.0) && crate::histogram::is_valid(v, nodata, data_type)
        }
    }
}

fn update_validity_rows(valid_slice: &mut [u8], ds: &RasterDataset, bands: &[usize], row_offset: usize, rows: usize, intersection: bool) {
    let r = &ds.raster;
    let plane_len = r.rows * r.cols;
    let start = row_offset * r.cols;
    debug_assert_eq!(valid_slice.len(), rows * r.cols);
    for &band in bands {
        let band_base = (band - 1) * plane_len + start;
        let nodata = ds.band_nodata(band);
        let int_nodata = ds.band_integer_nodata(band);
        for (i, out) in valid_slice.iter_mut().enumerate() {
            let ok = is_valid_sample(&r.data, band_base + i, nodata, int_nodata, r.data_type, false);
            if intersection {
                *out &= u8::from(ok);
            } else {
                *out |= u8::from(ok);
            }
        }
    }
}

fn apply_mask_rows(valid_slice: &mut [u8], mask_ds: &RasterDataset, row_offset: usize, rows: usize) {
    let r = &mask_ds.raster;
    let start = row_offset * r.cols;
    debug_assert_eq!(valid_slice.len(), rows * r.cols);
    let nodata = mask_ds.band_nodata(1);
    let int_nodata = mask_ds.band_integer_nodata(1);
    for (i, out) in valid_slice.iter_mut().enumerate() {
        let ok = is_valid_sample(&r.data, start + i, nodata, int_nodata, r.data_type, true);
        *out &= u8::from(ok);
    }
}

fn finish_footprint(header: &RasterDataset, valid: Vec<u8>, options: &FootprintOptions) -> Result<Layer> {
    let r = &header.raster;
    let config = RasterConfig { cols: r.cols, rows: r.rows, bands: 1, data_type: DataType::U8, nodata: 0.0, ..Default::default() };
    let mut mask = RasterDataset::new(crate::raster_from_data(config, RasterData::U8(valid))?, true);
    mask.set_geo_transform(header.geo_transform());
    mask.raster.crs = r.crs.clone();
    let regions = polygonize(&mask, &PolygonizeOptions::default())?;
    let parts: Vec<_> = regions
        .features
        .into_iter()
        .filter_map(|f| match f.geometry {
            Some(Geometry::Polygon { exterior, interiors }) => Some((exterior, interiors)),
            _ => None,
        })
        .collect();
    let mut out = Layer::new("footprint");
    out.geom_type = Some(GeometryType::MultiPolygon);
    header.crs().apply_to_layer(&mut out);
    for (name, _) in &options.attributes {
        out.schema.add_field(FieldDef::new(name, FieldType::Text));
    }
    if !parts.is_empty() {
        let attributes = options.attributes.iter().map(|(_, value)| FieldValue::Text(value.clone())).collect();
        out.features.push(Feature { fid: 1, geometry: Some(Geometry::MultiPolygon(parts)), attributes });
    }
    Ok(if options.singlepart { super::geometry::singleparts(&out) } else { out })
}

/// Strip height for [`footprint_lazy_with_mask`], dropping block alignment when a single row of
/// blocks would exceed either [`super::strips::bounded_alignment`] or a quarter of usable memory
/// (capped at `4 * FOOTPRINT_STRIP_BYTES`) so wide rasters with tall tiles stay within memory
/// limits.
fn footprint_strip_rows(cols: usize, bands: usize, value_size: usize, block_h: Option<usize>, usable: Option<u64>) -> usize {
    let budget =
        usable.map_or(FOOTPRINT_STRIP_BYTES, |m| usize::try_from(m / 16).unwrap_or(usize::MAX).clamp(1 << 20, FOOTPRINT_STRIP_BYTES));
    let max_aligned = usable
        .map_or(FOOTPRINT_STRIP_BYTES * 4, |m| usize::try_from(m / 4).unwrap_or(usize::MAX).max(1 << 20))
        .min(FOOTPRINT_STRIP_BYTES * 4);
    let row_bytes = cols.saturating_mul(bands.max(1)).saturating_mul(value_size.max(1)).max(1);
    let aligned =
        super::strips::bounded_alignment(cols, bands, value_size, block_h).filter(|&h| h.saturating_mul(row_bytes) <= max_aligned);
    let bh = aligned.unwrap_or(1).max(1);
    (budget / row_bytes / bh).max(1) * bh
}

/// A single multipolygon containing every valid pixel, including holes and disconnected areas.
/// Pixels connect through their sides (4-connectedness); regions touching only at a corner
/// remain separate polygon members, as in GDAL's default footprint.
/// With `singlepart`, each polygon member becomes a feature with the same attributes.
/// No simplification or overview is applied. An entirely invalid raster gives an empty layer.
/// Rotated/south-up affine grids and the source CRS are preserved. Complex rasters and rasters
/// georeferenced by geolocation arrays are rejected.
///
/// ```no_run
/// let dem = terrio::open_raster("dem.tif")?;
/// let area = terrio::ops::footprint::footprint(&dem, &Default::default())?;
/// terrio::write_vector(&[area], "footprint.gpkg", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn footprint(ds: &RasterDataset, options: &FootprintOptions) -> Result<Layer> {
    validate_attributes(&options.attributes)?;
    super::sample::check_raster(ds)?;
    let bands = selected_bands(ds, &options.bands)?;
    if let Some(m) = &options.mask {
        check_mask_header(ds, m)?;
    }
    let r = &ds.raster;
    let n = crate::dataset::fallible::len(&[r.rows, r.cols], "a footprint mask")?;
    let mut valid = crate::dataset::fallible::filled(n, u8::from(options.intersection), "a footprint mask")?;
    update_validity_rows(&mut valid, ds, &bands, 0, r.rows, options.intersection);
    if let Some(m) = &options.mask {
        apply_mask_rows(&mut valid, m, 0, r.rows);
    }
    finish_footprint(ds, valid, options)
}

/// [`footprint`] of a [`LazyRaster`], reading only the selected full-resolution bands one row
/// strip at a time so internal overviews, unselected band planes and the full pixel buffer do
/// not need to reside in memory at once. Sources whose windows do not match a whole read (such as
/// resampled VRTs) are materialized first, as [`super::contour::contour_lazy`] does.
///
/// ```no_run
/// let mut cog = terrio::open_raster_lazy("https://example.com/cog.tif")?;
/// let options = terrio::ops::footprint::FootprintOptions { bands: vec![1], ..Default::default() };
/// let area = terrio::ops::footprint::footprint_lazy(&mut cog, &options)?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn footprint_lazy(src: &mut LazyRaster, options: &FootprintOptions) -> Result<Layer> {
    footprint_lazy_with_mask(src, None, options)
}

/// [`footprint_lazy`] with an optional [`LazyRaster`] mask read strip by strip alongside `src`.
/// Supplying both `mask` and [`FootprintOptions::mask`] is rejected as an invalid argument.
pub fn footprint_lazy_with_mask(src: &mut LazyRaster, mask: Option<&mut LazyRaster>, options: &FootprintOptions) -> Result<Layer> {
    footprint_lazy_in_strips(src, mask, options, None)
}

fn footprint_lazy_in_strips(
    src: &mut LazyRaster,
    mut mask: Option<&mut LazyRaster>,
    options: &FootprintOptions,
    strip_override: Option<usize>,
) -> Result<Layer> {
    if mask.is_some() && options.mask.is_some() {
        return Err(Error::InvalidArgument("specify at most one footprint mask".into()));
    }
    if strip_override.is_none()
        && mask.is_none()
        && let Some(ds) = src.shared_dataset()
    {
        return footprint(&ds, options);
    }
    validate_attributes(&options.attributes)?;
    let header = src.header();
    super::sample::check_raster(&header)?;
    let bands = selected_bands(&header, &options.bands)?;
    if let Some(m) = &options.mask {
        check_mask_header(&header, m)?;
    }
    if let Some(m_lazy) = mask.as_deref() {
        let mask_header = m_lazy.header();
        check_mask_header(&header, &mask_header)?;
    }

    let whole_src = if let Some(ds) = src.shared_dataset() {
        Some(ds)
    } else if !src.reads_by_window() {
        Some(std::sync::Arc::new(src.read()?))
    } else {
        None
    };

    let whole_lazy_mask = match mask.as_deref_mut() {
        Some(m) if m.shared_dataset().is_some() => m.shared_dataset(),
        Some(m) if !m.reads_by_window() => Some(std::sync::Arc::new(m.read()?)),
        _ => None,
    };

    let (cols, rows) = (header.raster.cols, header.raster.rows);
    let n = crate::dataset::fallible::len(&[rows, cols], "a footprint mask")?;
    let mut valid = crate::dataset::fallible::filled(n, u8::from(options.intersection), "a footprint mask")?;

    let block_h = src.block_size().map(|(_, bh)| bh.max(1));
    let strip_h = strip_override
        .unwrap_or_else(|| footprint_strip_rows(cols, bands.len(), src.data_type().size_bytes(), block_h, crate::usable_memory()))
        .max(1);
    let strip_bands: Vec<usize> = (1..=bands.len()).collect();
    let win_opts = WindowOptions { bands: bands.clone(), overview: None };
    let mask_win_opts = WindowOptions { bands: vec![1], overview: None };

    let mut y = 0;
    while y < rows {
        let h = strip_h.min(rows - y);
        let slice = &mut valid[y * cols..(y + h) * cols];
        if let Some(ds) = &whole_src {
            update_validity_rows(slice, ds, &bands, y, h, options.intersection);
        } else {
            let strip = src.read_window(Window::new(0, y, cols, h), &win_opts)?;
            update_validity_rows(slice, &strip, &strip_bands, 0, h, options.intersection);
        }
        if let Some(m_ds) = &options.mask {
            apply_mask_rows(slice, m_ds, y, h);
        } else if let Some(m_ds) = &whole_lazy_mask {
            apply_mask_rows(slice, m_ds, y, h);
        } else if let Some(m_lazy) = mask.as_deref_mut() {
            let m_strip = m_lazy.read_window(Window::new(0, y, cols, h), &mask_win_opts)?;
            apply_mask_rows(slice, &m_strip, 0, h);
        }
        y += h;
    }

    finish_footprint(&header, valid, options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Raster;

    fn assert_features_eq(actual: &Layer, expected: &Layer) {
        assert_eq!(actual.features.len(), expected.features.len());
        for (a, b) in actual.features.iter().zip(&expected.features) {
            assert_eq!(a.fid, b.fid);
            assert_eq!(a.geometry, b.geometry);
            assert_eq!(a.attributes, b.attributes);
        }
    }

    #[test]
    fn strip_rows_drops_block_alignment_when_block_row_exceeds_memory_budget() {
        // 65,536-wide single-band U64 raster with 1,024-row blocks: one block row is 512 MiB.
        // Under a 256 MiB usable-memory limit (16 MiB strip budget, 64 MiB max aligned block row),
        // alignment must drop to 32 rows (16 MiB) rather than requesting a 512 MiB window.
        let rows_limited = footprint_strip_rows(65_536, 1, 8, Some(1_024), Some(256 << 20));
        assert_eq!(rows_limited, 32);
        assert!(rows_limited * 65_536 * 8 <= 16 << 20);

        // Even without an explicit usable-memory cap, a 512 MiB block row drops alignment to stay <= 64 MiB.
        let rows_unbounded = footprint_strip_rows(65_536, 1, 8, Some(1_024), None);
        assert_eq!(rows_unbounded, 128);

        // Moderate 60-band Float32 COG (1,440 px wide, 512-row tiles = 168.75 MiB <= 256 MiB) keeps block alignment.
        let rows_cog = footprint_strip_rows(1_440, 60, 4, Some(512), None);
        assert_eq!(rows_cog, 512);
    }

    #[test]
    fn multi_strip_lazy_execution_matches_whole_footprint_with_in_memory_and_lazy_masks() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RasterConfig { cols: 3, rows: 4, bands: 2, data_type: DataType::F64, nodata: -1.0, ..Default::default() };
        let values = vec![
            // Band 1 (4 rows x 3 cols)
            1.0, -1.0, 2.0, // row 0
            3.0, 4.0, -1.0, // row 1
            -1.0, 5.0, 6.0, // row 2
            7.0, 8.0, 9.0, // row 3
            // Band 2 (4 rows x 3 cols)
            1.0, 2.0, -1.0, // row 0
            -1.0, 4.0, 5.0, // row 1
            6.0, 7.0, -1.0, // row 2
            8.0, -1.0, 9.0, // row 3
        ];
        let ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), true);
        let src_path = dir.path().join("multi.tif");
        crate::write_raster_dataset(&ds, src_path.to_str().unwrap(), &Default::default()).unwrap();

        let mask_cfg = RasterConfig { cols: 3, rows: 4, bands: 1, data_type: DataType::U8, nodata: 255.0, ..Default::default() };
        let mask_ds = RasterDataset::new(
            Raster::from_data(mask_cfg, vec![1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 255.0, 1.0, 1.0, 1.0, 0.0]).unwrap(),
            true,
        );
        let mask_path = dir.path().join("mask.tif");
        crate::write_raster_dataset(&mask_ds, mask_path.to_str().unwrap(), &Default::default()).unwrap();

        // Force 1-row strips (`row_offset > 0` across 4 strips) for intersection + in-memory FootprintOptions::mask.
        let opts_mem_mask = FootprintOptions { intersection: true, mask: Some(mask_ds.clone()), ..Default::default() };
        let expected = footprint(&ds, &opts_mem_mask).unwrap();
        let mut lazy_src = crate::open_raster_lazy(src_path.to_str().unwrap()).unwrap();
        let got_mem_mask = footprint_lazy_in_strips(&mut lazy_src, None, &opts_mem_mask, Some(1)).unwrap();
        assert_features_eq(&got_mem_mask, &expected);

        // Also test 1-row strips with a LazyRaster mask (both window-backed and memory-backed).
        let opts_no_mem_mask = FootprintOptions { intersection: true, ..Default::default() };
        let mut lazy_mask = crate::open_raster_lazy(mask_path.to_str().unwrap()).unwrap();
        let got_lazy_mask = footprint_lazy_in_strips(&mut lazy_src, Some(&mut lazy_mask), &opts_no_mem_mask, Some(1)).unwrap();
        assert_features_eq(&got_lazy_mask, &expected);

        let mut mem_backed_src = LazyRaster::from(ds);
        let mut mem_backed_mask = LazyRaster::from(mask_ds);
        let got_mem_lazy = footprint_lazy_in_strips(&mut mem_backed_src, Some(&mut mem_backed_mask), &opts_no_mem_mask, Some(1)).unwrap();
        assert_features_eq(&got_mem_lazy, &expected);
    }

    #[test]
    fn tall_block_wide_raster_streams_under_memory_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (4_096, 1_024);
        let mut values = vec![0.0; cols * rows];
        for r in 300..800 {
            for c in 100..200 {
                values[r * cols + c] = 1.0;
            }
        }
        let cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::F64, nodata: 0.0, ..Default::default() };
        let ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), true);
        let expected = footprint(&ds, &FootprintOptions::default()).unwrap();

        let path = dir.path().join("wide_tall_blocks.tif");
        let write_opts = crate::RasterWriteOptions {
            creation_options: [("TILED", "YES"), ("BLOCKXSIZE", "256"), ("BLOCKYSIZE", "1024"), ("COMPRESS", "DEFLATE")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &write_opts).unwrap();
        drop(ds);

        let path_str = path.to_str().unwrap();
        // One 1,024-row block row of 4,096 F64 pixels is 32 MiB (> 24 MiB limit and > 16 MiB UNCHECKED).
        crate::dataset::fallible::with_usable_memory(Some(24 << 20), || {
            assert!(matches!(crate::open_raster(path_str), Err(Error::ResourceLimit(_))));
            let mut lazy = crate::open_raster_lazy(path_str).unwrap();
            assert_eq!(lazy.block_size(), Some((256, 1_024)));
            let streamed = footprint_lazy(&mut lazy, &FootprintOptions::default()).unwrap();
            assert_features_eq(&streamed, &expected);
        });
    }
}
