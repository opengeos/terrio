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

struct StripSizing {
    cols: usize,
    bands: usize,
    value_size: usize,
    mask_value_size: usize,
    block_h: Option<usize>,
    usable: Option<u64>,
}

/// Strip height for [`footprint_lazy_with_mask`], accounting for both the selected source bands
/// and any streamed lazy mask band, and dropping block alignment when a single row of blocks
/// would exceed either [`super::strips::bounded_alignment`] or a quarter of usable memory
/// (capped at `4 * FOOTPRINT_STRIP_BYTES`) so wide rasters or masks with tall tiles stay within
/// memory limits.
fn footprint_strip_rows(sizing: StripSizing) -> usize {
    let StripSizing { cols, bands, value_size, mask_value_size, block_h, usable } = sizing;
    let budget =
        usable.map_or(FOOTPRINT_STRIP_BYTES, |m| usize::try_from(m / 16).unwrap_or(usize::MAX).clamp(1 << 20, FOOTPRINT_STRIP_BYTES));
    let max_aligned = usable
        .map_or(FOOTPRINT_STRIP_BYTES * 4, |m| usize::try_from(m / 4).unwrap_or(usize::MAX).max(1 << 20))
        .min(FOOTPRINT_STRIP_BYTES * 4);
    let bytes_per_pixel = bands.max(1).saturating_mul(value_size.max(1)).saturating_add(mask_value_size).max(1);
    let row_bytes = cols.saturating_mul(bytes_per_pixel).max(1);
    let aligned =
        super::strips::bounded_alignment(cols, 1, bytes_per_pixel, block_h).filter(|&h| h.saturating_mul(row_bytes) <= max_aligned);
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

    let src_value_size = bands.iter().map(|&b| src.band_data_type(b).size_bytes()).max().unwrap_or(1).max(src.data_type().size_bytes());
    let mask_value_size = if options.mask.is_none() && whole_lazy_mask.is_none() {
        mask.as_deref().map_or(0, |m| m.band_data_type(1).size_bytes().max(m.data_type().size_bytes()))
    } else {
        0
    };
    let read_src_windows = whole_src.is_none();
    let read_mask_windows = options.mask.is_none() && whole_lazy_mask.is_none() && mask.is_some();
    let src_align = if read_src_windows { src.row_alignment().map(|bh| bh.max(1)) } else { None };
    let mask_align = if read_mask_windows { mask.as_deref_mut().and_then(|m| m.row_alignment()).map(|bh| bh.max(1)) } else { None };
    let block_h = match (src_align, mask_align) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let strip_h = strip_override
        .unwrap_or_else(|| {
            footprint_strip_rows(StripSizing {
                cols,
                bands: bands.len(),
                value_size: src_value_size,
                mask_value_size,
                block_h,
                usable: crate::usable_memory(),
            })
        })
        .max(1);
    let strip_bands: Vec<usize> = (1..=bands.len()).collect();
    let win_opts = WindowOptions { bands: bands.clone(), overview: None };
    let mask_win_opts = WindowOptions { bands: vec![1], overview: None };

    super::strips::pipelined(
        rows.div_ceil(strip_h),
        |i| {
            let y = i * strip_h;
            let h = strip_h.min(rows - y);
            let src_strip = if read_src_windows { Some(src.read_window(Window::new(0, y, cols, h), &win_opts)?) } else { None };
            let mask_strip = if read_mask_windows {
                match mask.as_deref_mut() {
                    Some(m_lazy) => Some(m_lazy.read_window(Window::new(0, y, cols, h), &mask_win_opts)?),
                    None => None,
                }
            } else {
                None
            };
            Ok((y, h, src_strip, mask_strip))
        },
        |_, (y, h, src_strip, mask_strip)| {
            let slice = &mut valid[y * cols..(y + h) * cols];
            if let Some(ds) = &whole_src {
                update_validity_rows(slice, ds, &bands, y, h, options.intersection);
            } else if let Some(strip) = &src_strip {
                update_validity_rows(slice, strip, &strip_bands, 0, h, options.intersection);
            }
            if let Some(m_ds) = &options.mask {
                apply_mask_rows(slice, m_ds, y, h);
            } else if let Some(m_ds) = &whole_lazy_mask {
                apply_mask_rows(slice, m_ds, y, h);
            } else if let Some(m_strip) = &mask_strip {
                apply_mask_rows(slice, m_strip, 0, h);
            }
            Ok(())
        },
    )?;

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
    fn strip_rows_drops_block_alignment_when_source_or_mask_block_row_exceeds_memory_budget() {
        // 65,536-wide single-band U64 raster with 1,024-row blocks: one block row is 512 MiB.
        // Under a 256 MiB usable-memory limit (16 MiB strip budget, 64 MiB max aligned block row),
        // alignment must drop to 32 rows (16 MiB) rather than requesting a 512 MiB window.
        let rows_limited = footprint_strip_rows(StripSizing {
            cols: 65_536,
            bands: 1,
            value_size: 8,
            mask_value_size: 0,
            block_h: Some(1_024),
            usable: Some(256 << 20),
        });
        assert_eq!(rows_limited, 32);
        assert!(rows_limited * 65_536 * 8 <= 16 << 20);

        // Without an explicit usable-memory cap, 512 MiB exceeds the 256 MiB alignment cap,
        // so alignment drops and the 64 MiB strip budget selects 128 rows.
        let rows_unbounded = footprint_strip_rows(StripSizing {
            cols: 65_536,
            bands: 1,
            value_size: 8,
            mask_value_size: 0,
            block_h: Some(1_024),
            usable: None,
        });
        assert_eq!(rows_unbounded, 128);

        // Moderate 60-band Float32 COG (1,440 px wide, 512-row tiles = 168.75 MiB <= 256 MiB) keeps block alignment.
        let rows_cog = footprint_strip_rows(StripSizing {
            cols: 1_440,
            bands: 60,
            value_size: 4,
            mask_value_size: 0,
            block_h: Some(512),
            usable: None,
        });
        assert_eq!(rows_cog, 512);

        // 8,192-wide U8 source (36 MiB block row at 4,608 rows) paired with an F64 lazy mask
        // (288 MiB block row, combined 324 MiB > 64 MiB under 256 MiB usable memory) must drop
        // source alignment so neither window exceeds the 16 MiB strip budget.
        let rows_with_mask = footprint_strip_rows(StripSizing {
            cols: 8_192,
            bands: 1,
            value_size: 1,
            mask_value_size: 8,
            block_h: Some(4_608),
            usable: Some(256 << 20),
        });
        assert_eq!(rows_with_mask, 227);
        assert!(rows_with_mask * 8_192 * (1 + 8) <= 16 << 20);
    }

    #[test]
    fn multi_strip_lazy_execution_matches_whole_footprint_across_union_intersection_and_masks() {
        let dir = tempfile::tempdir().unwrap();
        // 4 cols x 5 rows with 2-row strips exercises 3 strips (2, 2, and a short 1-row last strip)
        // with connected components and an interior hole crossing strip edges y = 2 and y = 4.
        let cfg = RasterConfig { cols: 4, rows: 5, bands: 2, data_type: DataType::F64, nodata: -1.0, ..Default::default() };
        let values = vec![
            // Band 1 (5 rows x 4 cols)
            1.0, 1.0, 1.0, -1.0, // row 0
            1.0, -1.0, 1.0, -1.0, // row 1 (hole at col 1, row 1..2)
            1.0, -1.0, 1.0, 2.0, // row 2 (crosses strip boundary y = 2)
            1.0, 1.0, 1.0, -1.0, // row 3
            -1.0, 1.0, -1.0, 3.0, // row 4 (short last strip y = 4..5)
            // Band 2 (5 rows x 4 cols)
            1.0, 1.0, 1.0, -1.0, // row 0
            1.0, -1.0, 1.0, 4.0, // row 1
            1.0, 5.0, 1.0, -1.0, // row 2
            1.0, 1.0, 1.0, 6.0, // row 3
            7.0, 1.0, -1.0, 8.0, // row 4
        ];
        let ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), true);
        let src_path = dir.path().join("multi.tif");
        crate::write_raster_dataset(&ds, src_path.to_str().unwrap(), &Default::default()).unwrap();

        let mask_cfg = RasterConfig { cols: 4, rows: 5, bands: 1, data_type: DataType::U8, nodata: 255.0, ..Default::default() };
        let mask_ds = RasterDataset::new(
            Raster::from_data(
                mask_cfg,
                vec![
                    1.0, 1.0, 1.0, 1.0, // row 0
                    1.0, 1.0, 1.0, 0.0, // row 1
                    1.0, 255.0, 1.0, 1.0, // row 2
                    0.0, 1.0, 1.0, 1.0, // row 3
                    1.0, 1.0, 1.0, 0.0, // row 4
                ],
            )
            .unwrap(),
            true,
        );
        let mask_path = dir.path().join("mask.tif");
        crate::write_raster_dataset(&mask_ds, mask_path.to_str().unwrap(), &Default::default()).unwrap();

        for intersection in [false, true] {
            // 1. Unmasked union & intersection across 3 strips (2 + 2 + 1 rows).
            let opts_plain = FootprintOptions { intersection, ..Default::default() };
            let expected_plain = footprint(&ds, &opts_plain).unwrap();
            let mut lazy_src = crate::open_raster_lazy(src_path.to_str().unwrap()).unwrap();
            let got_plain = footprint_lazy_in_strips(&mut lazy_src, None, &opts_plain, Some(2)).unwrap();
            assert_features_eq(&got_plain, &expected_plain);

            // 2. In-memory FootprintOptions::mask across 3 strips.
            let opts_mem_mask = FootprintOptions { intersection, mask: Some(mask_ds.clone()), ..Default::default() };
            let expected_masked = footprint(&ds, &opts_mem_mask).unwrap();
            let got_mem_mask = footprint_lazy_in_strips(&mut lazy_src, None, &opts_mem_mask, Some(2)).unwrap();
            assert_features_eq(&got_mem_mask, &expected_masked);

            // 3. Window-backed LazyRaster mask across 3 strips.
            let mut lazy_mask = crate::open_raster_lazy(mask_path.to_str().unwrap()).unwrap();
            let got_lazy_mask = footprint_lazy_in_strips(&mut lazy_src, Some(&mut lazy_mask), &opts_plain, Some(2)).unwrap();
            assert_features_eq(&got_lazy_mask, &expected_masked);

            // 4. Memory-backed LazyRaster source + mask across 3 strips.
            let mut mem_backed_src = LazyRaster::from(ds.clone());
            let mut mem_backed_mask = LazyRaster::from(mask_ds.clone());
            let got_mem_lazy = footprint_lazy_in_strips(&mut mem_backed_src, Some(&mut mem_backed_mask), &opts_plain, Some(2)).unwrap();
            assert_features_eq(&got_mem_lazy, &expected_masked);
        }
    }

    #[test]
    fn vrt_footprint_aligns_strips_to_underlying_source_tiles() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (512, 1_024);
        let mut values = vec![0.0; cols * rows];
        for r in 200..700 {
            for c in 100..400 {
                values[r * cols + c] = 1.0;
            }
        }
        let cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::F32, nodata: 0.0, ..Default::default() };
        let ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), true);
        let expected = footprint(&ds, &FootprintOptions::default()).unwrap();

        let tif_path = dir.path().join("tiled_512.tif");
        let write_opts = crate::RasterWriteOptions {
            creation_options: [("TILED", "YES"), ("BLOCKXSIZE", "256"), ("BLOCKYSIZE", "512"), ("COMPRESS", "DEFLATE")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        };
        crate::write_raster_dataset(&ds, tif_path.to_str().unwrap(), &write_opts).unwrap();

        let vrt_path = dir.path().join("wrapped.vrt");
        let vrt_xml = format!(
            "<VRTDataset rasterXSize=\"{cols}\" rasterYSize=\"{rows}\">\
             <GeoTransform>0, 1, 0, {rows}, 0, -1</GeoTransform>\
             <VRTRasterBand dataType=\"Float32\" band=\"1\">\
               <NoDataValue>0</NoDataValue>\
               <SimpleSource>\
                 <SourceFilename relativeToVRT=\"0\">{}</SourceFilename>\
                 <SourceBand>1</SourceBand>\
                 <SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
                 <DstRect xOff=\"0\" yOff=\"0\" xSize=\"{cols}\" ySize=\"{rows}\"/>\
               </SimpleSource>\
             </VRTRasterBand>\
             </VRTDataset>",
            tif_path.display()
        );
        std::fs::write(&vrt_path, vrt_xml).unwrap();

        let mut lazy_vrt = crate::open_raster_lazy(vrt_path.to_str().unwrap()).unwrap();
        assert_eq!(lazy_vrt.row_alignment(), Some(512));
        let got = footprint_lazy(&mut lazy_vrt, &FootprintOptions::default()).unwrap();
        assert_features_eq(&got, &expected);
    }

    #[test]
    fn tall_block_wide_raster_and_lazy_mask_stream_under_memory_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (4_096, 1_024);
        let mut f64_values = vec![0.0; cols * rows];
        let mut u8_values = vec![0.0; cols * rows];
        for r in 300..800 {
            for c in 100..200 {
                f64_values[r * cols + c] = 1.0;
                u8_values[r * cols + c] = 1.0;
            }
        }
        let f64_cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::F64, nodata: 0.0, ..Default::default() };
        let f64_ds = RasterDataset::new(Raster::from_data(f64_cfg, f64_values).unwrap(), true);
        let u8_cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, nodata: 0.0, ..Default::default() };
        let u8_ds = RasterDataset::new(Raster::from_data(u8_cfg, u8_values).unwrap(), true);
        let expected = footprint(&f64_ds, &FootprintOptions::default()).unwrap();

        let f64_path = dir.path().join("wide_tall_blocks_f64.tif");
        let u8_small_blocks_path = dir.path().join("wide_small_blocks_u8.tif");
        let tall_tile_opts = crate::RasterWriteOptions {
            creation_options: [("TILED", "YES"), ("BLOCKXSIZE", "256"), ("BLOCKYSIZE", "1024"), ("COMPRESS", "DEFLATE")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        };
        let small_strip_opts = crate::RasterWriteOptions {
            creation_options: [("BLOCKYSIZE", "16"), ("COMPRESS", "DEFLATE")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        };
        crate::write_raster_dataset(&f64_ds, f64_path.to_str().unwrap(), &tall_tile_opts).unwrap();
        crate::write_raster_dataset(&u8_ds, u8_small_blocks_path.to_str().unwrap(), &small_strip_opts).unwrap();
        drop(f64_ds);
        drop(u8_ds);

        let f64_str = f64_path.to_str().unwrap();
        let u8_str = u8_small_blocks_path.to_str().unwrap();
        // Under a 24 MiB usable-memory limit (1.5 MiB strip budget, 6 MiB max aligned block row):
        // 1) F64 source with 1,024-row tiles has a 32 MiB block row, so open_raster is refused while
        //    footprint_lazy drops block alignment and streams within budget.
        // 2) U8 source with 16-row strips paired with the 1,024-row-tiled F64 lazy mask derives
        //    combined alignment max(16, 1_024) = 1_024, sees 36 MiB > 6 MiB, drops alignment to
        //    streamed 43-row windows, and succeeds without exceeding the memory limit.
        crate::dataset::fallible::with_usable_memory(Some(24 << 20), || {
            assert!(matches!(crate::open_raster(f64_str), Err(Error::ResourceLimit(_))));
            let mut lazy_f64 = crate::open_raster_lazy(f64_str).unwrap();
            assert_eq!(lazy_f64.row_alignment(), Some(1_024));
            let streamed = footprint_lazy(&mut lazy_f64, &FootprintOptions::default()).unwrap();
            assert_features_eq(&streamed, &expected);

            let mut lazy_u8_src = crate::open_raster_lazy(u8_str).unwrap();
            assert_eq!(lazy_u8_src.row_alignment(), Some(16));
            let mut lazy_f64_mask = crate::open_raster_lazy(f64_str).unwrap();
            assert_eq!(lazy_f64_mask.row_alignment(), Some(1_024));
            let streamed_masked =
                footprint_lazy_with_mask(&mut lazy_u8_src, Some(&mut lazy_f64_mask), &FootprintOptions::default()).unwrap();
            assert_features_eq(&streamed_masked, &expected);
        });
    }
}
