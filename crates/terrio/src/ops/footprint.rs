//! Exact valid-data raster footprints, with boundaries on pixel edges.

use super::polygonize::{PolygonizeOptions, polygonize};
use crate::raster::RasterData;
use crate::{
    DataType, Error, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer, LazyRaster, RasterConfig, RasterDataset,
    Result, Window, WindowOptions,
};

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
    let mut unique = Vec::with_capacity(requested.len().min(ds.raster.bands));
    for &band in requested {
        super::sample::check_band(ds, band)?;
        if !unique.contains(&band) {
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
            (!require_nonzero || v != 0)
                && int_nodata.map_or_else(|| crate::histogram::is_valid(v as f64, nodata, data_type), |nd| i128::from(v) != nd)
        }
        RasterData::U64(values) => {
            let v = values[idx];
            (!require_nonzero || v != 0)
                && int_nodata.map_or_else(|| crate::histogram::is_valid(v as f64, nodata, data_type), |nd| i128::from(v) != nd)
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
pub fn footprint_lazy_with_mask(src: &mut LazyRaster, mut mask: Option<&mut LazyRaster>, options: &FootprintOptions) -> Result<Layer> {
    if mask.is_some() && options.mask.is_some() {
        return Err(Error::InvalidArgument("specify at most one footprint mask".into()));
    }
    validate_attributes(&options.attributes)?;
    if mask.is_none()
        && let Some(ds) = src.shared_dataset()
    {
        return footprint(&ds, options);
    }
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
    if cols == 0 || rows == 0 {
        return finish_footprint(&header, valid, options);
    }

    let block_h = src.block_size().map(|(_, bh)| bh.max(1));
    let strip_h = super::strips::strip_rows(cols, bands.len(), src.data_type().size_bytes(), block_h).max(1);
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
