// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Internal adapter isolating `terrio 0.13.1` types from `savvy` FFI wrappers.

use savvy::{OwnedIntegerSexp, OwnedListSexp, OwnedLogicalSexp, OwnedRealSexp, OwnedStringSexp, Sexp};
use terrio::{
    BandMetadata, DataType, Raster, RasterConfig, RasterDataset,
    crs::SpatialRef,
    formats::{RasterDriver, VectorDriver},
    raster::{CrsInfo, RasterData},
};

pub fn to_err(e: impl std::fmt::Display) -> savvy::Error {
    savvy::Error::new(e.to_string())
}

pub fn parse_raster_driver(name: &str) -> savvy::Result<Option<RasterDriver>> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("geotiff") || trimmed.eq_ignore_ascii_case("tif") {
        return Ok(Some(RasterDriver::GTiff));
    }
    if trimmed.eq_ignore_ascii_case("geozarr") {
        return Ok(Some(RasterDriver::Zarr));
    }
    for drv in RasterDriver::ALL {
        let info = drv.info();
        if info.name.eq_ignore_ascii_case(trimmed) || info.extensions.iter().any(|ext| ext.eq_ignore_ascii_case(trimmed)) {
            return Ok(Some(*drv));
        }
    }
    Err(savvy::Error::new(format!("Unsupported raster driver: '{trimmed}'")))
}

pub fn parse_vector_driver(name: &str) -> savvy::Result<Option<VectorDriver>> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("esri shapefile") || trimmed.eq_ignore_ascii_case("shp") {
        return Ok(Some(VectorDriver::Shapefile));
    }
    if trimmed.eq_ignore_ascii_case("fgb") {
        return Ok(Some(VectorDriver::FlatGeobuf));
    }
    if trimmed.eq_ignore_ascii_case("geopackage") {
        return Ok(Some(VectorDriver::GPKG));
    }
    for drv in VectorDriver::ALL {
        let info = drv.info();
        if info.name.eq_ignore_ascii_case(trimmed)
            || info.long_name.eq_ignore_ascii_case(trimmed)
            || info.extensions.iter().any(|ext| ext.eq_ignore_ascii_case(trimmed))
        {
            return Ok(Some(*drv));
        }
    }
    Err(savvy::Error::new(format!("Unsupported vector driver: '{trimmed}'")))
}

// Compute `[xmin, xmax, ymin, ymax]` from a 6-element GDAL affine geotransform.
pub fn gt_to_extent(gt: &[f64; 6], cols: usize, rows: usize) -> [f64; 4] {
    let w = cols as f64;
    let h = rows as f64;
    let corners = [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)];
    let mut xmin = f64::INFINITY;
    let mut xmax = f64::NEG_INFINITY;
    let mut ymin = f64::INFINITY;
    let mut ymax = f64::NEG_INFINITY;
    for (px, py) in corners {
        let x = gt[0] + px * gt[1] + py * gt[2];
        let y = gt[3] + px * gt[4] + py * gt[5];
        xmin = xmin.min(x);
        xmax = xmax.max(x);
        ymin = ymin.min(y);
        ymax = ymax.max(y);
    }
    [xmin, xmax, ymin, ymax]
}

// Compute `[xres, yres]` pixel sizes from a 6-element GDAL affine geotransform.
pub fn gt_to_res(gt: &[f64; 6]) -> [f64; 2] {
    let xres = (gt[1] * gt[1] + gt[4] * gt[4]).sqrt();
    let yres = (gt[2] * gt[2] + gt[5] * gt[5]).sqrt();
    [xres, yres]
}

pub fn srs_to_sexp(srs: &SpatialRef) -> savvy::Result<Sexp> {
    let mut out = OwnedListSexp::new(7, true)?;

    // Use `to_crs_info()` so WKT/names carrying embedded NULs are truncated cleanly at NUL
    // while describing the exact same CRS (matching `crates/terrio/src/crs.rs`).
    let clean_info = srs.to_crs_info();
    let clean_srs = if srs.is_unknown() {
        srs.clone()
    } else if let Some(code) = clean_info.epsg
        && let Ok(by_epsg) = SpatialRef::from_epsg(code)
    {
        by_epsg
    } else if let Some(ref wkt) = clean_info.wkt
        && let Ok(by_wkt) = SpatialRef::parse(wkt)
    {
        by_wkt
    } else {
        srs.clone()
    };

    let mut label = OwnedStringSexp::new(1)?;
    if !srs.is_unknown() {
        let lbl = clean_srs.label().replace('\0', "");
        label.set_elt(0, &lbl)?;
    } else {
        label.set_elt(0, "")?;
    }
    out.set_name_and_value(0, "input", label)?;

    let mut wkt_sxp = OwnedStringSexp::new(1)?;
    if let Some(wkt) = clean_info.wkt.as_deref().or(clean_srs.wkt.as_deref()) {
        let clean_wkt = wkt.replace('\0', "");
        wkt_sxp.set_elt(0, &clean_wkt)?;
    } else if let Some(wkt) = srs.to_wkt() {
        let clean_wkt = wkt.replace('\0', "");
        wkt_sxp.set_elt(0, &clean_wkt)?;
    } else {
        wkt_sxp.set_elt(0, "")?;
    }
    out.set_name_and_value(1, "wkt", wkt_sxp)?;

    let mut proj4_sxp = OwnedStringSexp::new(1)?;
    if let Some(p4) = srs.to_proj4() {
        proj4_sxp.set_elt(0, &p4)?;
    } else {
        proj4_sxp.set_elt(0, "")?;
    }
    out.set_name_and_value(2, "proj4", proj4_sxp)?;

    let mut pjson_sxp = OwnedStringSexp::new(1)?;
    if !srs.is_unknown() {
        if let Ok(pj) = srs.to_projjson() {
            pjson_sxp.set_elt(0, &pj)?;
        } else {
            pjson_sxp.set_elt(0, "")?;
        }
    } else {
        pjson_sxp.set_elt(0, "")?;
    }
    out.set_name_and_value(3, "projjson", pjson_sxp)?;

    let mut epsg_sxp = OwnedIntegerSexp::new(1)?;
    if let Some(code) = srs.epsg {
        epsg_sxp.set_elt(0, code as i32)?;
    } else {
        epsg_sxp.set_na(0)?;
    }
    out.set_name_and_value(4, "epsg", epsg_sxp)?;

    let mut is_geo = OwnedLogicalSexp::new(1)?;
    is_geo.set_elt(0, srs.is_geographic())?;
    out.set_name_and_value(5, "is_geographic", is_geo)?;

    let mut is_empty = OwnedLogicalSexp::new(1)?;
    is_empty.set_elt(0, srs.is_unknown())?;
    out.set_name_and_value(6, "is_empty", is_empty)?;

    Ok(out.into())
}

pub fn parse_srs_opt(crs: &str) -> savvy::Result<Option<SpatialRef>> {
    let trimmed = crs.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    SpatialRef::parse(trimmed).map(Some).map_err(to_err)
}

// Representable per-DataType default nodata value (`NaN` for float, type extrema for integer).
pub fn default_nodata_for(dt: DataType) -> f64 {
    match dt {
        DataType::F32 | DataType::F64 => f64::NAN,
        DataType::U8 => f64::from(u8::MAX),
        DataType::U16 => f64::from(u16::MAX),
        DataType::U32 => f64::from(u32::MAX),
        DataType::U64 => (1u64 << 53) as f64,
        DataType::I8 => f64::from(i8::MIN),
        DataType::I16 => f64::from(i16::MIN),
        DataType::I32 => f64::from(i32::MIN),
        DataType::I64 => -((1i64 << 53) as f64),
    }
}

pub fn is_float_dtype(dt: DataType) -> bool {
    matches!(dt, DataType::F32 | DataType::F64)
}

pub fn int_dtype_bounds(dt: DataType) -> Option<(f64, f64)> {
    match dt {
        DataType::U8 => Some((0.0, f64::from(u8::MAX))),
        DataType::I8 => Some((f64::from(i8::MIN), f64::from(i8::MAX))),
        DataType::U16 => Some((0.0, f64::from(u16::MAX))),
        DataType::I16 => Some((f64::from(i16::MIN), f64::from(i16::MAX))),
        DataType::U32 => Some((0.0, f64::from(u32::MAX))),
        DataType::I32 => Some((f64::from(i32::MIN), f64::from(i32::MAX))),
        DataType::U64 => Some((0.0, u64::MAX as f64)),
        DataType::I64 => Some((i64::MIN as f64, i64::MAX as f64)),
        _ => None,
    }
}

pub fn int_value_in_range(dt: DataType, v: f64) -> bool {
    if !v.is_finite() {
        return false;
    }
    match dt {
        // 2^64 and 2^63 round up in IEEE-754 binary64; upper bound MUST be exclusive.
        DataType::U64 => (0.0..18_446_744_073_709_551_616.0).contains(&v),
        DataType::I64 => ((i64::MIN as f64)..9_223_372_036_854_775_808.0).contains(&v),
        _ => int_dtype_bounds(dt).is_some_and(|(lo, hi)| v >= lo && v <= hi),
    }
}

pub fn validate_nodata_for(dt: DataType, nd: f64) -> savvy::Result<()> {
    if is_float_dtype(dt) {
        if dt == DataType::F32 && nd.is_finite() && !(nd as f32).is_finite() {
            return Err(savvy::Error::new(format!("`nodata` ({nd}) exceeds finite Float32 range")));
        }
        return Ok(());
    }
    if !nd.is_finite() || nd.fract() != 0.0 {
        return Err(savvy::Error::new(format!(
            "Integer raster type '{}' requires a finite integral `nodata` sentinel (got {nd})",
            dt.as_str()
        )));
    }
    if !int_value_in_range(dt, nd) {
        let (lo, hi) = int_dtype_bounds(dt).unwrap_or((0.0, 0.0));
        return Err(savvy::Error::new(format!("`nodata` ({nd}) is outside the representable range [{lo}, {hi}] of '{}'", dt.as_str())));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn dataset_from_values(
    values: &[f64],
    rows: usize,
    cols: usize,
    bands: usize,
    gt: [f64; 6],
    crs: &str,
    nodata: Option<f64>,
    names: &[String],
    data_type_str: &str,
) -> savvy::Result<RasterDataset> {
    if rows == 0 || cols == 0 || bands == 0 {
        return Err(savvy::Error::new("Raster dimensions (rows, cols, bands) must all be >= 1"));
    }
    let expected =
        rows.checked_mul(cols).and_then(|rc| rc.checked_mul(bands)).ok_or_else(|| savvy::Error::new("Raster dimensions overflow usize"))?;
    if values.len() != expected {
        return Err(savvy::Error::new(format!("Expected {expected} pixel values for ({rows} x {cols} x {bands}), got {}", values.len())));
    }

    let dt =
        if data_type_str.trim().is_empty() { DataType::F64 } else { terrio::ops::parse_data_type(data_type_str.trim()).map_err(to_err)? };

    let has_missing = values.iter().any(|v| v.is_nan());
    let has_nodata = nodata.is_some() || has_missing;
    let nd_val = match nodata {
        Some(nd) => {
            validate_nodata_for(dt, nd)?;
            nd
        }
        None if has_missing => default_nodata_for(dt),
        None => 0.0,
    };

    let int_bounds = int_dtype_bounds(dt);
    let auto_int_sentinel = nodata.is_none() && has_missing && int_bounds.is_some();

    let mut clean_vals = Vec::with_capacity(values.len());
    for &v in values {
        if v.is_nan() {
            clean_vals.push(nd_val);
        } else if let Some((lo, hi)) = int_bounds {
            let rv = v.round();
            if !int_value_in_range(dt, rv) {
                return Err(savvy::Error::new(format!(
                    "Pixel value {v} is outside the representable range [{lo}, {hi}] of '{}'",
                    dt.as_str()
                )));
            }
            if auto_int_sentinel && rv == nd_val {
                return Err(savvy::Error::new(format!(
                    "Raster of type '{}' contains both missing (`NA`) cells and valid value {nd_val}; supply an explicit unused `nodata` value",
                    dt.as_str()
                )));
            }
            clean_vals.push(rv);
        } else {
            clean_vals.push(v);
        }
    }

    let crs_info = match parse_srs_opt(crs)? {
        Some(srs) => srs.to_crs_info(),
        None => CrsInfo::new(),
    };

    let ext = gt_to_extent(&gt, cols, rows);
    let res = gt_to_res(&gt);

    let cfg = RasterConfig {
        cols,
        rows,
        bands,
        x_min: ext[0],
        y_min: ext[2],
        cell_size: res[0],
        cell_size_y: Some(res[1]),
        nodata: nd_val,
        data_type: dt,
        crs: crs_info,
        metadata: Vec::new(),
    };

    let rdata = RasterData::from_f64_vec(dt, clean_vals);
    let raster = Raster::from_data_native(cfg, rdata).map_err(to_err)?;
    let mut ds = RasterDataset::new(raster, has_nodata);
    ds.set_geo_transform(gt);
    ds.band_nodata = vec![if has_nodata { Some(nd_val) } else { None }; bands];
    ds.band_metadata = (0..bands)
        .map(|i| BandMetadata {
            description: names.get(i).cloned().filter(|s| !s.is_empty()),
            scale: None,
            offset: None,
            unit: None,
            color_interp: None,
            color_association: None,
            items: Vec::new(),
            color_table: Vec::new(),
            categories: Vec::new(),
            rat: None,
        })
        .collect();
    Ok(ds)
}

// Convert `f64` pixels from `terrio::read_window_f64` (which already classifies per-band
// nodata and dataset masks to `NaN`) into an R `REALSXP` with `NA_real_`.
pub fn nan_vec_to_real_sxp(vals: &[f64]) -> savvy::Result<Sexp> {
    let mut out = OwnedRealSexp::new(vals.len())?;
    for (i, &v) in vals.iter().enumerate() {
        if v.is_nan() {
            out.set_na(i)?;
        } else {
            out.set_elt(i, v)?;
        }
    }
    Ok(out.into())
}
